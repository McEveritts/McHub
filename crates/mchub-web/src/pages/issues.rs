use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    derive_issue_summary, CreateIssueCommentRequest, CreateIssueRequest, DuplicateCheckResponse,
    IssueComment, IssueCounts, IssueDetailResponse, IssueListResponse, IssueSeverity, IssueStatus,
    IssueSummary, MediaItem, MediaKind, MediaSearchResponse, MergeIssueRequest, MergeIssueResponse,
    Platform, PlayMethodKind, PlaybackContextResponse, PlaybackSuggestion, RefreshMetadataResponse,
    ScreenshotUploadResponse, UpdateIssueRequest, VoteResponse, WsServerEvent,
    ADMIN_CANNED_REPLIES, MAX_ADMIN_NOTE_CHARS, MAX_COMMENT_BODY_CHARS,
    MAX_ISSUE_DESCRIPTION_CHARS, MAX_ISSUE_SUMMARY_CHARS, MAX_MEDIA_DETAIL_CHARS,
    MAX_MEDIA_TITLE_CHARS, MAX_PLATFORM_DETAIL_CHARS, MAX_SCREENSHOT_BYTES, SYMPTOM_PRESETS,
};
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::api::{
    api_delete, api_get, api_patch, api_post, api_post_binary, api_post_empty, current_search,
    encode_uri_component, event_within, fmt_date_time, fmt_relative_time, focus_by_id,
    humanize_transcode_reason, query_param, replace_url,
};
use crate::components::{Avatar, Callout, Chip, EmptyState, KpiTile};
use crate::icons::{Icon, IconName};
use crate::Route;

const ACTIVE_TYPING_GUARD_MS: f64 = 2_500.0;
const NEW_ISSUE_DRAFT_SCOPE: &str = "issue:new";

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct IssueWizardDraft {
    #[serde(default)]
    platform: Option<Platform>,
    #[serde(default)]
    platform_details: String,
    #[serde(default)]
    media_kind: MediaKind,
    #[serde(default)]
    media_item_id: Option<String>,
    #[serde(default)]
    media_title: String,
    #[serde(default)]
    media_detail: String,
    #[serde(default)]
    symptom: Option<String>,
    #[serde(default)]
    severity: IssueSeverity,
    #[serde(default)]
    description: String,
    #[serde(default)]
    summary: String,
}

impl IssueWizardDraft {
    fn is_empty(&self) -> bool {
        self.platform.is_none()
            && self.platform_details.trim().is_empty()
            && self.media_title.trim().is_empty()
            && self.media_detail.trim().is_empty()
            && self.symptom.is_none()
            && self.description.trim().is_empty()
            && self.summary.trim().is_empty()
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
struct IssueCommentDraft {
    #[serde(default)]
    body: String,
}

const SEARCH_INPUT_ID: &str = "issues-search-input";
const REPORT_DRAWER_ID: &str = "issue-report-drawer";
const REPORT_CLOSE_ID: &str = "issue-report-close";
const REPORT_CANCEL_ID: &str = "issue-report-cancel";
const REPORT_SUBMIT_ID: &str = "issue-report-submit";
const REPORT_DISCARD_KEEP_ID: &str = "issue-report-discard-keep";
const REPORT_DISCARD_CONFIRM_ID: &str = "issue-report-discard-confirm";
const PLATFORM_FIRST_ID: &str = "issue-platform-first";
const MEDIA_TITLE_ID: &str = "issue-media-title";
const SYMPTOM_FIRST_ID: &str = "issue-symptom-first";
const DESCRIPTION_ID: &str = "issue-description";
const SUGGEST_LIST_ID: &str = "issue-suggest-list";
const DUP_CARD_ID: &str = "issue-dup-card";
const DETAIL_DRAWER_ID: &str = "issue-detail-drawer";
const DETAIL_CLOSE_ID: &str = "issue-detail-close";
const DELETE_BTN_ID: &str = "issue-delete-btn";
const DELETE_CANCEL_ID: &str = "issue-delete-cancel";
const COMMENT_INPUT_ID: &str = "issue-comment-input";
const COMMENT_SUBMIT_ID: &str = "issue-comment-submit";
const TRIAGE_BOX_ID: &str = "issue-triage-box";
const TRIAGE_SAVE_ID: &str = "issue-triage-save";
const QUICK_TRIAGE_SAVE_ID: &str = "issue-quick-triage-save";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DetailOpenSource {
    User,
    DeepLink,
    WorkspaceSync,
}

pub(crate) fn should_clear_stale_detail(status: u16, still_open: bool) -> bool {
    status == 404 && still_open
}

/// Native player action rendered in the issue details panel.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum IssueDetailWatchAction {
    /// Issue is not playable or lacks a strictly validated `media_item_id`.
    None,
    /// Viewer arrived from `/watch/{id}` via "Report a problem" for this exact item:
    /// preserve the existing *Back to watching* history & timestamp return flow
    /// instead of rendering a duplicate *Watch in McHub* button.
    BackToWatching {
        item_id: String,
        position_secs: Option<u64>,
        href: String,
    },
    /// Standard direct launch into `/watch/{id}` inside McHub.
    WatchInMcHub { item_id: String, href: String },
}

pub(crate) fn resolve_issue_detail_watch_action(
    issue_media_item_id: Option<&str>,
    issue_media_kind: MediaKind,
    return_watch_item_id: Option<&str>,
    return_watch_pos: Option<u64>,
) -> IssueDetailWatchAction {
    let Some(watch_path) =
        crate::components::playable_watch_path(issue_media_item_id, issue_media_kind)
    else {
        return IssueDetailWatchAction::None;
    };
    let Some(item_id) = issue_media_item_id else {
        return IssueDetailWatchAction::None;
    };
    if return_watch_item_id == Some(item_id) {
        return IssueDetailWatchAction::BackToWatching {
            item_id: item_id.to_string(),
            position_secs: return_watch_pos,
            href: crate::watch_return_path(item_id, return_watch_pos),
        };
    }
    IssueDetailWatchAction::WatchInMcHub {
        item_id: item_id.to_string(),
        href: watch_path,
    }
}

pub(crate) fn issue_detail_watch_aria_label(
    action: &IssueDetailWatchAction,
    media_title: &str,
) -> Option<String> {
    let clean = media_title.trim();
    match action {
        IssueDetailWatchAction::None => None,
        IssueDetailWatchAction::WatchInMcHub { .. } => Some(if clean.is_empty() {
            "Watch in McHub".to_string()
        } else {
            format!("Watch {clean} in McHub")
        }),
        IssueDetailWatchAction::BackToWatching { .. } => Some(if clean.is_empty() {
            "Back to watching".to_string()
        } else {
            format!("Back to watching {clean}")
        }),
    }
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

pub(crate) fn path_matches_issue_detail(path_and_query: &str, target_id: &str) -> bool {
    let target = target_id.trim();
    if target.is_empty() {
        return false;
    }
    let before_hash = path_and_query
        .split_once('#')
        .map_or(path_and_query, |(b, _)| b);
    let Some((path, query)) = before_hash.split_once('?') else {
        return false;
    };
    if path.trim_end_matches('/') != "/issues" {
        return false;
    }
    query.split('&').any(|pair| {
        let Some((k, v)) = pair.split_once('=') else {
            return false;
        };
        let key = percent_decode(k);
        (key == "id" || key == "issue") && percent_decode(v).trim() == target
    })
}

pub(crate) fn strip_issue_detail_query(path_and_query: &str) -> String {
    let (before_hash, hash) = match path_and_query.split_once('#') {
        Some((b, h)) => (b, Some(h)),
        None => (path_and_query, None),
    };
    let Some((path, query)) = before_hash.split_once('?') else {
        return path_and_query.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|pair| {
            if pair.is_empty() {
                return false;
            }
            let key = percent_decode(pair.split_once('=').map_or(*pair, |(k, _)| k));
            key != "id" && key != "issue"
        })
        .collect();
    let mut out = if kept.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", kept.join("&"))
    };
    if let Some(h) = hash {
        out.push('#');
        out.push_str(h);
    }
    out
}

/// What the issue list panel shows. Memoised so vote / comment updates keep the
/// keyed `<For>` alive instead of rebuilding every row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ListState {
    Skeleton,
    Failed,
    Empty { filtered: bool },
    Rows,
}

fn platform_icon(platform: Platform) -> IconName {
    match platform {
        Platform::AppleTv | Platform::FireTv | Platform::AndroidTv => IconName::Tv,
        Platform::Roku => IconName::Cast,
        Platform::Ios | Platform::Android => IconName::Smartphone,
        Platform::Web => IconName::Globe,
        Platform::SmartTv => IconName::Monitor,
        Platform::Desktop => IconName::Laptop,
        Platform::Kodi => IconName::HardDrive,
        Platform::Other => IconName::SlidersHorizontal,
    }
}

/// Status chips use semantic tones only; indigo is never a status.
fn status_tone(status: IssueStatus) -> &'static str {
    match status {
        IssueStatus::Open => "warn",
        IssueStatus::Investigating => "",
        IssueStatus::Resolved => "ok",
        IssueStatus::WontFix => "idle",
    }
}

fn severity_tone(sev: IssueSeverity) -> &'static str {
    match sev {
        IssueSeverity::Low => "idle",
        IssueSeverity::Normal => "",
        IssueSeverity::High | IssueSeverity::Outage => "bad",
    }
}

fn severity_label(sev: IssueSeverity) -> &'static str {
    match sev {
        IssueSeverity::Low => "Minor",
        IssueSeverity::Normal => "Normal",
        IssueSeverity::High => "Can't watch",
        IssueSeverity::Outage => "Down for everyone",
    }
}

fn format_file_size(bytes: usize) -> String {
    if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1_000_000.0)
    } else {
        format!("{} KB", (bytes / 1_000).max(1))
    }
}

fn is_docked_two_pane() -> bool {
    let Some(w) = web_sys::window() else {
        return false;
    };
    let dual = w
        .match_media("(horizontal-viewport-segments: 2)")
        .ok()
        .flatten()
        .is_some_and(|m| m.matches());
    let foldable = w
        .match_media("(min-width: 720px) and (max-width: 1023px)")
        .ok()
        .flatten()
        .is_some_and(|m| m.matches());
    dual || foldable
}

fn truncate_excerpt(text: &str, max_chars: usize) -> String {
    let clean = text.trim();
    if clean.chars().count() <= max_chars {
        clean.to_string()
    } else {
        let head: String = clean.chars().take(max_chars).collect();
        format!("{}...", head.trim_end())
    }
}

fn media_line(issue: &IssueSummary) -> String {
    format!("{}: {}", issue.media_kind.label(), issue.media_title)
}

/// The bracketed detail after the media line (" (Ch 220 · Live Guide)"), if any.
fn media_detail_suffix(issue: &IssueSummary) -> Option<String> {
    issue
        .media_detail
        .as_deref()
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .map(|d| format!(" ({d})"))
}

/// One list-row fact as a single unbreakable run: on a phone the facts wrap as
/// one line of text, and this keeps every break on a "·" between two facts.
fn unbreakable(text: &str) -> String {
    text.replace(' ', "\u{a0}")
}

/// Makes the spaces inside parentheses non-breaking, so a label like
/// "Apple TV 4K (Living Room)" can wrap before the bracket but never inside it.
fn keep_parentheticals_together(text: &str) -> String {
    let mut depth = 0usize;
    text.chars()
        .map(|c| match c {
            '(' => {
                depth += 1;
                c
            }
            ')' => {
                depth = depth.saturating_sub(1);
                c
            }
            ' ' if depth > 0 => '\u{a0}',
            _ => c,
        })
        .collect()
}

fn plural(count: i64, one: &str, many: &str) -> String {
    if count == 1 {
        format!("1 {one}")
    } else {
        format!("{count} {many}")
    }
}

fn active_element() -> Option<web_sys::Element> {
    web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.active_element())
}

fn active_id() -> String {
    active_element().map(|el| el.id()).unwrap_or_default()
}

/// Focus an element on the next task, once Leptos has (re)rendered it.
fn focus_later(id: impl Into<String>) {
    let id = id.into();
    spawn_local(async move {
        TimeoutFuture::new(0).await;
        focus_by_id(&id);
    });
}

/// Scroll an element into view without jumping unnecessarily.
fn scroll_by_id_nearest(id: &str) {
    if let Some(el) = web_sys::window()
        .and_then(|w| w.document())
        .and_then(|d| d.get_element_by_id(id))
    {
        let opts = web_sys::ScrollIntoViewOptions::new();
        opts.set_block(web_sys::ScrollLogicalPosition::Nearest);
        el.scroll_into_view_with_scroll_into_view_options(&opts);
    }
}

/// Focus and scroll an element into view on the next task.
fn focus_and_scroll_later(id: impl Into<String>) {
    let id = id.into();
    spawn_local(async move {
        TimeoutFuture::new(0).await;
        scroll_by_id_nearest(&id);
        focus_by_id(&id);
    });
}

/// When a keyed re-render replaces the focused control, put focus back on the
/// element that now carries the same id (only if focus fell to `<body>`).
fn refocus_later(prev_id: String) {
    if prev_id.is_empty() {
        return;
    }
    spawn_local(async move {
        TimeoutFuture::new(0).await;
        if active_id().is_empty() {
            focus_by_id(&prev_id);
        }
    });
}

#[component]
pub fn IssuesPage() -> impl IntoView {
    let ctx = crate::app();

    let counts = RwSignal::new(IssueCounts::default());
    let issues = RwSignal::new(Vec::<IssueSummary>::new());
    let has_more = RwSignal::new(false);
    let loading = RwSignal::new(true);
    let loading_more = RwSignal::new(false);
    let load_error = RwSignal::new(None::<String>);
    let has_loaded = RwSignal::new(false);
    let list_seq = RwSignal::new(0u64);

    // Filter state (hydrated from URL params, then the shared workspace while this device
    // mirrors the others, or this device's own last filters otherwise)
    let initial_ws = ctx.hydration_workspace_state();
    let url_platform = query_param("platform")
        .and_then(|p| Platform::parse(&p))
        .map(|p| p.as_str().to_string());
    let url_new = query_param("new").as_deref() == Some("1");
    let url_detail_id = query_param("id")
        .or_else(|| query_param("issue"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let filter_q_input = RwSignal::new(initial_ws.issues_search_query.clone());
    let filter_q_debounced = RwSignal::new(initial_ws.issues_search_query.clone());
    let filter_q_seq = RwSignal::new(0u64);
    let filter_status = RwSignal::new(initial_ws.issues_status_filter.clone());
    let filter_media_kind = RwSignal::new(initial_ws.issues_media_filter.clone());
    let initial_platform =
        url_platform.unwrap_or_else(|| initial_ws.issues_platform_filter.clone());
    let filter_platform = RwSignal::new(initial_platform);
    let initial_sort = if matches!(
        initial_ws.issues_sort.as_str(),
        "newest" | "votes" | "updated"
    ) {
        initial_ws.issues_sort.clone()
    } else {
        "newest".to_string()
    };
    let filter_sort = RwSignal::new(initial_sort);
    let filter_mine = RwSignal::new(initial_ws.issues_mine_only);

    // Report drawer state
    let report_open = RwSignal::new(url_new);
    let form_platform = RwSignal::new(None::<Platform>);
    let form_platform_details = RwSignal::new(String::new());
    let form_media_kind = RwSignal::new(MediaKind::Series);
    let form_media_item_id = RwSignal::new(None::<String>);
    let form_media_title = RwSignal::new(String::new());
    let form_media_detail = RwSignal::new(String::new());
    let form_symptom = RwSignal::new(None::<String>);
    let form_severity = RwSignal::new(IssueSeverity::Normal);
    let form_description = RwSignal::new(String::new());
    let form_summary = RwSignal::new(String::new());
    let headline_open = RwSignal::new(false);
    let form_error = RwSignal::new(None::<String>);
    let err_platform = RwSignal::new(None::<&'static str>);
    let err_title = RwSignal::new(None::<&'static str>);
    let err_desc = RwSignal::new(None::<&'static str>);
    let confirm_discard_report = RwSignal::new(false);
    let form_submitting = RwSignal::new(false);
    let highlight_issue_id = RwSignal::new(None::<String>);
    let highlight_seq = RwSignal::new(0u64);
    let pending_focus_issue_id = RwSignal::new(None::<String>);
    let pending_detail_focus = RwSignal::new(None::<&'static str>);
    let docked_two_pane = RwSignal::new(is_docked_two_pane());
    crate::dialog::use_debounced_resize(100, move || {
        let next = is_docked_two_pane();
        if docked_two_pane.try_get_untracked() != Some(next) {
            let _ = docked_two_pane.try_set(next);
        }
    });

    let playback_suggestion = RwSignal::new(None::<PlaybackSuggestion>);
    let playback_dismissed = RwSignal::new(false);
    let form_snapshot_token = RwSignal::new(None::<String>);
    let from_player_handoff = RwSignal::new(false);
    let return_watch_item_id = RwSignal::new(None::<String>);
    let return_watch_pos = RwSignal::new(None::<u64>);
    let player_diagnostics = RwSignal::new(None::<String>);
    let playback_seq = RwSignal::new(0u64);
    let duplicate_matches = RwSignal::new(Vec::<IssueSummary>::new());
    let duplicate_seq = RwSignal::new(0u64);
    let form_screenshot_file = StoredValue::new_local(None::<web_sys::File>);
    let form_screenshot_meta = RwSignal::new(None::<(String, usize)>);

    let suggest_items = RwSignal::new(Vec::<MediaItem>::new());
    let suggest_open = RwSignal::new(false);
    let suggest_active = RwSignal::new(None::<usize>);
    let suggest_seq = RwSignal::new(0u64);

    // Detail drawer state
    let detail_id = RwSignal::new(None::<String>);
    let detail_data = RwSignal::new(None::<IssueDetailResponse>);
    let detail_loading = RwSignal::new(false);
    let detail_error = RwSignal::new(None::<String>);
    let detail_seq = RwSignal::new(0u64);
    let triage_status = RwSignal::new(IssueStatus::Open);
    let triage_severity = RwSignal::new(IssueSeverity::Normal);
    let triage_admin_note = RwSignal::new(String::new());
    let triage_saving = RwSignal::new(false);
    let confirm_delete = RwSignal::new(false);
    let delete_busy = RwSignal::new(false);
    let comment_body = RwSignal::new(String::new());
    let comment_submitting = RwSignal::new(false);
    let merge_open = RwSignal::new(false);
    let merge_target_id = RwSignal::new(String::new());
    let merge_note = RwSignal::new(String::new());
    let merge_busy = RwSignal::new(false);
    let unmerge_busy = RwSignal::new(false);
    let refresh_busy = RwSignal::new(false);
    let screenshot_busy = RwSignal::new(false);
    let confirm_remove_screenshot = RwSignal::new(false);

    // Multi-device live draft sync state
    let last_wizard_edit_ms = RwSignal::new(0.0_f64);
    let wizard_draft_seq = RwSignal::new(0u64);
    let wizard_draft_notice = RwSignal::new(None::<(String, Option<IssueWizardDraft>)>);
    let last_comment_edit_ms = RwSignal::new(0.0_f64);
    let comment_draft_seq = RwSignal::new(0u64);
    let comment_draft_notice = RwSignal::new(None::<(String, Option<String>)>);

    // Element (and its id, for keyed rows that re-render) that opened a drawer.
    let drawer_trigger = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let drawer_trigger_id = StoredValue::new(String::new());
    // Backdrop dismiss only when the press *started* on the backdrop, so a
    // text-selection drag out of an input can never close a drawer.
    let backdrop_pressed = StoredValue::new(false);

    let description_required = move || {
        form_symptom
            .get()
            .as_deref()
            .is_none_or(|s| s.trim().is_empty() || s.eq_ignore_ascii_case("other"))
    };

    let build_list_url = move |offset: usize| {
        let mut params: Vec<String> = vec![
            format!(
                "sort={}",
                encode_uri_component(&filter_sort.get_untracked())
            ),
            "limit=50".to_string(),
            format!("offset={offset}"),
        ];
        let st = filter_status.get_untracked();
        if !st.is_empty() {
            params.push(format!("status={}", encode_uri_component(&st)));
        }
        let mk = filter_media_kind.get_untracked();
        if !mk.is_empty() {
            params.push(format!("media_kind={}", encode_uri_component(&mk)));
        }
        let pf = filter_platform.get_untracked();
        if !pf.is_empty() {
            params.push(format!("platform={}", encode_uri_component(&pf)));
        }
        let q = filter_q_debounced.get_untracked();
        if !q.trim().is_empty() {
            params.push(format!("q={}", encode_uri_component(q.trim())));
        }
        if filter_mine.get_untracked() {
            params.push("mine=true".to_string());
        }
        format!("/api/hub/issues?{}", params.join("&"))
    };

    let fetch_issues = move |append: bool| {
        // May be called after an `.await`; bail out if the page is gone.
        let Some(prev_seq) = list_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        list_seq.set(seq);
        let offset = if append {
            issues.with_untracked(Vec::len)
        } else {
            0
        };
        if append {
            loading_more.set(true);
        } else {
            loading.set(true);
            load_error.set(None);
        }

        let url = build_list_url(offset);
        spawn_local(async move {
            let res = api_get::<IssueListResponse>(&url).await;
            if list_seq.try_get_untracked() != Some(seq) {
                return;
            }
            match res {
                Ok(resp) => {
                    ctx.open_issues_count
                        .try_set((resp.counts.open + resp.counts.investigating).max(0));
                    counts.try_set(resp.counts);
                    has_more.try_set(resp.has_more);
                    if append {
                        issues.try_update(|existing| {
                            for item in resp.issues {
                                if !existing.iter().any(|e| e.id == item.id) {
                                    existing.push(item);
                                }
                            }
                        });
                    } else {
                        issues.try_set(resp.issues);
                        has_loaded.try_set(true);
                        if let Some(target_id) =
                            pending_focus_issue_id.try_get_untracked().flatten()
                        {
                            let _ = pending_focus_issue_id.try_set(None);
                            focus_and_scroll_later(format!("issue-row-{target_id}"));
                        }
                    }
                }
                Err(err) => {
                    if append {
                        ctx.show_toast("bad", err.message);
                    } else {
                        load_error.try_set(Some(err.message));
                    }
                }
            }
            loading.try_set(false);
            loading_more.try_set(false);
        });
    };

    let overlay_open =
        move || report_open.get() || (detail_id.get().is_some() && !docked_two_pane.get());

    let capture_trigger = move || {
        if report_open.get_untracked() || detail_id.get_untracked().is_some() {
            return;
        }
        let el = active_element().and_then(|el| el.dyn_into::<web_sys::HtmlElement>().ok());
        drawer_trigger_id.set_value(el.as_ref().map(|e| e.id()).unwrap_or_default());
        drawer_trigger.set_value(el);
    };

    let restore_focus = move || {
        let el = drawer_trigger.try_get_value().flatten();
        let id = drawer_trigger_id.try_get_value().unwrap_or_default();
        drawer_trigger.try_set_value(None);
        drawer_trigger_id.try_set_value(String::new());
        match el {
            Some(el) if el.is_connected() => {
                let _ = el.focus();
            }
            _ if !id.is_empty() => focus_later(id),
            _ => {}
        }
    };

    let clear_detail_url_param = move || {
        if ctx.route.try_get_untracked() != Some(Route::Issues) {
            return;
        }
        if query_param("id").is_some() || query_param("issue").is_some() {
            let cur = format!("/issues{}", current_search());
            let cleaned = strip_issue_detail_query(&cur);
            replace_url(&cleaned);
            if ctx.path.try_get_untracked().as_deref() != Some(cleaned.as_str()) {
                let _ = ctx.path.try_set(cleaned);
            }
        }
    };

    let push_issues_workspace_sync = move || {
        let Some(cur_detail) = detail_id.try_get_untracked() else {
            return;
        };
        let status = filter_status.try_get_untracked().unwrap_or_default();
        let media = filter_media_kind.try_get_untracked().unwrap_or_default();
        let platform = filter_platform.try_get_untracked().unwrap_or_default();
        let sort = filter_sort.try_get_untracked().unwrap_or_default();
        let mine = filter_mine.try_get_untracked().unwrap_or(false);
        let search = filter_q_input.try_get_untracked().unwrap_or_default();
        let last_path = match cur_detail.as_deref() {
            Some(id) => format!("/issues?id={}", encode_uri_component(id)),
            None => "/issues".to_string(),
        };
        let last_activity_summary = if cur_detail.is_some() {
            "Help & Fixes · Viewing report".to_string()
        } else {
            "Help & Fixes".to_string()
        };

        ctx.workspace_state.try_update(|ws| {
            ws.issues_status_filter = status.clone();
            ws.issues_media_filter = media.clone();
            ws.issues_platform_filter = platform.clone();
            ws.issues_sort = sort.clone();
            ws.issues_mine_only = mine;
            ws.issues_search_query = search.clone();
            ws.issues_detail_id = cur_detail.clone();
            ws.last_path = last_path.clone();
            ws.last_activity_summary = last_activity_summary.clone();
        });

        let mut patch = ctx.new_workspace_patch();
        patch.issues_status_filter = Some(status);
        patch.issues_media_filter = Some(media);
        patch.issues_platform_filter = Some(platform);
        patch.issues_sort = Some(sort);
        patch.issues_mine_only = Some(mine);
        patch.issues_search_query = Some(search);
        patch.issues_detail_id = Some(cur_detail);
        patch.last_path = Some(last_path);
        patch.last_activity_summary = Some(last_activity_summary);
        ctx.push_workspace_patch(patch);
    };

    let load_detail = move |id: String, source: DetailOpenSource| {
        let Some(prev_seq) = detail_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        detail_seq.set(seq);
        detail_loading.set(true);
        detail_error.set(None);
        spawn_local(async move {
            let url = format!("/api/hub/issues/{}", encode_uri_component(&id));
            let res = api_get::<IssueDetailResponse>(&url).await;
            if detail_seq.try_get_untracked() != Some(seq)
                || detail_id.try_get_untracked().flatten().as_deref() != Some(id.as_str())
            {
                return;
            }
            match res {
                Ok(resp) => {
                    let prev_focus = active_id();
                    triage_status.try_set(resp.issue.status);
                    triage_severity.try_set(resp.issue.severity);
                    triage_admin_note.try_set(resp.issue.admin_note.clone().unwrap_or_default());
                    detail_data.try_set(Some(resp));
                    if let Some(explicit_focus) = pending_detail_focus.try_get_untracked().flatten()
                    {
                        let _ = pending_detail_focus.try_set(None);
                        focus_later(explicit_focus);
                    } else {
                        refocus_later(prev_focus);
                    }
                }
                Err(err) => {
                    if should_clear_stale_detail(err.status, true) {
                        confirm_delete.try_set(false);
                        confirm_remove_screenshot.try_set(false);
                        comment_draft_notice.try_set(None);
                        detail_error.try_set(None);
                        detail_id.try_set(None);
                        detail_data.try_set(None);
                        clear_detail_url_param();
                        push_issues_workspace_sync();
                        restore_focus();
                        if source != DetailOpenSource::WorkspaceSync {
                            ctx.show_toast(
                                "warn",
                                "That report was deleted or is no longer available.",
                            );
                        }
                    } else {
                        let has_same = detail_data
                            .try_with_untracked(|d| d.as_ref().is_some_and(|d| d.issue.id == id))
                            .unwrap_or(false);
                        if has_same {
                            ctx.show_toast("bad", err.message);
                        } else {
                            detail_error.try_set(Some(err.message));
                        }
                    }
                }
            }
            detail_loading.try_set(false);
        });
    };

    let apply_wizard_draft = move |draft: &IssueWizardDraft| {
        form_platform.set(draft.platform);
        form_platform_details.set(draft.platform_details.clone());
        form_media_kind.set(draft.media_kind);
        form_media_item_id.set(draft.media_item_id.clone());
        form_media_title.set(draft.media_title.clone());
        form_media_detail.set(draft.media_detail.clone());
        form_symptom.set(draft.symptom.clone());
        form_severity.set(draft.severity);
        form_description.set(draft.description.clone());
        form_summary.set(draft.summary.clone());
        if !draft.summary.trim().is_empty() {
            headline_open.set(true);
        }
    };

    let hydrate_wizard_draft = move || {
        wizard_draft_notice.set(None);
        if let Some(synced) = ctx.get_synced_draft(NEW_ISSUE_DRAFT_SCOPE) {
            if let Ok(parsed) = serde_json::from_str::<IssueWizardDraft>(&synced.payload_json) {
                if !parsed.is_empty() {
                    apply_wizard_draft(&parsed);
                    if synced.updated_by_device_id != ctx.local_device_id() {
                        let dev = if synced.updated_by_device_label.trim().is_empty() {
                            "another device".to_string()
                        } else {
                            synced.updated_by_device_label
                        };
                        wizard_draft_notice.set(Some((dev, None)));
                    }
                }
            }
        }
    };

    let schedule_wizard_draft_push = move || {
        last_wizard_edit_ms.set(js_sys::Date::now());
        wizard_draft_notice.set(None);
        let Some(prev_seq) = wizard_draft_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        wizard_draft_seq.set(seq);
        spawn_local(async move {
            TimeoutFuture::new(200).await;
            if wizard_draft_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let draft = IssueWizardDraft {
                platform: form_platform.try_get_untracked().flatten(),
                platform_details: form_platform_details
                    .try_get_untracked()
                    .unwrap_or_default(),
                media_kind: form_media_kind.try_get_untracked().unwrap_or_default(),
                media_item_id: form_media_item_id.try_get_untracked().flatten(),
                media_title: form_media_title.try_get_untracked().unwrap_or_default(),
                media_detail: form_media_detail.try_get_untracked().unwrap_or_default(),
                symptom: form_symptom.try_get_untracked().flatten(),
                severity: form_severity.try_get_untracked().unwrap_or_default(),
                description: form_description.try_get_untracked().unwrap_or_default(),
                summary: form_summary.try_get_untracked().unwrap_or_default(),
            };
            if draft.is_empty() {
                ctx.clear_draft(NEW_ISSUE_DRAFT_SCOPE);
            } else if let Ok(json) = serde_json::to_string(&draft) {
                ctx.push_draft(NEW_ISSUE_DRAFT_SCOPE, json);
            }
        });
    };

    let hydrate_comment_draft = move |issue_id: &str| {
        comment_draft_notice.set(None);
        let scope = format!("issue:comment:{issue_id}");
        if let Some(synced) = ctx.get_synced_draft(&scope) {
            if let Ok(parsed) = serde_json::from_str::<IssueCommentDraft>(&synced.payload_json) {
                comment_body.set(parsed.body.clone());
                if synced.updated_by_device_id != ctx.local_device_id()
                    && !parsed.body.trim().is_empty()
                {
                    let dev = if synced.updated_by_device_label.trim().is_empty() {
                        "another device".to_string()
                    } else {
                        synced.updated_by_device_label
                    };
                    comment_draft_notice.set(Some((dev, None)));
                }
                return;
            }
        }
        comment_body.set(String::new());
    };

    let schedule_comment_draft_push = move || {
        last_comment_edit_ms.set(js_sys::Date::now());
        comment_draft_notice.set(None);
        let Some(prev_seq) = comment_draft_seq.try_get_untracked() else {
            return;
        };
        let seq = prev_seq.wrapping_add(1);
        comment_draft_seq.set(seq);
        spawn_local(async move {
            TimeoutFuture::new(200).await;
            if comment_draft_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let Some(Some(issue_id)) = detail_id.try_get_untracked() else {
                return;
            };
            let body = comment_body.try_get_untracked().unwrap_or_default();
            let scope = format!("issue:comment:{issue_id}");
            if body.trim().is_empty() {
                ctx.clear_draft(&scope);
            } else if let Ok(json) = serde_json::to_string(&IssueCommentDraft { body }) {
                ctx.push_draft(&scope, json);
            }
        });
    };

    let open_detail_inner = move |id: String, sync_ws: bool, source: DetailOpenSource| {
        capture_trigger();
        let same_issue =
            detail_data.with_untracked(|d| d.as_ref().is_some_and(|d| d.issue.id == id));
        if !same_issue {
            detail_data.set(None);
            hydrate_comment_draft(&id);
        }
        confirm_delete.set(false);
        confirm_remove_screenshot.set(false);
        merge_open.set(false);
        merge_target_id.set(String::new());
        merge_note.set(String::new());
        report_open.set(false);
        detail_id.set(Some(id.clone()));
        if sync_ws {
            push_issues_workspace_sync();
        }
        load_detail(id, source);
    };

    let open_detail = move |id: String| open_detail_inner(id, true, DetailOpenSource::User);

    let detail_busy = move || {
        triage_saving.get_untracked()
            || delete_busy.get_untracked()
            || comment_submitting.get_untracked()
            || merge_busy.get_untracked()
            || unmerge_busy.get_untracked()
    };

    let close_detail_inner = move |sync_ws: bool| {
        if detail_id.try_get_untracked().flatten().is_none() || detail_busy() {
            return;
        }
        confirm_delete.set(false);
        confirm_remove_screenshot.set(false);
        comment_draft_notice.set(None);
        detail_error.set(None);
        detail_id.set(None);
        clear_detail_url_param();
        if sync_ws {
            push_issues_workspace_sync();
        }
        restore_focus();
    };

    let close_detail = move || close_detail_inner(true);

    let report_is_dirty = move || {
        form_platform.get_untracked().is_some()
            || !form_platform_details.get_untracked().trim().is_empty()
            || !form_media_title.get_untracked().trim().is_empty()
            || !form_media_detail.get_untracked().trim().is_empty()
            || form_symptom.get_untracked().is_some()
            || !form_description.get_untracked().trim().is_empty()
            || !form_summary.get_untracked().trim().is_empty()
            || form_screenshot_meta.get_untracked().is_some()
    };

    let reset_report_form = move || {
        form_platform.set(None);
        form_platform_details.set(String::new());
        form_media_kind.set(MediaKind::Series);
        form_media_item_id.set(None);
        form_media_title.set(String::new());
        form_media_detail.set(String::new());
        form_symptom.set(None);
        form_severity.set(IssueSeverity::Normal);
        form_description.set(String::new());
        form_summary.set(String::new());
        headline_open.set(false);
        form_error.set(None);
        err_platform.set(None);
        err_title.set(None);
        err_desc.set(None);
        confirm_discard_report.set(false);
        wizard_draft_notice.set(None);
        playback_seq.update(|s| *s = s.wrapping_add(1));
        playback_suggestion.set(None);
        playback_dismissed.set(false);
        form_snapshot_token.set(None);
        from_player_handoff.set(false);
        player_diagnostics.set(None);
        duplicate_seq.update(|s| *s = s.wrapping_add(1));
        duplicate_matches.set(Vec::new());
        form_screenshot_file.set_value(None);
        form_screenshot_meta.set(None);
        suggest_seq.update(|s| *s = s.wrapping_add(1));
        suggest_items.set(Vec::new());
        suggest_open.set(false);
        suggest_active.set(None);
    };

    let open_report_drawer = move || {
        capture_trigger();
        if detail_id.get_untracked().is_some() {
            detail_error.set(None);
            detail_id.set(None);
            clear_detail_url_param();
            push_issues_workspace_sync();
        }
        form_error.set(None);
        err_platform.set(None);
        err_title.set(None);
        err_desc.set(None);
        confirm_discard_report.set(false);
        let form_is_empty = form_platform.get_untracked().is_none()
            && form_media_title.get_untracked().trim().is_empty()
            && form_description.get_untracked().trim().is_empty();
        if form_is_empty {
            return_watch_item_id.set(None);
            return_watch_pos.set(None);
            hydrate_wizard_draft();
        }
        report_open.set(true);
    };

    let close_report = move || {
        if !report_open.try_get_untracked().unwrap_or(false) || form_submitting.get_untracked() {
            return;
        }
        let had_draft = report_is_dirty();
        confirm_discard_report.set(false);
        suggest_open.set(false);
        suggest_active.set(None);
        report_open.set(false);
        restore_focus();
        if had_draft {
            ctx.show_toast("accent", "Draft saved — reopen Report a problem to resume.");
        }
    };

    let discard_report_now = move || {
        if form_submitting.get_untracked() {
            return;
        }
        ctx.clear_draft(NEW_ISSUE_DRAFT_SCOPE);
        reset_report_form();
        suggest_open.set(false);
        suggest_active.set(None);
        report_open.set(false);
        restore_focus();
    };

    let cancel_report = move || {
        if form_submitting.get_untracked() {
            return;
        }
        if report_is_dirty() && !confirm_discard_report.get_untracked() {
            confirm_discard_report.set(true);
            focus_later(REPORT_DISCARD_KEEP_ID);
            return;
        }
        discard_report_now();
    };

    let toggle_status = move |status: IssueStatus| {
        let target = status.as_str();
        filter_status.update(|cur| {
            if cur == target {
                cur.clear();
            } else {
                *cur = target.to_string();
            }
        });
        push_issues_workspace_sync();
    };

    // The Me-too tile is a shortcut for the "Most me-too votes" sort, pressed
    // while that sort is on; a second press returns to newest first.
    let toggle_votes_sort = move || {
        filter_sort.update(|cur| {
            *cur = if cur == "votes" {
                "newest".to_string()
            } else {
                "votes".to_string()
            };
        });
        push_issues_workspace_sync();
    };

    let clear_search = move || {
        filter_q_seq.update(|s| *s = s.wrapping_add(1));
        filter_q_input.set(String::new());
        filter_q_debounced.set(String::new());
        push_issues_workspace_sync();
    };

    // Hydrate synced detail or wizard draft on mount when no URL query or incoming handoff overrides.
    if url_new {
        if ctx.issue_draft.with_untracked(Option::is_none) {
            hydrate_wizard_draft();
        }
    } else if url_detail_id.is_none() {
        if let Some(ws_detail_id) = initial_ws
            .issues_detail_id
            .clone()
            .filter(|s| !s.trim().is_empty())
        {
            open_detail_inner(ws_detail_id, false, DetailOpenSource::WorkspaceSync);
        }
    }

    let report_open_effect_ran = StoredValue::new(false);

    let load_playback_context = move || {
        let seq = playback_seq.get_untracked().wrapping_add(1);
        playback_seq.set(seq);
        let auto_apply = from_player_handoff.get_untracked();
        playback_suggestion.set(None);
        playback_dismissed.set(auto_apply);
        spawn_local(async move {
            let res = api_get::<PlaybackContextResponse>("/api/hub/issues/playback-context").await;
            if playback_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if let Ok(resp) = res {
                if auto_apply {
                    if let Some(ref sug) = resp.suggestion {
                        // Only the session for the item being reported: the latest session can
                        // be an older one, or another item played since.
                        let same_item = form_media_item_id
                            .try_with_untracked(|id| {
                                id.as_deref()
                                    .is_some_and(|id| sug.media_item_id.as_deref() == Some(id))
                            })
                            .unwrap_or(false);
                        if sug.platform == Platform::Web && same_item {
                            if form_snapshot_token.try_with_untracked(Option::is_none) == Some(true)
                            {
                                let _ =
                                    form_snapshot_token.try_set(Some(sug.snapshot_token.clone()));
                            }
                            if form_platform_details.try_with_untracked(|s| s.trim().is_empty())
                                == Some(true)
                            {
                                let _ = form_platform_details.try_set(sug.device_label.clone());
                            }
                        }
                    }
                    let _ = playback_dismissed.try_set(true);
                }
                let _ = playback_suggestion.try_set(resp.suggestion);
            }
        });
    };

    let trigger_duplicate_check = move |item_id: Option<String>, title: String, kind: MediaKind| {
        let seq = duplicate_seq.get_untracked().wrapping_add(1);
        duplicate_seq.set(seq);
        let clean = title.trim().to_string();
        if item_id.as_deref().is_none_or(|s| s.trim().is_empty()) && clean.chars().count() < 3 {
            duplicate_matches.set(Vec::new());
            return;
        }
        spawn_local(async move {
            TimeoutFuture::new(260).await;
            if duplicate_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let mut qs = vec![format!("kind={}", encode_uri_component(kind.as_str()))];
            if let Some(iid) = item_id.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                qs.push(format!("item_id={}", encode_uri_component(iid)));
            }
            if !clean.is_empty() {
                qs.push(format!("title={}", encode_uri_component(&clean)));
            }
            let url = format!("/api/hub/issues/duplicates?{}", qs.join("&"));
            let res = api_get::<DuplicateCheckResponse>(&url).await;
            if duplicate_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if let Ok(resp) = res {
                duplicate_matches.try_set(resp.matches);
            }
        });
    };

    // Consume ctx.issue_draft from HomePage "Help" actions and the native player's
    // "Report a problem" flow while preserving the server playback-context fetch.
    Effect::new(move |_| {
        if let Some(draft) = ctx.issue_draft.get() {
            let was_open = report_open.get_untracked();
            let dup_item_id = draft.media_item_id.clone();
            let dup_title = draft.media_title.clone();
            let dup_kind = draft.media_kind;
            reset_report_form();
            form_media_kind.set(draft.media_kind);
            form_media_item_id.set(draft.media_item_id.clone());
            form_media_title.set(draft.media_title);
            form_media_detail.set(draft.media_detail.unwrap_or_default());
            if draft.from_native_player {
                from_player_handoff.set(true);
                form_platform.set(draft.platform.or(Some(Platform::Web)));
                playback_dismissed.set(true);
                player_diagnostics.set(draft.diagnostics);
                return_watch_item_id.set(
                    draft
                        .media_item_id
                        .filter(|id| mchub_models::is_safe_media_id(id)),
                );
                return_watch_pos.set(draft.return_position_secs);
            } else {
                if let Some(pf) = draft.platform {
                    form_platform.set(Some(pf));
                }
                return_watch_item_id.set(None);
                return_watch_pos.set(None);
            }
            open_report_drawer();
            if was_open && report_open_effect_ran.get_value() {
                load_playback_context();
            }
            trigger_duplicate_check(dup_item_id, dup_title, dup_kind);
            schedule_wizard_draft_push();
            ctx.issue_draft.set(None);
        }
    });

    // Deep-link support (`/issues?id=<issue_id>` & `/issues?platform=<slug>`).
    Effect::new(move |prev_path: Option<String>| {
        let cur_path = ctx.path.get();
        if ctx.route.get() != Route::Issues {
            return cur_path;
        }
        let stripped_detail_only = prev_path
            .as_deref()
            .is_some_and(|prev| prev != cur_path && strip_issue_detail_query(prev) == cur_path);
        if !stripped_detail_only {
            if let Some(pf) = query_param("platform").and_then(|p| Platform::parse(&p)) {
                let slug = pf.as_str().to_string();
                if filter_platform.get_untracked() != slug {
                    filter_platform.set(slug);
                }
            }
        }
        if let Some(id) = query_param("id")
            .or_else(|| query_param("issue"))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
        {
            if detail_id.get_untracked().as_deref() != Some(id.as_str()) {
                open_detail_inner(id, false, DetailOpenSource::DeepLink);
            }
        }
        cur_path
    });

    // Near-instant WebSocket updates for issues, votes, comments, merges, filters, and drafts.
    let matches_current_filters = move |issue: &IssueSummary| -> bool {
        let st = filter_status.get_untracked();
        if !st.is_empty() && issue.status.as_str() != st {
            return false;
        }
        let mk = filter_media_kind.get_untracked();
        if !mk.is_empty() && issue.media_kind.as_str() != mk {
            return false;
        }
        let pf = filter_platform.get_untracked();
        if !pf.is_empty() && issue.platform.as_str() != pf {
            return false;
        }
        if filter_mine.get_untracked() {
            let uid = ctx
                .session
                .try_get_untracked()
                .flatten()
                .map(|s| s.user.id)
                .unwrap_or_default();
            if issue.reporter.id != uid {
                return false;
            }
        }
        let q = filter_q_debounced.get_untracked();
        let q = q.trim();
        if !q.is_empty() {
            // Mirror the server search contract (`build_fts5_match_query` + FTS5 unicode61):
            // AND of word-prefix tokens across every indexed column, 1-char tokens dropped when
            // longer ones exist, and a case-insensitive substring fallback for CJK or
            // punctuation/emoji-only queries (where the server falls back to `LIKE`).
            let fields: [Option<&str>; 6] = [
                Some(issue.summary.as_str()),
                Some(issue.media_title.as_str()),
                issue.media_detail.as_deref(),
                issue.symptom.as_deref(),
                Some(issue.description.as_str()),
                issue.platform_details.as_deref(),
            ];
            let is_cjk = |c: char| {
                matches!(
                    c as u32,
                    0x3040..=0x30FF
                        | 0x3400..=0x4DBF
                        | 0x4E00..=0x9FFF
                        | 0xAC00..=0xD7AF
                        | 0xF900..=0xFAFF
                        | 0x20000..=0x2EBEF
                )
            };
            let raw_tokens: Vec<String> = q
                .split(|c: char| !c.is_alphanumeric())
                .filter(|t| !t.is_empty())
                .map(str::to_lowercase)
                .collect();
            let hit = if q.chars().any(is_cjk) || raw_tokens.is_empty() {
                let needle = q.to_lowercase();
                fields
                    .iter()
                    .flatten()
                    .any(|f| f.to_lowercase().contains(&needle))
            } else {
                let has_multi_char = raw_tokens.iter().any(|t| t.chars().count() >= 2);
                let words: Vec<String> = fields
                    .iter()
                    .flatten()
                    .flat_map(|f| {
                        f.split(|c: char| !c.is_alphanumeric())
                            .filter(|w| !w.is_empty())
                            .map(str::to_lowercase)
                            .collect::<Vec<_>>()
                    })
                    .collect();
                raw_tokens
                    .iter()
                    .filter(|t| !has_multi_char || t.chars().count() >= 2)
                    .take(12)
                    .all(|token| {
                        if token.chars().count() >= 2 {
                            words.iter().any(|w| w.starts_with(token.as_str()))
                        } else {
                            words.iter().any(|w| w == token)
                        }
                    })
            };
            if !hit {
                return false;
            }
        }
        true
    };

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

        let viewer_uid = ctx
            .session
            .try_get_untracked()
            .flatten()
            .map(|s| s.user.id)
            .unwrap_or_default();

        match ev {
            WsServerEvent::IssueCreated {
                issue,
                counts: next_counts,
            } => {
                ctx.open_issues_count
                    .try_set((next_counts.open + next_counts.investigating).max(0));
                counts.try_set(next_counts);
                has_loaded.try_set(true);
                if matches_current_filters(&issue) {
                    issues.try_update(|list| {
                        if let Some(existing) = list.iter_mut().find(|i| i.id == issue.id) {
                            let voted = existing.viewer_voted;
                            *existing = issue;
                            existing.viewer_voted = voted;
                        } else {
                            list.insert(0, issue);
                        }
                    });
                }
            }
            WsServerEvent::IssueUpdated {
                issue,
                counts: next_counts,
            } => {
                ctx.open_issues_count
                    .try_set((next_counts.open + next_counts.investigating).max(0));
                counts.try_set(next_counts);
                let still_matches = matches_current_filters(&issue);
                issues.try_update(|list| {
                    if let Some(existing) = list.iter_mut().find(|i| i.id == issue.id) {
                        let voted = existing.viewer_voted;
                        *existing = issue.clone();
                        existing.viewer_voted = voted;
                    }
                    if !still_matches {
                        list.retain(|i| i.id != issue.id);
                    }
                });
                detail_data.try_update(|opt| {
                    if let Some(d) = opt {
                        if d.issue.id == issue.id {
                            let voted = d.issue.viewer_voted;
                            d.issue = issue.clone();
                            d.issue.viewer_voted = voted;
                        }
                    }
                });
                if detail_id.get_untracked().as_deref() == Some(issue.id.as_str())
                    && !triage_saving.get_untracked()
                {
                    triage_status.try_set(issue.status);
                    triage_severity.try_set(issue.severity);
                    triage_admin_note.try_set(issue.admin_note.unwrap_or_default());
                }
            }
            WsServerEvent::IssueDeleted {
                id,
                counts: next_counts,
            } => {
                ctx.open_issues_count
                    .try_set((next_counts.open + next_counts.investigating).max(0));
                counts.try_set(next_counts);
                issues.try_update(|list| list.retain(|i| i.id != id));
                ctx.workspace_state.try_update(|ws| {
                    if ws.issues_detail_id.as_deref() == Some(id.as_str()) {
                        ws.issues_detail_id = None;
                    }
                    if path_matches_issue_detail(&ws.last_path, &id) {
                        ws.last_path = strip_issue_detail_query(&ws.last_path);
                        if ws.last_activity_summary == "Help & Fixes · Viewing report" {
                            ws.last_activity_summary = "Help & Fixes".to_string();
                        }
                    }
                });
                if detail_id.get_untracked().as_deref() == Some(id.as_str()) {
                    confirm_delete.try_set(false);
                    confirm_remove_screenshot.try_set(false);
                    comment_draft_notice.try_set(None);
                    detail_error.try_set(None);
                    detail_id.try_set(None);
                    detail_data.try_set(None);
                    clear_detail_url_param();
                    restore_focus();
                } else {
                    detail_data.try_update(|opt| {
                        if opt.as_ref().is_some_and(|d| d.issue.id == id) {
                            *opt = None;
                        }
                    });
                }
            }
            WsServerEvent::IssueVoted {
                issue_id,
                vote_count,
                actor_id,
                actor_voted,
                counts: next_counts,
            } => {
                ctx.open_issues_count
                    .try_set((next_counts.open + next_counts.investigating).max(0));
                counts.try_set(next_counts);
                let is_self = !viewer_uid.is_empty() && actor_id == viewer_uid;
                issues.try_update(|list| {
                    if let Some(item) = list.iter_mut().find(|i| i.id == issue_id) {
                        item.vote_count = vote_count;
                        if is_self {
                            item.viewer_voted = actor_voted;
                        }
                    }
                });
                detail_data.try_update(|opt| {
                    if let Some(d) = opt {
                        if d.issue.id == issue_id {
                            d.issue.vote_count = vote_count;
                            if is_self {
                                d.issue.viewer_voted = actor_voted;
                            }
                        }
                    }
                });
                duplicate_matches.try_update(|dups| {
                    if let Some(item) = dups.iter_mut().find(|i| i.id == issue_id) {
                        item.vote_count = vote_count;
                        if is_self {
                            item.viewer_voted = actor_voted;
                        }
                    }
                });
            }
            WsServerEvent::IssueCommentCreated {
                issue_id,
                comment,
                comment_count,
            } => {
                issues.try_update(|list| {
                    if let Some(item) = list.iter_mut().find(|i| i.id == issue_id) {
                        item.comment_count = comment_count;
                    }
                });
                detail_data.try_update(|opt| {
                    if let Some(d) = opt {
                        if d.issue.id == issue_id {
                            d.issue.comment_count = comment_count;
                            if !d.comments.iter().any(|c| c.id == comment.id) {
                                d.comments.push(comment);
                            }
                        }
                    }
                });
            }
            WsServerEvent::IssueMerged {
                source,
                target,
                counts: next_counts,
            } => {
                ctx.open_issues_count
                    .try_set((next_counts.open + next_counts.investigating).max(0));
                counts.try_set(next_counts);
                let mut viewer_had_source_vote =
                    !viewer_uid.is_empty() && source.reporter.id == viewer_uid;
                if !viewer_had_source_vote {
                    viewer_had_source_vote = issues.with_untracked(|list| {
                        list.iter()
                            .find(|i| i.id == source.id)
                            .is_some_and(|i| i.viewer_voted)
                    }) || detail_data.with_untracked(|opt| {
                        opt.as_ref()
                            .is_some_and(|d| d.issue.id == source.id && d.issue.viewer_voted)
                    });
                }
                issues.try_update(|list| {
                    if let Some(existing) = list.iter_mut().find(|i| i.id == source.id) {
                        let voted = existing.viewer_voted;
                        *existing = source.clone();
                        existing.viewer_voted = voted;
                    }
                    if let Some(existing) = list.iter_mut().find(|i| i.id == target.id) {
                        let voted = existing.viewer_voted || viewer_had_source_vote;
                        *existing = target.clone();
                        existing.viewer_voted = voted;
                    }
                });
                detail_data.try_update(|opt| {
                    if let Some(d) = opt {
                        if d.issue.id == source.id {
                            let voted = d.issue.viewer_voted;
                            d.issue = source.clone();
                            d.issue.viewer_voted = voted;
                            d.merged_into_summary = Some(target.summary.clone());
                        } else if d.issue.id == target.id {
                            let voted = d.issue.viewer_voted || viewer_had_source_vote;
                            d.issue = target.clone();
                            d.issue.viewer_voted = voted;
                        }
                    }
                });
                // Always refetch the canonical target issue on `IssueMerged` so vote state,
                // comment history, and summary stay authoritative.
                let tid = target.id.clone();
                spawn_local(async move {
                    if let Ok(resp) =
                        api_get::<IssueDetailResponse>(&format!("/api/hub/issues/{tid}")).await
                    {
                        let fresh_issue = resp.issue.clone();
                        issues.try_update(|list| {
                            if let Some(item) = list.iter_mut().find(|i| i.id == tid) {
                                *item = fresh_issue.clone();
                            }
                        });
                        detail_data.try_update(|opt| {
                            if let Some(d) = opt {
                                if d.issue.id == tid {
                                    *d = resp;
                                }
                            }
                        });
                    }
                });
            }
            WsServerEvent::UserContentAnonymized {
                user_id,
                former_member,
                removed_body,
                resolved_issue_ids,
            } => {
                let resolved_set: std::collections::HashSet<&str> =
                    resolved_issue_ids.iter().map(String::as_str).collect();
                let anonymize_issue = |issue: &mut IssueSummary| {
                    if issue.reporter.id == user_id {
                        issue.reporter = former_member.clone();
                        issue.has_playback_snapshot = false;
                    }
                    if resolved_set.contains(issue.id.as_str()) {
                        issue.resolved_by = Some(former_member.display_name.clone());
                    }
                };
                issues.try_update(|list| {
                    for item in list.iter_mut() {
                        anonymize_issue(item);
                    }
                });
                duplicate_matches.try_update(|dups| {
                    for item in dups.iter_mut() {
                        anonymize_issue(item);
                    }
                });
                detail_data.try_update(|opt| {
                    if let Some(d) = opt {
                        if d.issue.reporter.id == user_id {
                            d.playback_snapshot = None;
                        }
                        anonymize_issue(&mut d.issue);
                        for comment in d.comments.iter_mut() {
                            if comment.author.id == user_id {
                                comment.author = former_member.clone();
                                comment.body = removed_body.clone();
                            }
                        }
                    }
                });
            }
            WsServerEvent::WorkspaceStateSynced {
                state,
                origin_device_id,
                ..
            } if origin_device_id != ctx.local_device_id()
                && ctx.follow_live_devices.get_untracked() =>
            {
                if filter_status.get_untracked() != state.issues_status_filter {
                    filter_status.set(state.issues_status_filter);
                }
                if filter_media_kind.get_untracked() != state.issues_media_filter {
                    filter_media_kind.set(state.issues_media_filter);
                }
                if filter_platform.get_untracked() != state.issues_platform_filter {
                    filter_platform.set(state.issues_platform_filter);
                }
                if matches!(state.issues_sort.as_str(), "newest" | "votes" | "updated")
                    && filter_sort.get_untracked() != state.issues_sort
                {
                    filter_sort.set(state.issues_sort);
                }
                if filter_mine.get_untracked() != state.issues_mine_only {
                    filter_mine.set(state.issues_mine_only);
                }
                if filter_q_input.get_untracked() != state.issues_search_query {
                    filter_q_input.set(state.issues_search_query.clone());
                    filter_q_debounced.set(state.issues_search_query);
                }
                let next_detail_id = state.issues_detail_id.filter(|s| !s.trim().is_empty());
                if detail_id.get_untracked() != next_detail_id {
                    match next_detail_id {
                        Some(id) => open_detail_inner(id, false, DetailOpenSource::WorkspaceSync),
                        None => close_detail_inner(false),
                    }
                }
            }
            WsServerEvent::SyncSnapshot { .. } => {
                if report_open.get_untracked()
                    && last_wizard_edit_ms.get_untracked() == 0.0
                    && form_media_title.get_untracked().trim().is_empty()
                    && form_description.get_untracked().trim().is_empty()
                {
                    hydrate_wizard_draft();
                }
                if let Some(cur_id) = detail_id.get_untracked() {
                    if last_comment_edit_ms.get_untracked() == 0.0
                        && comment_body.get_untracked().trim().is_empty()
                    {
                        hydrate_comment_draft(&cur_id);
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
                if draft.scope == NEW_ISSUE_DRAFT_SCOPE {
                    if let Ok(parsed) =
                        serde_json::from_str::<IssueWizardDraft>(&draft.payload_json)
                    {
                        let elapsed = js_sys::Date::now() - last_wizard_edit_ms.get_untracked();
                        if elapsed >= ACTIVE_TYPING_GUARD_MS {
                            apply_wizard_draft(&parsed);
                            if parsed.is_empty() {
                                wizard_draft_notice.set(None);
                            } else {
                                wizard_draft_notice.set(Some((dev_label, None)));
                            }
                        } else {
                            wizard_draft_notice.set(Some((dev_label, Some(parsed))));
                        }
                    }
                    return;
                }
                if let Some(cur_id) = detail_id.get_untracked() {
                    if draft.scope == format!("issue:comment:{cur_id}") {
                        if let Ok(parsed) =
                            serde_json::from_str::<IssueCommentDraft>(&draft.payload_json)
                        {
                            let elapsed =
                                js_sys::Date::now() - last_comment_edit_ms.get_untracked();
                            if elapsed >= ACTIVE_TYPING_GUARD_MS {
                                comment_body.set(parsed.body.clone());
                                if parsed.body.trim().is_empty() {
                                    comment_draft_notice.set(None);
                                } else {
                                    comment_draft_notice.set(Some((dev_label, None)));
                                }
                            } else {
                                comment_draft_notice.set(Some((dev_label, Some(parsed.body))));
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
                if scope == NEW_ISSUE_DRAFT_SCOPE {
                    let elapsed = js_sys::Date::now() - last_wizard_edit_ms.get_untracked();
                    if elapsed >= ACTIVE_TYPING_GUARD_MS {
                        reset_report_form();
                    }
                } else if let Some(cur_id) = detail_id.get_untracked() {
                    if scope == format!("issue:comment:{cur_id}") {
                        let elapsed = js_sys::Date::now() - last_comment_edit_ms.get_untracked();
                        if elapsed >= ACTIVE_TYPING_GUARD_MS {
                            comment_body.set(String::new());
                            comment_draft_notice.set(None);
                        }
                    }
                }
            }
            _ => {}
        }
    });

    // Trigger duplicate check whenever a pre-filled draft arrives from HomePage.
    Effect::new(move |_| {
        if report_open.get() {
            let t = form_media_title.get_untracked();
            let iid = form_media_item_id.get_untracked();
            let mk = form_media_kind.get_untracked();
            if !t.trim().is_empty() || iid.is_some() {
                trigger_duplicate_check(iid, t, mk);
            }
        }
    });

    // Fetch issues whenever filter signals change
    Effect::new(move |_| {
        let _ = filter_q_debounced.get();
        let _ = filter_status.get();
        let _ = filter_media_kind.get();
        let _ = filter_platform.get();
        let _ = filter_sort.get();
        let _ = filter_mine.get();
        fetch_issues(false);
    });

    // Re-fetch issue list and any open report detail on WS reconnect / 4000 resync.
    let initial_resync_epoch = ctx.resync_epoch.get_untracked();
    let last_resync_epoch = RwSignal::new(initial_resync_epoch);
    Effect::new(move |_| {
        let epoch = ctx.resync_epoch.get();
        if epoch == last_resync_epoch.get_untracked() {
            return;
        }
        last_resync_epoch.set(epoch);
        fetch_issues(false);
        if let Some(id) = detail_id.get_untracked() {
            load_detail(id, DetailOpenSource::User);
        }
    });

    // Scroll duplicate-report suggestion card into view on narrow screens when it appears.
    Effect::new(move |prev_non_empty: Option<bool>| {
        let non_empty = duplicate_matches.with(|m| !m.is_empty());
        if non_empty && prev_non_empty != Some(true) {
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                scroll_by_id_nearest(DUP_CARD_ID);
            });
        }
        non_empty
    });

    // Move focus & query playback context when Report drawer opens.
    Effect::new(move |prev: Option<bool>| {
        report_open_effect_ran.set_value(true);
        let open = report_open.get();
        if open && prev != Some(true) {
            load_playback_context();
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if report_open.try_get_untracked().unwrap_or(false) {
                    if from_player_handoff.try_get_untracked().unwrap_or(false) {
                        let has_title = form_media_title
                            .try_with_untracked(|t| !t.trim().is_empty())
                            .unwrap_or(false);
                        focus_by_id(if has_title {
                            SYMPTOM_FIRST_ID
                        } else {
                            MEDIA_TITLE_ID
                        });
                    } else {
                        focus_by_id(PLATFORM_FIRST_ID);
                    }
                }
            });
        }
        open
    });

    Effect::new(move |prev: Option<bool>| {
        let open = detail_id.get().is_some();
        if open && prev != Some(true) {
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if detail_id.try_get_untracked().flatten().is_some() {
                    focus_by_id(DETAIL_CLOSE_ID);
                }
            });
        }
        open
    });

    // Escape precedence: suggestion list -> delete confirmation -> drawer.
    let keydown_handle = window_event_listener(leptos::ev::keydown, move |ev| {
        if ev.key() != "Escape" {
            return;
        }
        if suggest_open.try_get_untracked().unwrap_or(false) {
            suggest_open.set(false);
            suggest_active.set(None);
            return;
        }
        let detail_open = detail_id.try_get_untracked().flatten().is_some();
        if detail_open && confirm_delete.get_untracked() {
            if !delete_busy.get_untracked() {
                confirm_delete.set(false);
                focus_later(DELETE_BTN_ID);
            }
            return;
        }
        if detail_open {
            close_detail();
        } else if report_open.get_untracked() {
            if confirm_discard_report.get_untracked() {
                confirm_discard_report.set(false);
                focus_later(REPORT_CANCEL_ID);
            } else {
                close_report();
            }
        }
    });
    on_cleanup(move || keydown_handle.remove());

    let outside_handle = window_event_listener(leptos::ev::pointerdown, move |ev| {
        if !ev.is_primary() || ev.button() != 0 {
            return;
        }
        if suggest_open.try_get_untracked().unwrap_or(false)
            && !event_within(&ev, ".mh-suggest-field")
        {
            suggest_open.set(false);
            suggest_active.set(None);
        }
    });
    on_cleanup(move || outside_handle.remove());

    let trap_report = move |ev: leptos::ev::KeyboardEvent| {
        crate::dialog::trap_tab_in_id(&ev, REPORT_DRAWER_ID);
    };

    let trap_detail = move |ev: leptos::ev::KeyboardEvent| {
        if is_docked_two_pane() {
            return;
        }
        crate::dialog::trap_tab_in_id(&ev, DETAIL_DRAWER_ID);
    };

    let backdrop_pointerdown = move |ev: web_sys::PointerEvent| {
        if !ev.is_primary() || ev.button() != 0 {
            return;
        }
        let on_backdrop = ev.target().is_some() && ev.target() == ev.current_target();
        backdrop_pressed.set_value(on_backdrop);
    };
    let backdrop_released = move |ev: &leptos::ev::MouseEvent| -> bool {
        let on_backdrop = ev.target().is_some() && ev.target() == ev.current_target();
        let pressed = backdrop_pressed.get_value();
        backdrop_pressed.set_value(false);
        on_backdrop && pressed
    };

    let trigger_suggest = move |q: String, kind: MediaKind| {
        let seq = suggest_seq.get_untracked().wrapping_add(1);
        suggest_seq.set(seq);
        if kind == MediaKind::General || q.trim().chars().count() < 2 {
            suggest_items.set(Vec::new());
            suggest_open.set(false);
            suggest_active.set(None);
            return;
        }
        let trimmed = q.trim().to_string();
        let kind_param = kind.as_str().to_string();
        spawn_local(async move {
            TimeoutFuture::new(220).await;
            if suggest_seq.try_get_untracked() != Some(seq) {
                return;
            }
            let url = format!(
                "/api/hub/media/search?q={}&kind={}&limit=6",
                encode_uri_component(&trimmed),
                encode_uri_component(&kind_param)
            );
            let res = api_get::<MediaSearchResponse>(&url).await;
            if suggest_seq.try_get_untracked() != Some(seq) {
                return;
            }
            if let Ok(resp) = res {
                let has_items = !resp.items.is_empty();
                suggest_items.try_set(resp.items);
                suggest_active.try_set(None);
                suggest_open.try_set(has_items);
            }
        });
    };

    let pick_suggestion = move |item: MediaItem| {
        let detail = item.channel_number.clone().or_else(|| {
            match (item.season_number, item.episode_number) {
                (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
                _ => None,
            }
        });
        suggest_seq.update(|s| *s = s.wrapping_add(1));
        let picked_kind = if matches!(item.kind, MediaKind::Series | MediaKind::Episode) {
            MediaKind::Series
        } else {
            item.kind
        };
        form_media_item_id.set(Some(item.id.clone()));
        form_media_title.set(item.title.clone());
        form_media_kind.set(picked_kind);
        if let Some(d) = detail {
            if form_media_detail.get_untracked().trim().is_empty() {
                form_media_detail.set(d);
            }
        }
        suggest_open.set(false);
        suggest_active.set(None);
        schedule_wizard_draft_push();
        trigger_duplicate_check(Some(item.id), item.title, picked_kind);
    };

    let suggest_visible =
        move || suggest_open.get() && suggest_items.with(|items| !items.is_empty());

    let title_keydown = move |ev: leptos::ev::KeyboardEvent| {
        let count = suggest_items.with_untracked(Vec::len);
        let open = suggest_open.get_untracked() && count > 0;
        match ev.key().as_str() {
            "ArrowDown" if count > 0 => {
                ev.prevent_default();
                if !open {
                    suggest_open.set(true);
                    suggest_active.set(Some(0));
                } else {
                    suggest_active.update(|idx| {
                        *idx = Some(idx.map_or(0, |i| (i + 1) % count));
                    });
                }
            }
            "ArrowUp" if open => {
                ev.prevent_default();
                suggest_active.update(|idx| {
                    *idx = Some(idx.map_or(count - 1, |i| (i + count - 1) % count));
                });
            }
            "Enter" if open => {
                // Never submit the form while the listbox is showing.
                ev.prevent_default();
                let picked = suggest_active
                    .get_untracked()
                    .and_then(|i| suggest_items.with_untracked(|items| items.get(i).cloned()));
                match picked {
                    Some(item) => pick_suggestion(item),
                    None => {
                        suggest_open.set(false);
                        suggest_active.set(None);
                    }
                }
            }
            "Escape" if open => {
                // Close only the listbox; keep the drawer open.
                ev.prevent_default();
                ev.stop_propagation();
                suggest_open.set(false);
                suggest_active.set(None);
            }
            _ => {}
        }
    };

    let toggle_vote = move |issue_id: String| {
        let prev_focus = active_id();
        spawn_local(async move {
            let url = format!("/api/hub/issues/{issue_id}/vote");
            let res =
                api_post::<serde_json::Value, VoteResponse>(&url, &serde_json::json!({})).await;
            if issues.try_get_untracked().is_none() {
                return;
            }
            match res {
                Ok(v) => {
                    let mut delta = 0i64;
                    issues.update(|list| {
                        if let Some(item) = list.iter_mut().find(|i| i.id == v.issue_id) {
                            delta = v.vote_count - item.vote_count;
                            item.vote_count = v.vote_count;
                            item.viewer_voted = v.viewer_voted;
                        }
                    });
                    counts.update(|c| {
                        c.total_votes = (c.total_votes + delta).max(0);
                    });
                    detail_data.update(|opt| {
                        if let Some(detail) = opt {
                            if detail.issue.id == v.issue_id {
                                detail.issue.vote_count = v.vote_count;
                                detail.issue.viewer_voted = v.viewer_voted;
                            }
                        }
                    });
                    duplicate_matches.update(|dups| {
                        if let Some(item) = dups.iter_mut().find(|i| i.id == v.issue_id) {
                            item.vote_count = v.vote_count;
                            item.viewer_voted = v.viewer_voted;
                        }
                    });
                    refocus_later(prev_focus);
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let submit_report = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if form_submitting.get_untracked() {
            return;
        }
        err_platform.set(None);
        err_title.set(None);
        err_desc.set(None);
        let Some(platform) = form_platform.get_untracked() else {
            let msg = "Please pick which device or TV app had the problem.";
            err_platform.set(Some(msg));
            form_error.set(Some(msg.to_string()));
            focus_and_scroll_later(PLATFORM_FIRST_ID);
            return;
        };
        let title = form_media_title.get_untracked().trim().to_string();
        if title.is_empty() {
            let msg = "Please enter the movie, TV show, channel, or subject.";
            err_title.set(Some(msg));
            form_error.set(Some(msg.to_string()));
            focus_and_scroll_later(MEDIA_TITLE_ID);
            return;
        }
        let desc = form_description.get_untracked().trim().to_string();
        let desc_required = form_symptom
            .get_untracked()
            .as_deref()
            .is_none_or(|s| s.trim().is_empty() || s.eq_ignore_ascii_case("other"));
        if desc_required && desc.is_empty() {
            let msg = "Tell us briefly what went wrong.";
            err_desc.set(Some(msg));
            form_error.set(Some(msg.to_string()));
            focus_and_scroll_later(DESCRIPTION_ID);
            return;
        }

        let clean_opt = |s: String| {
            let t = s.trim().to_string();
            (!t.is_empty()).then_some(t)
        };

        let final_description = match player_diagnostics
            .get_untracked()
            .filter(|d| !d.trim().is_empty())
        {
            Some(diag) => {
                let combined = if desc.is_empty() {
                    format!("Player diagnostics:\n{diag}")
                } else {
                    format!("{desc}\n\nPlayer diagnostics:\n{diag}")
                };
                if combined.chars().count() > MAX_ISSUE_DESCRIPTION_CHARS {
                    combined.chars().take(MAX_ISSUE_DESCRIPTION_CHARS).collect()
                } else {
                    combined
                }
            }
            None => desc,
        };
        let watch_return = return_watch_item_id
            .get_untracked()
            .map(|wid| (wid, return_watch_pos.get_untracked()));

        let req = CreateIssueRequest {
            platform,
            platform_details: clean_opt(form_platform_details.get_untracked()),
            media_kind: form_media_kind.get_untracked(),
            media_item_id: form_media_item_id.get_untracked(),
            media_title: title,
            media_detail: clean_opt(form_media_detail.get_untracked()),
            symptom: form_symptom.get_untracked(),
            summary: clean_opt(form_summary.get_untracked()),
            description: final_description,
            severity: form_severity.get_untracked(),
            snapshot_token: form_snapshot_token.get_untracked(),
        };

        let pending_file = form_screenshot_file.with_value(|f| f.clone());
        form_submitting.set(true);
        form_error.set(None);
        spawn_local(async move {
            let res = api_post::<CreateIssueRequest, IssueSummary>("/api/hub/issues", &req).await;
            match res {
                Ok(mut created) => {
                    let mut upload_warn: Option<String> = None;
                    if let Some(file) = pending_file {
                        let mime = file.type_();
                        let content_type = if mime.trim().is_empty() {
                            "application/octet-stream".to_string()
                        } else {
                            mime
                        };
                        let up_url = format!("/api/hub/issues/{}/screenshot", created.id);
                        match api_post_binary::<ScreenshotUploadResponse>(
                            &up_url,
                            file.as_ref(),
                            &content_type,
                        )
                        .await
                        {
                            Ok(up) => {
                                created = up.issue;
                            }
                            Err(err) => {
                                upload_warn = Some(err.message);
                            }
                        }
                    }
                    if form_submitting.try_set(false).is_some() {
                        return;
                    }
                    let created_id = created.id.clone();
                    ctx.clear_draft(NEW_ISSUE_DRAFT_SCOPE);
                    reset_report_form();
                    drawer_trigger.try_set_value(None);
                    drawer_trigger_id.try_set_value(String::new());
                    report_open.set(false);
                    if matches_current_filters(&created) {
                        issues.try_update(|list| {
                            if !list.iter().any(|i| i.id == created.id) {
                                list.insert(0, created.clone());
                            }
                        });
                    }
                    let hseq = highlight_seq.get_untracked().wrapping_add(1);
                    highlight_seq.set(hseq);
                    highlight_issue_id.try_set(Some(created_id.clone()));
                    pending_focus_issue_id.try_set(Some(created_id.clone()));
                    focus_and_scroll_later(format!("issue-row-{created_id}"));
                    spawn_local(async move {
                        TimeoutFuture::new(2_500).await;
                        if highlight_seq.try_get_untracked() == Some(hseq) {
                            let _ = highlight_issue_id.try_set(None);
                        }
                    });
                    fetch_issues(false);
                    if let Some(msg) = upload_warn {
                        ctx.show_toast("warn", format!("Reported, but photo upload failed: {msg}"));
                    } else if let Some((wid, pos)) = watch_return {
                        ctx.show_toast_with_action(
                            "ok",
                            "Reported. We'll update it here and notify you.",
                            "Back to watching",
                            Callback::new(move |()| {
                                ctx.toast.set(None);
                                ctx.return_to_watch(&wid, pos);
                            }),
                            8_000,
                        );
                    } else {
                        ctx.show_toast("ok", "Reported. We'll update it here and notify you.");
                    }
                }
                Err(err) => {
                    let _ = form_submitting.try_set(false);
                    form_error.try_set(Some(err.message));
                }
            }
        });
    };

    let save_triage = move |issue_id: String, focus_target: &'static str| {
        if triage_saving.get_untracked() {
            return;
        }
        triage_saving.set(true);
        let req = UpdateIssueRequest {
            status: Some(triage_status.get_untracked()),
            severity: Some(triage_severity.get_untracked()),
            admin_note: Some(triage_admin_note.get_untracked().trim().to_string()),
        };
        spawn_local(async move {
            let url = format!("/api/hub/issues/{issue_id}");
            let res = api_patch::<UpdateIssueRequest, IssueSummary>(&url, &req).await;
            if triage_saving.try_set(false).is_some() {
                return;
            }
            match res {
                Ok(_) => {
                    pending_detail_focus.try_set(Some(focus_target));
                    fetch_issues(false);
                    // Refresh in place: keeps any unsent comment draft.
                    load_detail(issue_id, DetailOpenSource::User);
                    ctx.show_toast("ok", "Issue updated.");
                }
                Err(err) => {
                    focus_later(focus_target);
                    ctx.show_toast("bad", err.message);
                }
            }
        });
    };

    let trigger_metadata_refresh = move |issue_id: String| {
        if refresh_busy.get_untracked() {
            return;
        }
        refresh_busy.set(true);
        spawn_local(async move {
            let url = format!("/api/hub/issues/{issue_id}/refresh-metadata");
            let res = api_post_empty::<RefreshMetadataResponse>(&url).await;
            let _ = refresh_busy.try_set(false);
            match res {
                Ok(resp) => ctx.show_toast("ok", resp.message),
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let delete_issue_screenshot = move |issue_id: String| {
        if screenshot_busy.get_untracked() {
            return;
        }
        screenshot_busy.set(true);
        spawn_local(async move {
            let url = format!("/api/hub/issues/{issue_id}/screenshot");
            let res = api_delete::<serde_json::Value>(&url).await;
            let _ = screenshot_busy.try_set(false);
            match res {
                Ok(_) => {
                    confirm_remove_screenshot.try_set(false);
                    fetch_issues(false);
                    load_detail(issue_id, DetailOpenSource::User);
                    ctx.show_toast("ok", "Photo removed.");
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let submit_merge = move |source_id: String| {
        if merge_busy.get_untracked() {
            return;
        }
        let target_id = merge_target_id.get_untracked().trim().to_string();
        if target_id.is_empty() {
            ctx.show_toast("bad", "Pick an active target issue to merge into.");
            return;
        }
        let note_clean = merge_note.get_untracked().trim().to_string();
        let req = MergeIssueRequest {
            target_issue_id: target_id,
            note: (!note_clean.is_empty()).then_some(note_clean),
        };
        merge_busy.set(true);
        spawn_local(async move {
            let url = format!("/api/hub/issues/{source_id}/merge");
            let res = api_post::<MergeIssueRequest, MergeIssueResponse>(&url, &req).await;
            let _ = merge_busy.try_set(false);
            match res {
                Ok(resp) => {
                    merge_open.try_set(false);
                    merge_note.try_set(String::new());
                    fetch_issues(false);
                    ctx.show_toast(
                        "ok",
                        format!(
                            "Merged duplicate (+{} vote(s) rolled up).",
                            resp.votes_added
                        ),
                    );
                    open_detail(resp.target.id);
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let submit_unmerge = move |source_id: String| {
        if unmerge_busy.get_untracked() {
            return;
        }
        unmerge_busy.set(true);
        spawn_local(async move {
            let url = format!("/api/hub/issues/{source_id}/unmerge");
            let res = api_post_empty::<IssueSummary>(&url).await;
            let _ = unmerge_busy.try_set(false);
            match res {
                Ok(reopened) => {
                    issues.try_update(|list| {
                        if let Some(item) = list.iter_mut().find(|i| i.id == reopened.id) {
                            *item = reopened.clone();
                        }
                    });
                    fetch_issues(false);
                    open_detail(reopened.id);
                    ctx.show_toast("ok", "Report unmerged and reopened.");
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let mark_resolved_by_reporter = move |issue_id: String| {
        if triage_saving.get_untracked() {
            return;
        }
        triage_saving.set(true);
        let req = UpdateIssueRequest {
            status: Some(IssueStatus::Resolved),
            severity: None,
            admin_note: None,
        };
        spawn_local(async move {
            let url = format!("/api/hub/issues/{issue_id}");
            let res = api_patch::<UpdateIssueRequest, IssueSummary>(&url, &req).await;
            if triage_saving.try_set(false).is_some() {
                return;
            }
            match res {
                Ok(_) => {
                    fetch_issues(false);
                    load_detail(issue_id, DetailOpenSource::User);
                    ctx.show_toast("ok", "Marked issue as resolved.");
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let delete_issue = move |issue_id: String| {
        if delete_busy.get_untracked() {
            return;
        }
        delete_busy.set(true);
        spawn_local(async move {
            let url = format!("/api/hub/issues/{issue_id}");
            let res = api_delete::<serde_json::Value>(&url).await;
            if delete_busy.try_set(false).is_some() {
                return;
            }
            match res {
                Ok(_) => {
                    if detail_id.get_untracked().as_deref() == Some(issue_id.as_str()) {
                        confirm_delete.set(false);
                        confirm_remove_screenshot.set(false);
                        comment_draft_notice.set(None);
                        detail_error.set(None);
                        detail_id.set(None);
                        detail_data.set(None);
                        clear_detail_url_param();
                        push_issues_workspace_sync();
                        restore_focus();
                    }
                    fetch_issues(false);
                    ctx.show_toast("ok", "Issue deleted.");
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let submit_comment = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if comment_submitting.get_untracked() {
            return;
        }
        let Some(issue_id) = detail_id.get_untracked() else {
            return;
        };
        let body = comment_body.get_untracked().trim().to_string();
        if body.is_empty() {
            return;
        }
        comment_submitting.set(true);
        let req = CreateIssueCommentRequest { body };
        spawn_local(async move {
            let url = format!(
                "/api/hub/issues/{}/comments",
                encode_uri_component(&issue_id)
            );
            let res = api_post::<CreateIssueCommentRequest, IssueComment>(&url, &req).await;
            if comment_submitting.try_set(false).is_some() {
                return;
            }
            match res {
                Ok(comment) => {
                    ctx.clear_draft(&format!("issue:comment:{issue_id}"));
                    comment_draft_notice.try_set(None);
                    let still_open =
                        detail_id.get_untracked().as_deref() == Some(issue_id.as_str());
                    if still_open {
                        comment_body.set(String::new());
                    }
                    detail_data.update(|opt| {
                        if let Some(d) = opt {
                            if d.issue.id == issue_id
                                && !d.comments.iter().any(|c| c.id == comment.id)
                            {
                                d.issue.comment_count += 1;
                                d.comments.push(comment);
                            }
                        }
                    });
                    issues.update(|list| {
                        if let Some(item) = list.iter_mut().find(|i| i.id == issue_id) {
                            item.comment_count = item.comment_count.max(
                                detail_data
                                    .with_untracked(|d| {
                                        d.as_ref()
                                            .filter(|x| x.issue.id == issue_id)
                                            .map(|x| x.issue.comment_count)
                                    })
                                    .unwrap_or(item.comment_count + 1),
                            );
                        }
                    });
                    if still_open {
                        focus_later(COMMENT_INPUT_ID);
                    }
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    // KPI strip: neutral numerals with semantic dots; a faint dash until the
    // first successful load so an outage never reads as a healthy green zero.
    let kpi_value = move |pick: fn(&IssueCounts) -> i64| {
        Signal::derive(move || {
            if has_loaded.get() {
                counts.with(|c| pick(c).to_string())
            } else {
                "—".to_string()
            }
        })
    };
    let kpi_tone = move |tone: &'static str| {
        Signal::derive(move || {
            if has_loaded.get() {
                tone.to_string()
            } else {
                "pending".to_string()
            }
        })
    };
    let kpi_open = kpi_value(|c| c.open);
    let kpi_inv = kpi_value(|c| c.investigating);
    let kpi_res = kpi_value(|c| c.resolved);
    let kpi_votes = kpi_value(|c| c.total_votes);

    let status_tabs: [(&'static str, &'static str); 5] = [
        ("", "All"),
        (IssueStatus::Open.as_str(), "Open"),
        (IssueStatus::Investigating.as_str(), "Investigating"),
        (IssueStatus::Resolved.as_str(), "Resolved"),
        (IssueStatus::WontFix.as_str(), "Won't fix"),
    ];

    let has_filters = Memo::new(move |_| {
        !filter_q_debounced.with(|q| q.trim().is_empty())
            || !filter_status.with(String::is_empty)
            || !filter_media_kind.with(String::is_empty)
            || !filter_platform.with(String::is_empty)
            || filter_mine.get()
    });

    // Phones fold the filter selects and My reports behind a "Filters" toggle;
    // its badge counts the settings in there that differ from the defaults.
    let filters_open = RwSignal::new(false);
    let changed_filter_count = Memo::new(move |_| {
        usize::from(!filter_status.with(String::is_empty))
            + usize::from(!filter_media_kind.with(String::is_empty))
            + usize::from(!filter_platform.with(String::is_empty))
            + usize::from(filter_sort.with(|s| s != "newest"))
            + usize::from(filter_mine.get())
    });

    let list_state = Memo::new(move |_| {
        if issues.with(|l| !l.is_empty()) {
            ListState::Rows
        } else if loading.get() {
            ListState::Skeleton
        } else if load_error.with(Option::is_some) && !has_loaded.get() {
            ListState::Failed
        } else {
            ListState::Empty {
                filtered: has_filters.get(),
            }
        }
    });

    // Delete flow shared by admin and reporter views: quiet ghost resting
    // button, inline confirm, focus moved to the safe "Cancel" choice.
    let delete_controls = move |issue_id: String| {
        move || {
            if confirm_delete.get() {
                let did = issue_id.clone();
                view! {
                    <>
                        <button
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-tone="bad"
                            disabled=move || delete_busy.get()
                            on:click=move |_| delete_issue(did.clone())
                        >
                            {move || if delete_busy.get() { "Deleting..." } else { "Confirm delete" }}
                        </button>
                        <button
                            id=DELETE_CANCEL_ID
                            type="button"
                            class="af-v2-btn af-v2-btn--sm"
                            data-variant="ghost"
                            disabled=move || delete_busy.get()
                            on:click=move |_| {
                                confirm_delete.set(false);
                                focus_later(DELETE_BTN_ID);
                            }
                        >
                            "Cancel"
                        </button>
                    </>
                }
                .into_any()
            } else {
                view! {
                    <button
                        id=DELETE_BTN_ID
                        type="button"
                        class="af-v2-btn af-v2-btn--sm"
                        data-variant="ghost"
                        data-tone="bad"
                        on:click=move |_| {
                            confirm_delete.set(true);
                            focus_later(DELETE_CANCEL_ID);
                        }
                    >
                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                        <span>"Delete issue"</span>
                    </button>
                }
                .into_any()
            }
        }
    };

    view! {
        <section
            class=move || {
                if detail_id.with(Option::is_some) {
                    "af-page mh-issues mh-issues--with-detail"
                } else {
                    "af-page mh-issues"
                }
            }
            data-ui="v2"
        >
            <div class="mh-issues-master">
            <header class="af-v2-page-head">
                <div class="af-v2-page-head-copy">
                    <h1 class="af-v2-page-title">"Help & Fixes"</h1>
                    <p class="af-v2-lede">
                        "Report buffering, missing subtitles, or channel hiccups — or tap Me too on an existing report."
                    </p>
                </div>
                <div class="af-v2-page-actions">
                    <button
                        type="button"
                        class="af-v2-btn af-v2-page-refresh"
                        data-variant="ghost"
                        title="Refresh"
                        disabled=move || loading.get()
                        on:click=move |_| fetch_issues(false)
                    >
                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                        <span class="af-v2-page-refresh-label">"Refresh"</span>
                    </button>
                    <button
                        id="issues-report-btn"
                        type="button"
                        class=move || {
                            if overlay_open() { "af-v2-btn" } else { "af-v2-btn-primary" }
                        }
                        on:click=move |_| open_report_drawer()
                    >
                        <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                        <span>"Report a problem"</span>
                    </button>
                </div>
            </header>

            <div class="af-v2-strip mh-issue-kpis">
                <KpiTile
                    label="Open"
                    value=kpi_open
                    meta="Needs review".to_string()
                    tone=kpi_tone("warn")
                    dot=true
                    pressed=Signal::derive(move || filter_status.with(|s| s == "open"))
                    on_click=Callback::new(move |_| toggle_status(IssueStatus::Open))
                />
                <KpiTile
                    label="Investigating"
                    value=kpi_inv
                    meta="In progress".to_string()
                    tone=kpi_tone("idle")
                    dot=true
                    pressed=Signal::derive(move || filter_status.with(|s| s == "investigating"))
                    on_click=Callback::new(move |_| toggle_status(IssueStatus::Investigating))
                />
                <KpiTile
                    label="Resolved"
                    value=kpi_res
                    meta="Fixed".to_string()
                    tone=kpi_tone("ok")
                    dot=true
                    pressed=Signal::derive(move || filter_status.with(|s| s == "resolved"))
                    on_click=Callback::new(move |_| toggle_status(IssueStatus::Resolved))
                />
                <KpiTile
                    label="Me-too votes"
                    value=kpi_votes
                    meta="By viewers".to_string()
                    tone=kpi_tone("accent")
                    dot=true
                    pressed=Signal::derive(move || filter_sort.with(|s| s == "votes"))
                    on_click=Callback::new(move |_| toggle_votes_sort())
                />
            </div>

            <div class="af-v2-panel af-v2-panel--pad af-v2-panel--toolbar">
                <div class="af-v2-toolbar mh-issue-toolbar">
                    <div class="af-v2-search af-v2-input-wrap">
                        <Icon name=IconName::Search class="af-icon af-v2-search-icon" />
                        <input
                            id=SEARCH_INPUT_ID
                            type="search"
                            class="af-v2-input af-v2-input--affix"
                            placeholder="Search problems…"
                            aria-label="Search problems"
                            autocomplete="off"
                            prop:value=move || filter_q_input.get()
                            on:keydown=move |ev| {
                                if ev.key() == "Escape" && !filter_q_input.get_untracked().is_empty() {
                                    ev.prevent_default();
                                    ev.stop_propagation();
                                    clear_search();
                                }
                            }
                            on:input=move |ev| {
                                let val = event_target_value(&ev);
                                filter_q_input.set(val.clone());
                                let seq = filter_q_seq.get_untracked().wrapping_add(1);
                                filter_q_seq.set(seq);
                                spawn_local(async move {
                                    TimeoutFuture::new(250).await;
                                    if filter_q_seq.try_get_untracked() != Some(seq) {
                                        return;
                                    }
                                    filter_q_debounced.try_set(val);
                                    push_issues_workspace_sync();
                                });
                            }
                        />
                        {move || {
                            (!filter_q_input.with(String::is_empty)).then(|| {
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-input-affix"
                                        aria-label="Clear search"
                                        title="Clear search"
                                        on:click=move |_| {
                                            clear_search();
                                            focus_by_id(SEARCH_INPUT_ID);
                                        }
                                    >
                                        <Icon name=IconName::X class="af-icon--sm" />
                                    </button>
                                }
                            })
                        }}
                    </div>

                    // Phone only (hidden by CSS elsewhere): opens the filters below.
                    <button
                        type="button"
                        class="af-v2-btn mh-issue-filters-btn"
                        aria-expanded=move || filters_open.get().to_string()
                        aria-controls="issue-filter-selects"
                        aria-label=move || match changed_filter_count.get() {
                            0 => "Filters".to_string(),
                            n => format!("Filters, {n} set"),
                        }
                        on:click=move |_| filters_open.update(|v| *v = !*v)
                    >
                        <Icon name=IconName::SlidersHorizontal class="af-icon--sm" />
                        <span>"Filters"</span>
                        {move || {
                            let n = changed_filter_count.get();
                            (n > 0).then(|| view! { <span class="mh-issue-filters-count">{n}</span> })
                        }}
                        <Icon name=IconName::ChevronDown class="af-icon--sm mh-issue-filters-chevron" />
                    </button>

                    <div class="af-v2-seg mh-issue-status-seg" role="group" aria-label="Filter by issue status">
                        {status_tabs
                            .into_iter()
                            .map(|(val, label)| {
                                view! {
                                    <button
                                        type="button"
                                        class=move || {
                                            if filter_status.with(|s| s.as_str() == val) {
                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                            } else {
                                                "af-v2-seg-btn"
                                            }
                                        }
                                        aria-pressed=move || filter_status.with(|s| s.as_str() == val).to_string()
                                        on:click=move |_| {
                                            filter_status.set(val.to_string());
                                            push_issues_workspace_sync();
                                        }
                                    >
                                        {label}
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>

                    <div
                        id="issue-filter-selects"
                        class=move || {
                            if filters_open.get() {
                                "mh-issue-selects mh-issue-selects--open"
                            } else {
                                "mh-issue-selects"
                            }
                        }
                    >
                        // Phones swap the five-segment status control for this select.
                        <select
                            class="af-v2-select mh-issue-status-select"
                            aria-label="Filter by issue status"
                            prop:value=move || filter_status.get()
                            on:change=move |ev| {
                                filter_status.set(event_target_value(&ev));
                                push_issues_workspace_sync();
                            }
                        >
                            {status_tabs
                                .into_iter()
                                .map(|(val, label)| {
                                    let text = if val.is_empty() { "All statuses" } else { label };
                                    view! { <option value=val>{text}</option> }
                                })
                                .collect_view()}
                        </select>

                        <select
                            id="issues-filter-media"
                            class="af-v2-select"
                            aria-label="Filter by media type"
                            prop:value=move || filter_media_kind.get()
                            on:change=move |ev| {
                                filter_media_kind.set(event_target_value(&ev));
                                push_issues_workspace_sync();
                            }
                        >
                            <option value="">"All media"</option>
                            {MediaKind::ISSUE_CHOICES
                                .into_iter()
                                .map(|k| view! { <option value=k.as_str()>{k.label()}</option> })
                                .collect_view()}
                        </select>

                        <select
                            id="issues-filter-platform"
                            class="af-v2-select"
                            aria-label="Filter by platform"
                            prop:value=move || filter_platform.get()
                            on:change=move |ev| {
                                filter_platform.set(event_target_value(&ev));
                                push_issues_workspace_sync();
                            }
                        >
                            <option value="">"All devices"</option>
                            {Platform::ALL
                                .into_iter()
                                .map(|p| view! { <option value=p.as_str()>{p.label()}</option> })
                                .collect_view()}
                        </select>

                        <select
                            id="issues-sort-select"
                            class="af-v2-select"
                            aria-label="Sort problems"
                            prop:value=move || filter_sort.get()
                            on:change=move |ev| {
                                filter_sort.set(event_target_value(&ev));
                                push_issues_workspace_sync();
                            }
                        >
                            <option value="newest">"Newest"</option>
                            <option value="votes">"Most me-too votes"</option>
                            <option value="updated">"Recently updated"</option>
                        </select>

                        <button
                            type="button"
                            class=move || {
                                if filter_mine.get() {
                                    "af-v2-btn af-v2-btn--active mh-issue-mine-btn"
                                } else {
                                    "af-v2-btn mh-issue-mine-btn"
                                }
                            }
                            aria-pressed=move || filter_mine.get().to_string()
                            on:click=move |_| {
                                filter_mine.update(|v| *v = !*v);
                                push_issues_workspace_sync();
                            }
                        >
                            <Icon name=IconName::User class="af-icon--sm" />
                            <span>"My reports"</span>
                        </button>
                    </div>
                </div>
            </div>

            {move || {
                (has_loaded.get() && !loading.get()).then(|| {
                    let count = issues.with(Vec::len);
                    let more = has_more.get();
                    let filtered = has_filters.get();
                    let count_text = if count == 0 {
                        if filtered {
                            "No reports match".to_string()
                        } else {
                            "0 reports".to_string()
                        }
                    } else if more {
                        format!("Showing {count}+ reports")
                    } else if count == 1 {
                        "1 report".to_string()
                    } else {
                        format!("{count} reports")
                    };
                    view! {
                        <div class="mh-issue-results-bar" role="status" aria-live="polite">
                            <span>{count_text}</span>
                            {filtered.then(|| {
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--xs"
                                        data-variant="ghost"
                                        on:click=move |_| {
                                            filter_status.set(String::new());
                                            filter_media_kind.set(String::new());
                                            filter_platform.set(String::new());
                                            filter_mine.set(false);
                                            clear_search();
                                        }
                                    >
                                        "Clear filters"
                                    </button>
                                }
                            })}
                        </div>
                    }
                })
            }}

            {move || {
                load_error.get().map(|err| {
                    view! {
                        <Callout tone="bad" title="Could not load issues" body=err>
                            <button
                                type="button"
                                class="af-v2-btn af-v2-btn--sm"
                                on:click=move |_| fetch_issues(false)
                            >
                                "Retry"
                            </button>
                        </Callout>
                    }
                })
            }}

            {move || match list_state.get() {
                ListState::Failed => ().into_any(),
                ListState::Skeleton => view! {
                    <div class="af-v2-panel mh-issue-list" role="status" aria-busy="true" aria-label="Loading issues">
                        <div class="af-v2-panel--pad af-v2-rows">
                            {(0..4).map(|_| view! { <div class="af-v2-skeleton" /> }).collect_view()}
                        </div>
                    </div>
                }
                .into_any(),
                ListState::Empty { filtered } => view! {
                    <div class="af-v2-panel mh-issue-list">
                        <EmptyState
                            icon=IconName::CircleAlert
                            title=if filtered { "No matching issues" } else { "No issues reported yet" }
                            hint=if filtered {
                                "Try clearing your active filters to see all reports."
                            } else {
                                "If something buffers, won't play, or has missing subtitles, report it here."
                            }
                        >
                            {if filtered {
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        on:click=move |_| {
                                            filter_status.set(String::new());
                                            filter_media_kind.set(String::new());
                                            filter_platform.set(String::new());
                                            filter_mine.set(false);
                                            clear_search();
                                        }
                                    >
                                        "Clear filters"
                                    </button>
                                }
                                .into_any()
                            } else {
                                view! {
                                    <button
                                        type="button"
                                        class="af-v2-btn af-v2-btn--sm"
                                        data-tone="accent"
                                        on:click=move |_| open_report_drawer()
                                    >
                                        "Report first issue"
                                    </button>
                                }
                                .into_any()
                            }}
                        </EmptyState>
                    </div>
                }
                .into_any(),
                ListState::Rows => view! {
                    <div class="af-v2-panel mh-issue-list">
                        <For
                            each=move || issues.get()
                            key=|i| {
                                (
                                    i.id.clone(),
                                    i.status,
                                    i.severity,
                                    i.vote_count,
                                    i.viewer_voted,
                                    i.comment_count,
                                    i.updated_at.clone(),
                                )
                            }
                            children=move |issue| {
                                let id_vote = issue.id.clone();
                                let id_open = issue.id.clone();
                                let vote_btn_id = format!("issue-vote-{}", issue.id);
                                let main_btn_id = format!("issue-row-{}", issue.id);
                                let summary_lc = issue.summary.to_lowercase();
                                let symptom = issue
                                    .symptom
                                    .clone()
                                    .map(|s| s.trim().to_string())
                                    .filter(|s| {
                                        !s.is_empty()
                                            && !s.eq_ignore_ascii_case("other")
                                            && !summary_lc.contains(&s.to_lowercase())
                                    });
                                // (text, tooltip, detail, keep with the fact before): the
                                // media fact's bracketed detail is its own span, which phones
                                // leave out, and the time never wraps away from its reporter.
                                let mut meta: Vec<(String, Option<String>, Option<String>, bool)> = vec![
                                    (unbreakable(issue.platform.label()), None, None, false),
                                    (
                                        unbreakable(&media_line(&issue)),
                                        None,
                                        media_detail_suffix(&issue).map(|d| unbreakable(&d)),
                                        false,
                                    ),
                                ];
                                if let Some(sym) = symptom {
                                    meta.push((unbreakable(&sym), None, None, false));
                                }
                                meta.push((unbreakable(&issue.reporter.display_name), None, None, false));
                                meta.push((
                                    unbreakable(&fmt_relative_time(&issue.created_at)),
                                    Some(fmt_date_time(&issue.created_at)),
                                    None,
                                    true,
                                ));
                                if issue.comment_count > 0 {
                                    meta.push((
                                        unbreakable(&plural(issue.comment_count, "comment", "comments")),
                                        None,
                                        None,
                                        false,
                                    ));
                                }
                                let excerpt = truncate_excerpt(&issue.description, 150);
                                let show_severity =
                                    matches!(issue.severity, IssueSeverity::High | IssueSeverity::Outage);
                                let row_id_active = issue.id.clone();
                                let vote_label = format!(
                                    "Me too, {}",
                                    plural(issue.vote_count, "vote", "votes")
                                );

                                view! {
                                    <div class=move || {
                                        let is_open = detail_id.get().as_deref() == Some(row_id_active.as_str());
                                        let is_hi = highlight_issue_id.get().as_deref() == Some(row_id_active.as_str());
                                        if is_open || is_hi {
                                            "mh-issue-row mh-issue-row--active"
                                        } else {
                                            "mh-issue-row"
                                        }
                                    }>
                                        <button
                                            id=vote_btn_id
                                            type="button"
                                            class=if issue.viewer_voted {
                                                "mh-issue-vote mh-issue-vote--active"
                                            } else {
                                                "mh-issue-vote"
                                            }
                                            aria-pressed=issue.viewer_voted.to_string()
                                            title="Me too"
                                            aria-label=vote_label
                                            on:click=move |_| toggle_vote(id_vote.clone())
                                        >
                                            <Icon name=IconName::ThumbsUp class="af-icon--sm" />
                                            <span class="mh-issue-vote-num">{issue.vote_count}</span>
                                            <span class="mh-issue-vote-label">
                                                {if issue.viewer_voted { "Voted" } else { "Me too" }}
                                            </span>
                                        </button>

                                        <button
                                            id=main_btn_id
                                            type="button"
                                            class="mh-issue-main"
                                            on:click=move |_| open_detail(id_open.clone())
                                        >
                                            <span class="mh-issue-top">
                                                <span class="mh-issue-title">{issue.summary.clone()}</span>
                                                // Severity first, status last: the status chip keeps one
                                                // slot at the end of the group on every layout.
                                                <span class="mh-issue-badges">
                                                    {show_severity.then(|| view! {
                                                        <Chip tone=severity_tone(issue.severity) xs=true>
                                                            {severity_label(issue.severity)}
                                                        </Chip>
                                                    })}
                                                    <Chip tone=status_tone(issue.status) xs=true>
                                                        {issue.status.label()}
                                                    </Chip>
                                                </span>
                                            </span>
                                            {(!excerpt.is_empty()).then(|| view! {
                                                <span class="mh-issue-excerpt">{excerpt}</span>
                                            })}
                                            <span class="mh-issue-meta">
                                                {meta
                                                    .into_iter()
                                                    .map(|(text, title, detail, glued)| view! {
                                                        <span
                                                            class=if glued {
                                                                "mh-issue-meta-item mh-issue-meta-item--glued"
                                                            } else {
                                                                "mh-issue-meta-item"
                                                            }
                                                            title=title
                                                        >
                                                            <span class="mh-issue-meta-text">
                                                                {text}
                                                                {detail.map(|d| view! {
                                                                    <span class="mh-issue-meta-detail">{d}</span>
                                                                })}
                                                            </span>
                                                        </span>
                                                    })
                                                    .collect_view()}
                                            </span>
                                        </button>

                                        <span class="mh-issue-aside" aria-hidden="true">
                                            <Icon name=IconName::ChevronRight class="af-icon--sm" />
                                        </span>
                                    </div>
                                }
                            }
                        />

                        {move || {
                            has_more.get().then(|| {
                                view! {
                                    <div class="mh-issue-more">
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            disabled=move || loading_more.get()
                                            on:click=move |_| fetch_issues(true)
                                        >
                                            {move || if loading_more.get() { "Loading more..." } else { "Load more" }}
                                        </button>
                                    </div>
                                }
                            })
                        }}
                    </div>
                }
                .into_any(),
            }}
            </div>

            <Show when=move || report_open.get()>
                {move || {
                    let placeholder_summary = move || {
                        let title = form_media_title.get();
                        let title = title.trim();
                        if title.is_empty() {
                            return "Filled in from the title, problem, and device".to_string();
                        }
                        let symptom = form_symptom.get();
                        match form_platform.get() {
                            Some(p) => derive_issue_summary(title, symptom.as_deref(), p),
                            None => {
                                let raw = match symptom.as_deref().map(str::trim) {
                                    Some(s) if !s.is_empty() => format!("{title} — {s}"),
                                    _ => title.to_string(),
                                };
                                raw.chars().take(MAX_ISSUE_SUMMARY_CHARS).collect()
                            }
                        }
                    };
                    view! {
                        <div
                            class="mh-backdrop"
                            on:pointerdown=backdrop_pointerdown
                            on:click=move |ev| {
                                if backdrop_released(&ev) {
                                    close_report();
                                }
                            }
                        >
                            <div
                                id=REPORT_DRAWER_ID
                                class="mh-drawer mh-drawer--report"
                                role="dialog"
                                aria-modal="true"
                                aria-labelledby="report-issue-title"
                                aria-describedby="report-issue-sub"
                                tabindex="-1"
                                on:keydown=trap_report
                            >
                                <div class="mh-dialog-head">
                                    <div class="mh-dialog-head-copy">
                                        <h2 id="report-issue-title" class="mh-dialog-title">
                                            "Report a problem"
                                        </h2>
                                        <p id="report-issue-sub" class="mh-dialog-sub">
                                            "Three quick steps so we know what device and title to check."
                                        </p>
                                        {move || {
                                            return_watch_item_id.get().map(|wid| {
                                                // Go back to the player's own entry (or replace
                                                // this one) so player Back doesn't reopen the
                                                // report; the href serves new-tab opens.
                                                let pos = return_watch_pos.get();
                                                let href = crate::watch_return_path(&wid, pos);
                                                view! {
                                                    <a
                                                        href=href
                                                        class="af-v2-btn af-v2-btn--xs mh-report-back-watch"
                                                        data-variant="ghost"
                                                        on:click=move |ev: web_sys::MouseEvent| {
                                                            if ev.button() == 0
                                                                && !ev.ctrl_key()
                                                                && !ev.meta_key()
                                                                && !ev.shift_key()
                                                                && !ev.alt_key()
                                                            {
                                                                ev.prevent_default();
                                                                ctx.return_to_watch(&wid, pos);
                                                            }
                                                        }
                                                    >
                                                        <Icon name=IconName::ArrowLeft class="af-icon--sm" />
                                                        <span>"Back to watching"</span>
                                                    </a>
                                                }
                                            })
                                        }}
                                    </div>
                                    <button
                                        id=REPORT_CLOSE_ID
                                        type="button"
                                        class="af-v2-icon-btn"
                                        data-variant="ghost"
                                        aria-label="Close"
                                        aria-disabled=move || form_submitting.get().then_some("true")
                                        on:click=move |_| close_report()
                                    >
                                        <Icon name=IconName::X class="af-icon" />
                                    </button>
                                </div>

                                <form class="mh-drawer-form" novalidate=true on:submit=submit_report>
                                    <div class="mh-dialog-body">
                                        {move || {
                                            wizard_draft_notice.get().map(|(dev_label, pending_draft)| {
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
                                                                        apply_wizard_draft(&draft);
                                                                        wizard_draft_notice.set(Some((dev_label.clone(), None)));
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
                                        {move || {
                                            form_error.get().map(|err| {
                                                view! {
                                                    <Callout tone="bad" title="Check required details" body=err />
                                                }
                                            })
                                        }}

                                        {move || {
                                            (!playback_dismissed.get())
                                                .then(|| playback_suggestion.get())
                                                .flatten()
                                                .map(|sug| {
                                                    let sug_apply = sug.clone();
                                                    let when_label = if sug.is_active_now {
                                                        "Watching now"
                                                    } else {
                                                        "Recently played"
                                                    };
                                                    let pos = sug
                                                        .position_label
                                                        .clone()
                                                        .map(|p| format!(" at\u{a0}{p}"))
                                                        .unwrap_or_default();
                                                    let detail_line = sug
                                                        .media_detail
                                                        .clone()
                                                        .map(|d| format!(" · {d}"))
                                                        .unwrap_or_default();
                                                    view! {
                                                        <div class="mh-playback-suggest">
                                                            <div class="mh-playback-suggest-copy">
                                                                <span class="mh-playback-suggest-eyebrow">{when_label}</span>
                                                                <p class="mh-playback-suggest-text">
                                                                    <span class="mh-playback-suggest-what">
                                                                        <strong>{sug.media_title.clone()}</strong>
                                                                        {detail_line}
                                                                    </span>
                                                                    <span class="mh-playback-suggest-where">
                                                                        {format!(
                                                                            "{}{pos}",
                                                                            keep_parentheticals_together(&sug.device_label),
                                                                        )}
                                                                    </span>
                                                                </p>
                                                            </div>
                                                            <div class="mh-playback-suggest-actions">
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--sm"
                                                                    data-tone="accent"
                                                                    on:click=move |_| {
                                                                        form_platform.set(Some(sug_apply.platform));
                                                                        form_platform_details.set(sug_apply.device_label.clone());
                                                                        form_media_kind.set(sug_apply.media_kind);
                                                                        form_media_item_id.set(sug_apply.media_item_id.clone());
                                                                        form_media_title.set(sug_apply.media_title.clone());
                                                                        if form_media_detail.get_untracked().trim().is_empty() {
                                                                            if let Some(ref d) = sug_apply.media_detail {
                                                                                form_media_detail.set(d.clone());
                                                                            }
                                                                        }
                                                                        form_snapshot_token.set(Some(sug_apply.snapshot_token.clone()));
                                                                        playback_dismissed.set(true);
                                                                        schedule_wizard_draft_push();
                                                                        trigger_duplicate_check(
                                                                            sug_apply.media_item_id.clone(),
                                                                            sug_apply.media_title.clone(),
                                                                            sug_apply.media_kind,
                                                                        );
                                                                    }
                                                                >
                                                                    "Yes, use this"
                                                                </button>
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--sm"
                                                                    data-variant="ghost"
                                                                    on:click=move |_| playback_dismissed.set(true)
                                                                >
                                                                    "Dismiss"
                                                                </button>
                                                            </div>
                                                        </div>
                                                    }
                                                })
                                        }}

                                        <section class="mh-form-section" aria-labelledby="issue-step-1">
                                            <h3 id="issue-step-1" class="mh-form-step-title">
                                                <span class="mh-step-num" aria-hidden="true">"1"</span>
                                                <span>"Which device had the issue?"</span>
                                            </h3>
                                            <div
                                                class=move || {
                                                    if err_platform.get().is_some() {
                                                        "mh-platform-grid mh-field--invalid"
                                                    } else {
                                                        "mh-platform-grid"
                                                    }
                                                }
                                                role="group"
                                                aria-labelledby="issue-step-1"
                                                aria-invalid=move || err_platform.get().is_some().then_some("true")
                                                aria-describedby=move || err_platform.get().map(|_| "issue-step1-error")
                                            >
                                                {Platform::ALL
                                                    .into_iter()
                                                    .enumerate()
                                                    .map(|(idx, p)| {
                                                        view! {
                                                            <button
                                                                id=(idx == 0).then_some(PLATFORM_FIRST_ID)
                                                                type="button"
                                                                class="mh-platform-tile"
                                                                aria-pressed=move || (form_platform.get() == Some(p)).to_string()
                                                                on:click=move |_| {
                                                                    form_platform.set(Some(p));
                                                                    err_platform.set(None);
                                                                    schedule_wizard_draft_push();
                                                                    if form_error.with_untracked(Option::is_some) {
                                                                        form_error.set(None);
                                                                    }
                                                                }
                                                            >
                                                                <Icon name=platform_icon(p) class="af-icon--sm" />
                                                                <span class="mh-platform-label">{p.label()}</span>
                                                            </button>
                                                        }
                                                    })
                                                    .collect_view()}
                                            </div>
                                            {move || err_platform.get().map(|msg| view! {
                                                <p id="issue-step1-error" class="af-v2-hint mh-field-error" role="alert">{msg}</p>
                                            })}
                                            <div class="af-v2-field">
                                                <label class="af-v2-label" for="issue-platform-detail">
                                                    "App or device detail (optional)"
                                                </label>
                                                <input
                                                    id="issue-platform-detail"
                                                    type="text"
                                                    class="af-v2-input"
                                                    placeholder="e.g. Living room Roku, Safari on iPad"
                                                    maxlength=MAX_PLATFORM_DETAIL_CHARS as i64
                                                    prop:value=move || form_platform_details.get()
                                                    on:input=move |ev| {
                                                        form_platform_details.set(event_target_value(&ev));
                                                        schedule_wizard_draft_push();
                                                    }
                                                />
                                            </div>
                                        </section>

                                        <section class="mh-form-section" aria-labelledby="issue-step-2">
                                            <h3 id="issue-step-2" class="mh-form-step-title">
                                                <span class="mh-step-num" aria-hidden="true">"2"</span>
                                                <span>"What were you watching?"</span>
                                            </h3>
                                            <div class="af-v2-seg" role="group" aria-label="Media category">
                                                {MediaKind::ISSUE_CHOICES
                                                    .into_iter()
                                                    .map(|kind| {
                                                        view! {
                                                            <button
                                                                type="button"
                                                                class=move || {
                                                                    let selected = form_media_kind.get();
                                                                    let active = selected == kind
                                                                        || (kind == MediaKind::Series
                                                                            && selected == MediaKind::Episode);
                                                                    if active {
                                                                        "af-v2-seg-btn af-v2-seg-btn--active"
                                                                    } else {
                                                                        "af-v2-seg-btn"
                                                                    }
                                                                }
                                                                aria-pressed=move || {
                                                                    let selected = form_media_kind.get();
                                                                    (selected == kind
                                                                        || (kind == MediaKind::Series
                                                                            && selected == MediaKind::Episode))
                                                                        .to_string()
                                                                }
                                                                on:click=move |_| {
                                                                    form_media_kind.set(kind);
                                                                    form_media_item_id.set(None);
                                                                    suggest_seq.update(|s| *s = s.wrapping_add(1));
                                                                    suggest_open.set(false);
                                                                    suggest_active.set(None);
                                                                    schedule_wizard_draft_push();
                                                                    trigger_duplicate_check(None, form_media_title.get_untracked(), kind);
                                                                }
                                                            >
                                                                {kind.label()}
                                                            </button>
                                                        }
                                                    })
                                                    .collect_view()}
                                            </div>

                                            <div class="af-v2-field mh-suggest-field">
                                                <label class="af-v2-label" for=MEDIA_TITLE_ID>
                                                    {move || match form_media_kind.get() {
                                                        MediaKind::General => "Subject or area",
                                                        MediaKind::LiveTv => "Channel or program name",
                                                        _ => "Title",
                                                    }}
                                                </label>
                                                <input
                                                    id=MEDIA_TITLE_ID
                                                    type="text"
                                                    class=move || {
                                                        if err_title.get().is_some() {
                                                            "af-v2-input mh-input--invalid"
                                                        } else {
                                                            "af-v2-input"
                                                        }
                                                    }
                                                    role="combobox"
                                                    aria-autocomplete="list"
                                                    aria-expanded=move || suggest_visible().to_string()
                                                    aria-controls=SUGGEST_LIST_ID
                                                    aria-activedescendant=move || {
                                                        if suggest_visible() {
                                                            suggest_active.get().map(|i| format!("issue-suggest-opt-{i}"))
                                                        } else {
                                                            None
                                                        }
                                                    }
                                                    aria-invalid=move || err_title.get().is_some().then_some("true")
                                                    aria-describedby=move || {
                                                        if err_title.get().is_some() {
                                                            "issue-step2-error issue-media-title-hint"
                                                        } else {
                                                            "issue-media-title-hint"
                                                        }
                                                    }
                                                    autocomplete="off"
                                                    placeholder=move || match form_media_kind.get() {
                                                        MediaKind::Series | MediaKind::Episode => "e.g. Severance",
                                                        MediaKind::Movie => "e.g. Dune: Part Two",
                                                        MediaKind::LiveTv => "e.g. Local News HD",
                                                        MediaKind::YouTube => "e.g. Video title or YouTube ID",
                                                        MediaKind::Music => "e.g. Song, album, or artist",
                                                        MediaKind::General | MediaKind::Unknown => "e.g. Subtitle downloads or login",
                                                    }
                                                    maxlength=MAX_MEDIA_TITLE_CHARS as i64
                                                    required=true
                                                    prop:value=move || form_media_title.get()
                                                    on:keydown=title_keydown
                                                    on:input=move |ev| {
                                                        let val = event_target_value(&ev);
                                                        let mk = form_media_kind.get_untracked();
                                                        form_media_title.set(val.clone());
                                                        form_media_item_id.set(None);
                                                        if !val.trim().is_empty() {
                                                            err_title.set(None);
                                                            if form_error.with_untracked(Option::is_some) {
                                                                form_error.set(None);
                                                            }
                                                        }
                                                        schedule_wizard_draft_push();
                                                        trigger_suggest(val.clone(), mk);
                                                        trigger_duplicate_check(None, val, mk);
                                                    }
                                                />
                                                {move || err_title.get().map(|msg| view! {
                                                    <p id="issue-step2-error" class="af-v2-hint mh-field-error" role="alert">{msg}</p>
                                                })}
                                                <span id="issue-media-title-hint" class="af-v2-hint">
                                                    {move || match form_media_kind.get() {
                                                        MediaKind::General => "Describe the part of the app that misbehaved.",
                                                        _ => "Start typing to pick from your library, or enter it freely.",
                                                    }}
                                                </span>
                                                {move || {
                                                    let items = suggest_items.get();
                                                    (suggest_open.get() && !items.is_empty()).then(|| {
                                                        view! {
                                                            <div
                                                                id=SUGGEST_LIST_ID
                                                                class="mh-suggest-list"
                                                                role="listbox"
                                                                aria-label="Library matches"
                                                            >
                                                                {items
                                                                    .into_iter()
                                                                    .enumerate()
                                                                    .map(|(idx, item)| {
                                                                        let meta = match (item.year, item.subtitle.as_deref()) {
                                                                            (Some(y), Some(s)) => format!("{} · {y} · {s}", item.kind.label()),
                                                                            (Some(y), None) => format!("{} · {y}", item.kind.label()),
                                                                            (None, Some(s)) => format!("{} · {s}", item.kind.label()),
                                                                            (None, None) => item.kind.label().to_string(),
                                                                        };
                                                                        let title = item.title.clone();
                                                                        view! {
                                                                            <button
                                                                                id=format!("issue-suggest-opt-{idx}")
                                                                                type="button"
                                                                                tabindex="-1"
                                                                                role="option"
                                                                                class=move || {
                                                                                    if suggest_active.get() == Some(idx) {
                                                                                        "mh-suggest-item mh-suggest-item--active"
                                                                                    } else {
                                                                                        "mh-suggest-item"
                                                                                    }
                                                                                }
                                                                                aria-selected=move || (suggest_active.get() == Some(idx)).to_string()
                                                                                on:mousedown=move |ev| ev.prevent_default()
                                                                                on:mouseenter=move |_| suggest_active.set(Some(idx))
                                                                                on:click=move |_| {
                                                                                    pick_suggestion(item.clone());
                                                                                    focus_by_id(MEDIA_TITLE_ID);
                                                                                }
                                                                            >
                                                                                <span class="mh-suggest-title">{title}</span>
                                                                                <span class="mh-picker-item-meta">{meta}</span>
                                                                            </button>
                                                                        }
                                                                    })
                                                                    .collect_view()}
                                                            </div>
                                                        }
                                                    })
                                                }}
                                            </div>

                                            {move || {
                                                let dups = duplicate_matches.get();
                                                (!dups.is_empty()).then(|| {
                                                    view! {
                                                        <div id=DUP_CARD_ID class="mh-dup-card" role="status" aria-live="polite">
                                                            <div class="mh-dup-head">
                                                                <Icon name=IconName::TriangleAlert class="af-icon--sm" />
                                                                <strong>"Already reported — tap \"Me too\" instead?"</strong>
                                                            </div>
                                                            <div class="mh-dup-list">
                                                                {dups.into_iter().map(|m| {
                                                                    let vid = m.id.clone();
                                                                    let oid = m.id.clone();
                                                                    view! {
                                                                        <div class="mh-dup-row">
                                                                            <div class="mh-dup-copy">
                                                                                <div class="mh-dup-title">{m.summary}</div>
                                                                                <div class="mh-dup-meta">
                                                                                    <Chip tone=status_tone(m.status) xs=true>{m.status.label()}</Chip>
                                                                                    <span>{format!("{} · {} votes", m.platform.label(), m.vote_count)}</span>
                                                                                </div>
                                                                            </div>
                                                                            <div class="mh-dup-actions">
                                                                                <button
                                                                                    type="button"
                                                                                    class=if m.viewer_voted { "af-v2-btn af-v2-btn--xs af-v2-btn--active" } else { "af-v2-btn af-v2-btn--xs" }
                                                                                    on:click=move |_| toggle_vote(vid.clone())
                                                                                >
                                                                                    <Icon name=IconName::ThumbsUp class="af-icon--sm" />
                                                                                    <span>{if m.viewer_voted { "Voted" } else { "Me too" }}</span>
                                                                                </button>
                                                                                <button
                                                                                    type="button"
                                                                                    class="af-v2-btn af-v2-btn--xs"
                                                                                    data-variant="ghost"
                                                                                    on:click=move |_| open_detail(oid.clone())
                                                                                >
                                                                                    "View"
                                                                                </button>
                                                                            </div>
                                                                        </div>
                                                                    }
                                                                }).collect_view()}
                                                            </div>
                                                        </div>
                                                    }
                                                })
                                            }}

                                            <div class="af-v2-field">
                                                <label class="af-v2-label" for="issue-media-detail">
                                                    {move || match form_media_kind.get() {
                                                        MediaKind::Series | MediaKind::Episode => "Season / episode (optional)",
                                                        MediaKind::LiveTv => "Channel number / time (optional)",
                                                        MediaKind::Movie => "Where in the movie? (optional)",
                                                        MediaKind::YouTube => "Video timestamp or client (optional)",
                                                        MediaKind::Music => "Track timestamp or playlist (optional)",
                                                        MediaKind::General | MediaKind::Unknown => "Area / detail (optional)",
                                                    }}
                                                </label>
                                                <input
                                                    id="issue-media-detail"
                                                    type="text"
                                                    class="af-v2-input"
                                                    placeholder=move || match form_media_kind.get() {
                                                        MediaKind::Series | MediaKind::Episode => "e.g. S02E05",
                                                        MediaKind::LiveTv => "e.g. Ch 7.1 at 8:00 PM",
                                                        MediaKind::Movie => "e.g. Around 42 minutes in",
                                                        MediaKind::YouTube => "e.g. 04:15 · Buffering or SponsorBlock",
                                                        MediaKind::Music => "e.g. 01:30 · Lyrics or playback skip",
                                                        MediaKind::General | MediaKind::Unknown => "e.g. Home screen or subtitle settings",
                                                    }
                                                    maxlength=MAX_MEDIA_DETAIL_CHARS as i64
                                                    prop:value=move || form_media_detail.get()
                                                    on:input=move |ev| {
                                                        form_media_detail.set(event_target_value(&ev));
                                                        schedule_wizard_draft_push();
                                                    }
                                                />
                                            </div>
                                        </section>

                                        <section class="mh-form-section" aria-labelledby="issue-step-3">
                                            <h3 id="issue-step-3" class="mh-form-step-title">
                                                <span class="mh-step-num" aria-hidden="true">"3"</span>
                                                <span>"What went wrong?"</span>
                                            </h3>
                                            <div class="mh-symptom-grid" role="group" aria-labelledby="issue-step-3">
                                                {SYMPTOM_PRESETS
                                                    .into_iter()
                                                    .enumerate()
                                                    .map(|(idx, sym)| {
                                                        view! {
                                                            <button
                                                                id=(idx == 0).then_some(SYMPTOM_FIRST_ID)
                                                                type="button"
                                                                class="mh-symptom-chip"
                                                                aria-pressed=move || {
                                                                    (form_symptom.get().as_deref() == Some(sym)).to_string()
                                                                }
                                                                on:click=move |_| {
                                                                    if form_symptom.get_untracked().as_deref() == Some(sym) {
                                                                        form_symptom.set(None);
                                                                    } else {
                                                                        form_symptom.set(Some(sym.to_string()));
                                                                        if !sym.eq_ignore_ascii_case("other") {
                                                                            err_desc.set(None);
                                                                        }
                                                                    }
                                                                    schedule_wizard_draft_push();
                                                                }
                                                            >
                                                                {sym}
                                                            </button>
                                                        }
                                                    })
                                                    .collect_view()}
                                            </div>

                                            <div class="af-v2-field">
                                                <span id="issue-severity-label" class="af-v2-label">"How bad is it?"</span>
                                                <div class="af-v2-seg" role="group" aria-labelledby="issue-severity-label">
                                                    {IssueSeverity::ALL
                                                        .into_iter()
                                                        .map(|sev| {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class=move || {
                                                                        if form_severity.get() == sev {
                                                                            "af-v2-seg-btn af-v2-seg-btn--active"
                                                                        } else {
                                                                            "af-v2-seg-btn"
                                                                        }
                                                                    }
                                                                    aria-pressed=move || (form_severity.get() == sev).to_string()
                                                                    on:click=move |_| {
                                                                        form_severity.set(sev);
                                                                        schedule_wizard_draft_push();
                                                                    }
                                                                >
                                                                    {severity_label(sev)}
                                                                </button>
                                                            }
                                                        })
                                                        .collect_view()}
                                                </div>
                                            </div>

                                            <div class="af-v2-field">
                                                <label class="af-v2-label" for=DESCRIPTION_ID>
                                                    {move || {
                                                        if description_required() {
                                                            "What happened?"
                                                        } else {
                                                            "Extra details (optional)"
                                                        }
                                                    }}
                                                </label>
                                                <textarea
                                                    id=DESCRIPTION_ID
                                                    class=move || {
                                                        if err_desc.get().is_some() {
                                                            "af-v2-textarea mh-input--invalid"
                                                        } else {
                                                            "af-v2-textarea"
                                                        }
                                                    }
                                                    rows=3
                                                    placeholder="What showed on screen, when it happens, and whether retrying helped."
                                                    maxlength=MAX_ISSUE_DESCRIPTION_CHARS as i64
                                                    required=description_required
                                                    aria-invalid=move || err_desc.get().is_some().then_some("true")
                                                    aria-describedby=move || err_desc.get().map(|_| "issue-step3-error")
                                                    prop:value=move || form_description.get()
                                                    on:input=move |ev| {
                                                        let val = event_target_value(&ev);
                                                        form_description.set(val.clone());
                                                        if !val.trim().is_empty() {
                                                            err_desc.set(None);
                                                            if form_error.with_untracked(Option::is_some) {
                                                                form_error.set(None);
                                                            }
                                                        }
                                                        schedule_wizard_draft_push();
                                                    }
                                                />
                                                {move || err_desc.get().map(|msg| view! {
                                                    <p id="issue-step3-error" class="af-v2-hint mh-field-error" role="alert">{msg}</p>
                                                })}
                                            </div>

                                            {move || {
                                                player_diagnostics.get().filter(|d| !d.trim().is_empty()).map(|diag| {
                                                    view! {
                                                        <div class="mh-player-diag-card" role="region" aria-label="Player diagnostics">
                                                            <span class="mh-player-diag-label">
                                                                "Playback diagnostics attached from player"
                                                            </span>
                                                            <pre class="mh-player-diag-pre">{diag}</pre>
                                                        </div>
                                                    }
                                                })
                                            }}

                                            <div class="mh-headline">
                                                <button
                                                    type="button"
                                                    class="af-v2-btn af-v2-btn--sm mh-disclosure"
                                                    data-variant="ghost"
                                                    aria-expanded=move || headline_open.get().to_string()
                                                    aria-controls="issue-summary-field"
                                                    on:click=move |_| headline_open.update(|v| *v = !*v)
                                                >
                                                    {move || {
                                                        let icon = if headline_open.get() {
                                                            IconName::ChevronDown
                                                        } else {
                                                            IconName::ChevronRight
                                                        };
                                                        view! { <Icon name=icon class="af-icon--sm" /> }
                                                    }}
                                                    <span>"Customize headline"</span>
                                                </button>
                                                <Show when=move || headline_open.get()>
                                                    <div id="issue-summary-field" class="af-v2-field">
                                                        <label class="af-v2-label" for="issue-summary">
                                                            "Short headline"
                                                        </label>
                                                        <input
                                                            id="issue-summary"
                                                            type="text"
                                                            class="af-v2-input"
                                                            placeholder=placeholder_summary
                                                            maxlength=MAX_ISSUE_SUMMARY_CHARS as i64
                                                            prop:value=move || form_summary.get()
                                                            on:input=move |ev| {
                                                                form_summary.set(event_target_value(&ev));
                                                                schedule_wizard_draft_push();
                                                            }
                                                        />
                                                        <span class="af-v2-hint">"Leave blank to use the suggestion shown."</span>
                                                    </div>
                                                </Show>
                                            </div>

                                            <div class="af-v2-field">
                                                <span id="issue-screenshot-label" class="af-v2-label">
                                                    "Photo (optional)"
                                                </span>
                                                <div class="mh-screenshot-picker">
                                                    <input
                                                        id="issue-screenshot-input"
                                                        type="file"
                                                        accept="image/png,image/jpeg,image/webp"
                                                        class="mh-file-input"
                                                        aria-labelledby="issue-screenshot-label"
                                                        on:change=move |ev| {
                                                            let Some(input) = ev
                                                                .target()
                                                                .and_then(|t| t.dyn_into::<web_sys::HtmlInputElement>().ok())
                                                            else {
                                                                return;
                                                            };
                                                            let Some(files) = input.files() else {
                                                                return;
                                                            };
                                                            let Some(file) = files.get(0) else {
                                                                return;
                                                            };
                                                            let size = file.size() as usize;
                                                            if size > MAX_SCREENSHOT_BYTES {
                                                                form_error.set(Some(
                                                                    "Photo is too large (up to 4 MB).".to_string(),
                                                                ));
                                                                input.set_value("");
                                                                return;
                                                            }
                                                            let name = file.name();
                                                            form_screenshot_file.set_value(Some(file));
                                                            form_screenshot_meta.set(Some((name, size)));
                                                        }
                                                    />
                                                    {move || match form_screenshot_meta.get() {
                                                        None => view! {
                                                            <label for="issue-screenshot-input" class="af-v2-btn mh-file-trigger">
                                                                <Icon name=IconName::ImagePlus class="af-icon--sm" />
                                                                <span>"Add a photo"</span>
                                                            </label>
                                                        }
                                                        .into_any(),
                                                        Some((name, size)) => {
                                                            let size_label = format_file_size(size);
                                                            view! {
                                                                <div class="mh-screenshot-selected">
                                                                    <Icon name=IconName::Image class="af-icon--sm" />
                                                                    <span class="mh-screenshot-name">{format!("{name} ({size_label})")}</span>
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn af-v2-btn--xs"
                                                                        data-variant="ghost"
                                                                        on:click=move |_| {
                                                                            form_screenshot_file.set_value(None);
                                                                            form_screenshot_meta.set(None);
                                                                            if let Some(el) = web_sys::window()
                                                                                .and_then(|w| w.document())
                                                                                .and_then(|d| d.get_element_by_id("issue-screenshot-input"))
                                                                                .and_then(|e| e.dyn_into::<web_sys::HtmlInputElement>().ok())
                                                                            {
                                                                                el.set_value("");
                                                                            }
                                                                            focus_later("issue-screenshot-input");
                                                                        }
                                                                    >
                                                                        "Remove"
                                                                    </button>
                                                                </div>
                                                            }
                                                            .into_any()
                                                        }
                                                    }}
                                                </div>
                                                <span class="af-v2-hint">"Optional photo of your TV or error screen (up to 4 MB — location info removed automatically)"</span>
                                            </div>
                                        </section>
                                    </div>

                                    <div class="mh-dialog-foot">
                                        {move || {
                                            if confirm_discard_report.get() {
                                                view! {
                                                    <div class="mh-discard-confirm" role="alert">
                                                        <span class="mh-discard-label">"Discard this report?"</span>
                                                        <div class="af-v2-toolbar-group">
                                                            <button
                                                                id=REPORT_DISCARD_KEEP_ID
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                on:click=move |_| {
                                                                    confirm_discard_report.set(false);
                                                                    focus_later(REPORT_CANCEL_ID);
                                                                }
                                                            >
                                                                "Keep editing"
                                                            </button>
                                                            <button
                                                                id=REPORT_DISCARD_CONFIRM_ID
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                data-tone="bad"
                                                                on:click=move |_| discard_report_now()
                                                            >
                                                                "Discard"
                                                            </button>
                                                        </div>
                                                    </div>
                                                }
                                                .into_any()
                                            } else {
                                                view! {
                                                    <>
                                                        <button
                                                            id=REPORT_CANCEL_ID
                                                            type="button"
                                                            class="af-v2-btn"
                                                            data-variant="ghost"
                                                            aria-disabled=move || form_submitting.get().then_some("true")
                                                            on:click=move |_| cancel_report()
                                                        >
                                                            "Cancel"
                                                        </button>
                                                        <button
                                                            id=REPORT_SUBMIT_ID
                                                            type="submit"
                                                            class="af-v2-btn-primary"
                                                            disabled=move || form_submitting.get()
                                                        >
                                                            <Icon name=IconName::Send class="af-icon--sm" />
                                                            <span>
                                                                {move || if form_submitting.get() { "Sending..." } else { "Send report" }}
                                                            </span>
                                                        </button>
                                                    </>
                                                }
                                                .into_any()
                                            }
                                        }}
                                    </div>
                                </form>
                            </div>
                        </div>
                    }
                }}
            </Show>

            <Show when=move || detail_id.with(Option::is_some)>
                {move || {
                    let is_admin = ctx.session.get().map(|s| s.user.is_admin).unwrap_or(false);
                    let viewer_uid = ctx.session.get().map(|s| s.user.id).unwrap_or_default();

                    view! {
                        <>
                        <div
                            class="mh-backdrop mh-issues-detail-scrim"
                            on:pointerdown=backdrop_pointerdown
                            on:click=move |ev| {
                                if backdrop_released(&ev) {
                                    close_detail();
                                }
                            }
                        />
                        <aside
                            id=DETAIL_DRAWER_ID
                            class="mh-drawer mh-drawer--detail"
                            role="dialog"
                            aria-modal=move || (!docked_two_pane.get()).to_string()
                            aria-labelledby="issue-detail-title"
                            aria-describedby="issue-detail-sub"
                            tabindex="-1"
                            on:keydown=trap_detail
                        >
                            <div class="mh-dialog-head">
                                <div class="mh-dialog-head-copy">
                                    <span class="mh-dialog-eyebrow">"Problem details"</span>
                                    <div class="mh-detail-header-row">
                                        <h2 id="issue-detail-title" class="mh-dialog-title mh-detail-header-title">
                                            {move || {
                                                detail_data.with(|d| match d {
                                                    Some(d) => d.issue.summary.clone(),
                                                    None => "Problem details".to_string(),
                                                })
                                            }}
                                        </h2>
                                        {move || {
                                            let st = detail_data.with(|d| d.as_ref().map(|d| d.issue.status));
                                            st.map(|status| {
                                                view! {
                                                    <Chip tone=status_tone(status) xs=true>
                                                        {status.label()}
                                                    </Chip>
                                                }
                                            })
                                        }}
                                    </div>
                                    <p id="issue-detail-sub" class="mh-dialog-sub">
                                        {move || {
                                            detail_data.with(|d| match d {
                                                Some(d) => format!(
                                                    "{} · {} · Reported {}",
                                                    d.issue.media_kind.label(),
                                                    d.issue.platform.label(),
                                                    fmt_relative_time(&d.issue.created_at)
                                                ),
                                                None if detail_error.get().is_some() => {
                                                    "Could not load this report".to_string()
                                                }
                                                None => String::new(),
                                            })
                                        }}
                                    </p>
                                </div>
                                <button
                                    id=DETAIL_CLOSE_ID
                                    type="button"
                                    class="af-v2-icon-btn"
                                    data-variant="ghost"
                                    aria-label="Close"
                                    on:click=move |_| close_detail()
                                >
                                    <Icon name=IconName::X class="af-icon" />
                                </button>
                            </div>

                                <div class="mh-dialog-body">
                                    {move || {
                                        if detail_loading.get() && detail_data.with(Option::is_none) {
                                            return view! {
                                                <div class="af-v2-rows mh-detail-skeleton" aria-busy="true" aria-label="Loading report details">
                                                    <div class="af-v2-skeleton mh-skeleton--title" />
                                                    <div class="af-v2-skeleton mh-skeleton--chips" />
                                                    <div class="af-v2-skeleton mh-skeleton--body" />
                                                </div>
                                            }
                                            .into_any();
                                        }
                                        if let Some(err) = detail_error.get() {
                                            return view! {
                                                <Callout tone="bad" title="Could not load issue" body=err />
                                            }
                                            .into_any();
                                        }
                                        let Some(detail) = detail_data.get() else {
                                            return ().into_any();
                                        };
                                        let issue = detail.issue;
                                        let comments = detail.comments;
                                        let is_reporter = issue.reporter.id == viewer_uid;
                                        let vote_issue_id = issue.id.clone();
                                        let triage_issue_id = issue.id.clone();
                                        let resolve_issue_id = issue.id.clone();
                                        let del_issue_id = issue.id.clone();
                                        let del_screenshot_id = issue.id.clone();
                                        let refresh_issue_id = issue.id.clone();
                                        let merge_source_id = issue.id.clone();
                                        let merge_filter_id = issue.id.clone();
                                        let unmerge_source_id = issue.id.clone();
                                        let playback_snapshot = detail.playback_snapshot;
                                        let jellyfin_admin_url = detail.jellyfin_admin_url;
                                        let can_refresh_metadata = detail.can_refresh_metadata;
                                        let merged_into_id = issue.merged_into_id.clone();
                                        let is_merged = merged_into_id.is_some();
                                        let merged_into_summary = detail.merged_into_summary.clone();
                                        let has_screenshot = issue.has_screenshot;
                                        let screenshot_url = format!(
                                            "/api/hub/issues/{}/screenshot?v={}",
                                            issue.id,
                                            encode_uri_component(&issue.updated_at)
                                        );
                                        let platform_text = match issue.platform_details.as_deref().map(str::trim) {
                                            Some(d) if !d.is_empty() => format!("{} ({d})", issue.platform.label()),
                                            _ => issue.platform.label().to_string(),
                                        };
                                        let detail_label = match issue.media_kind {
                                            MediaKind::Series | MediaKind::Episode => "Season / episode",
                                            MediaKind::LiveTv => "Channel / time",
                                            MediaKind::Movie => "Where in the movie",
                                            MediaKind::YouTube => "Video detail",
                                            MediaKind::Music => "Music detail",
                                            MediaKind::General | MediaKind::Unknown => "Area",
                                        };
                                        let description = issue.description.trim().to_string();
                                        let comment_count = comments.len();

                                        let quick_triage_issue_id = issue.id.clone();
                                        let detail_watch_media_id = issue.media_item_id.clone();
                                        let detail_watch_media_kind = issue.media_kind;
                                        let detail_watch_media_title = issue.media_title.clone();
                                        let detail_vote_aria = if issue.viewer_voted {
                                            format!(
                                                "Remove your vote, {}",
                                                plural(issue.vote_count, "vote", "votes")
                                            )
                                        } else {
                                            format!(
                                                "Me too, I have this problem, {}",
                                                plural(issue.vote_count, "vote", "votes")
                                            )
                                        };
                                        let detail_vote_text = if issue.viewer_voted {
                                            format!("You voted · {}", issue.vote_count)
                                        } else {
                                            format!("Me too · {}", issue.vote_count)
                                        };

                                        view! {
                                            <>
                                                <div class="mh-detail-head">
                                                    <div class="mh-detail-byline">
                                                        <Avatar user=issue.reporter.clone() size="sm" />
                                                        <span>{issue.reporter.display_name.clone()}</span>
                                                        <span aria-hidden="true">"·"</span>
                                                        <span>{fmt_date_time(&issue.created_at)}</span>
                                                        <Chip tone=severity_tone(issue.severity) xs=true>
                                                            {severity_label(issue.severity)}
                                                        </Chip>
                                                    </div>
                                                </div>

                                                {merged_into_id.clone().map(|target_id| {
                                                    let short_id: String = if target_id.len() <= 14 {
                                                        target_id.clone()
                                                    } else {
                                                        target_id.chars().take(8).collect()
                                                    };
                                                    let target_title = merged_into_summary
                                                        .clone()
                                                        .or_else(|| {
                                                            issues.with_untracked(|list| {
                                                                list.iter()
                                                                    .find(|i| i.id == target_id)
                                                                    .map(|i| i.summary.clone())
                                                            })
                                                        })
                                                        .unwrap_or_else(|| "Main report".to_string());
                                                    let banner_title = format!("Merged into #{short_id} — {target_title}");
                                                    let target_href = format!("/issues?id={}", encode_uri_component(&target_id));
                                                    let target_click_id = target_id.clone();
                                                    let unmerge_id = unmerge_source_id.clone();
                                                    view! {
                                                        <div class="mh-merge-callout">
                                                            <Callout
                                                                tone="info"
                                                                title=banner_title
                                                                body="This duplicate report is closed. Votes redirect to the main report, and status, comments, and screenshots are locked."
                                                            />
                                                            <div class="mh-merge-actions">
                                                                <a
                                                                    href=target_href
                                                                    class="af-v2-btn af-v2-btn--sm"
                                                                    on:click=move |ev| {
                                                                        ev.prevent_default();
                                                                        open_detail(target_click_id.clone());
                                                                    }
                                                                >
                                                                    <Icon name=IconName::GitMerge class="af-icon--sm" />
                                                                    <span>"Open main report"</span>
                                                                </a>
                                                                {is_admin.then(|| {
                                                                    let uid = unmerge_id.clone();
                                                                    view! {
                                                                        <button
                                                                            id="issue-unmerge-btn"
                                                                            type="button"
                                                                            class="af-v2-btn af-v2-btn--sm"
                                                                            disabled=move || unmerge_busy.get()
                                                                            on:click=move |_| submit_unmerge(uid.clone())
                                                                        >
                                                                            <Icon name=IconName::Unlink class="af-icon--sm" />
                                                                            <span>{move || if unmerge_busy.get() { "Unmerging..." } else { "Unmerge" }}</span>
                                                                        </button>
                                                                    }
                                                                })}
                                                            </div>
                                                        </div>
                                                    }
                                                })}

                                                <div class="mh-detail-actions-row">
                                                    <button
                                                        id="issue-detail-vote"
                                                        type="button"
                                                        class=if issue.viewer_voted {
                                                            "af-v2-btn af-v2-btn--sm af-v2-btn--active mh-detail-vote--active"
                                                        } else {
                                                            "af-v2-btn af-v2-btn--sm"
                                                        }
                                                        aria-pressed=issue.viewer_voted.to_string()
                                                        aria-label=detail_vote_aria
                                                        on:click=move |_| toggle_vote(vote_issue_id.clone())
                                                    >
                                                        <Icon name=IconName::ThumbsUp class="af-icon--sm" />
                                                        <span>{detail_vote_text}</span>
                                                    </button>
                                                    {move || {
                                                        let ret_id = return_watch_item_id.get();
                                                        let ret_pos = return_watch_pos.get();
                                                        let action = resolve_issue_detail_watch_action(
                                                            detail_watch_media_id.as_deref(),
                                                            detail_watch_media_kind,
                                                            ret_id.as_deref(),
                                                            ret_pos,
                                                        );
                                                        let aria = issue_detail_watch_aria_label(
                                                            &action,
                                                            &detail_watch_media_title,
                                                        );
                                                        match action {
                                                            IssueDetailWatchAction::None => ().into_any(),
                                                            IssueDetailWatchAction::WatchInMcHub { item_id, href } => {
                                                                let aria = aria.unwrap_or_else(|| "Watch in McHub".to_string());
                                                                view! {
                                                                    <a
                                                                        id="issue-detail-watch"
                                                                        href=href
                                                                        class="af-v2-btn af-v2-btn--sm"
                                                                        data-tone="accent"
                                                                        aria-label=aria
                                                                        title="Watch in McHub"
                                                                        on:click=move |ev: web_sys::MouseEvent| {
                                                                            if crate::components::is_plain_primary_click(&ev) {
                                                                                ev.prevent_default();
                                                                                ctx.open_watch(&item_id);
                                                                            }
                                                                        }
                                                                    >
                                                                        <Icon name=IconName::Play class="af-icon--sm" />
                                                                        <span>"Watch in McHub"</span>
                                                                    </a>
                                                                }
                                                                .into_any()
                                                            }
                                                            IssueDetailWatchAction::BackToWatching {
                                                                item_id,
                                                                position_secs,
                                                                href,
                                                            } => {
                                                                let aria = aria.unwrap_or_else(|| "Back to watching".to_string());
                                                                view! {
                                                                    <a
                                                                        id="issue-detail-watch"
                                                                        href=href
                                                                        class="af-v2-btn af-v2-btn--sm"
                                                                        data-tone="accent"
                                                                        aria-label=aria
                                                                        title="Return to the player"
                                                                        on:click=move |ev: web_sys::MouseEvent| {
                                                                            if crate::components::is_plain_primary_click(&ev) {
                                                                                ev.prevent_default();
                                                                                if mchub_models::is_safe_media_id(&item_id) {
                                                                                    ctx.toast.set(None);
                                                                                    ctx.return_to_watch(&item_id, position_secs);
                                                                                }
                                                                            }
                                                                        }
                                                                    >
                                                                        <Icon name=IconName::ArrowLeft class="af-icon--sm" />
                                                                        <span>"Back to watching"</span>
                                                                    </a>
                                                                }
                                                                .into_any()
                                                            }
                                                        }
                                                    }}
                                                </div>

                                                {(is_admin && !is_merged).then(|| {
                                                    let qid = quick_triage_issue_id.clone();
                                                    view! {
                                                        <div class="mh-quick-triage" aria-label="Quick status update">
                                                            <select
                                                                id="triage-quick-status"
                                                                class="af-v2-select"
                                                                aria-label="Status"
                                                                prop:value=move || triage_status.get().as_str()
                                                                on:change=move |ev| {
                                                                    if let Some(st) = IssueStatus::parse(&event_target_value(&ev)) {
                                                                        triage_status.set(st);
                                                                    }
                                                                }
                                                            >
                                                                {IssueStatus::ALL
                                                                    .into_iter()
                                                                    .map(|st| view! { <option value=st.as_str()>{st.label()}</option> })
                                                                    .collect_view()}
                                                            </select>
                                                            <select
                                                                id="triage-quick-severity"
                                                                class="af-v2-select"
                                                                aria-label="Severity"
                                                                prop:value=move || triage_severity.get().as_str()
                                                                on:change=move |ev| {
                                                                    if let Some(sv) = IssueSeverity::parse(&event_target_value(&ev)) {
                                                                        triage_severity.set(sv);
                                                                    }
                                                                }
                                                            >
                                                                {IssueSeverity::ALL
                                                                    .into_iter()
                                                                    .map(|sv| view! { <option value=sv.as_str()>{severity_label(sv)}</option> })
                                                                    .collect_view()}
                                                            </select>
                                                            <button
                                                                id=QUICK_TRIAGE_SAVE_ID
                                                                type="button"
                                                                class="af-v2-btn-primary af-v2-btn-primary--sm"
                                                                disabled=move || triage_saving.get()
                                                                on:click=move |_| save_triage(qid.clone(), QUICK_TRIAGE_SAVE_ID)
                                                            >
                                                                {move || if triage_saving.get() { "Saving..." } else { "Save update" }}
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                data-variant="ghost"
                                                                on:click=move |_| {
                                                                    scroll_by_id_nearest(TRIAGE_BOX_ID);
                                                                    focus_later("triage-note");
                                                                }
                                                            >
                                                                "Add a note"
                                                            </button>
                                                        </div>
                                                    }
                                                })}

                                                <dl class="af-v2-facts">
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Device"</dt>
                                                        <dd class="af-v2-fact-value">{platform_text}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Media type"</dt>
                                                        <dd class="af-v2-fact-value">{issue.media_kind.label()}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Title"</dt>
                                                        <dd class="af-v2-fact-value">{issue.media_title.clone()}</dd>
                                                    </div>
                                                    {issue.media_detail.clone().filter(|d| !d.trim().is_empty()).map(|d| {
                                                        view! {
                                                            <div class="af-v2-fact">
                                                                <dt class="af-v2-fact-label">{detail_label}</dt>
                                                                <dd class="af-v2-fact-value">{d}</dd>
                                                            </div>
                                                        }
                                                    })}
                                                    {issue.symptom.clone().filter(|s| !s.trim().is_empty()).map(|s| {
                                                        view! {
                                                            <div class="af-v2-fact">
                                                                <dt class="af-v2-fact-label">"Problem"</dt>
                                                                <dd class="af-v2-fact-value">{s}</dd>
                                                            </div>
                                                        }
                                                    })}
                                                    {issue.resolved_by.clone().map(|rb| {
                                                        view! {
                                                            <div class="af-v2-fact">
                                                                <dt class="af-v2-fact-label">"Resolved by"</dt>
                                                                <dd class="af-v2-fact-value">{rb}</dd>
                                                            </div>
                                                        }
                                                    })}
                                                </dl>

                                                {if description.is_empty() {
                                                    view! {
                                                        <p class="mh-detail-desc mh-detail-desc--empty">"No extra details added."</p>
                                                    }
                                                    .into_any()
                                                } else {
                                                    view! { <p class="mh-detail-desc">{description}</p> }.into_any()
                                                }}

                                                {issue.admin_note.clone().filter(|n| !n.trim().is_empty()).map(|note| {
                                                    let tone = if issue.status == IssueStatus::Resolved { "ok" } else { "info" };
                                                    view! { <Callout tone=tone title="Note from the admin" body=note /> }
                                                })}

                                                {has_screenshot.then(|| {
                                                    let can_remove_shot = !is_merged && (is_admin || is_reporter);
                                                    let full_url = screenshot_url.clone();
                                                    let img_url = screenshot_url.clone();
                                                    let rm_id = del_screenshot_id.clone();
                                                    view! {
                                                        <section class="mh-issue-screenshot">
                                                            <div class="mh-issue-screenshot-head">
                                                                <span class="af-v2-label">"Attached screenshot"</span>
                                                                <div class="mh-issue-screenshot-actions">
                                                                    <a
                                                                        class="af-v2-btn af-v2-btn--xs"
                                                                        data-variant="ghost"
                                                                        href=full_url
                                                                        target="_blank"
                                                                        rel="noopener noreferrer"
                                                                    >
                                                                        <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                                                        <span>"Open full size"</span>
                                                                    </a>
                                                                    {can_remove_shot.then(|| {
                                                                        view! {
                                                                            {move || {
                                                                                if confirm_remove_screenshot.get() {
                                                                                    let rm_confirm = rm_id.clone();
                                                                                    view! {
                                                                                        <>
                                                                                            <button
                                                                                                type="button"
                                                                                                class="af-v2-btn af-v2-btn--xs"
                                                                                                data-tone="bad"
                                                                                                disabled=move || screenshot_busy.get()
                                                                                                on:click=move |_| delete_issue_screenshot(rm_confirm.clone())
                                                                                            >
                                                                                                {move || if screenshot_busy.get() { "Removing..." } else { "Confirm" }}
                                                                                            </button>
                                                                                            <button
                                                                                                type="button"
                                                                                                class="af-v2-btn af-v2-btn--xs"
                                                                                                data-variant="ghost"
                                                                                                disabled=move || screenshot_busy.get()
                                                                                                on:click=move |_| confirm_remove_screenshot.set(false)
                                                                                            >
                                                                                                "Cancel"
                                                                                            </button>
                                                                                        </>
                                                                                    }
                                                                                    .into_any()
                                                                                } else {
                                                                                    view! {
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-btn af-v2-btn--xs"
                                                                                            data-variant="ghost"
                                                                                            data-tone="bad"
                                                                                            disabled=move || screenshot_busy.get()
                                                                                            on:click=move |_| confirm_remove_screenshot.set(true)
                                                                                        >
                                                                                            <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                                                            <span>"Remove"</span>
                                                                                        </button>
                                                                                    }
                                                                                    .into_any()
                                                                                }
                                                                            }}
                                                                        }
                                                                    })}
                                                                </div>
                                                            </div>
                                                            <img
                                                                class="mh-issue-screenshot-img"
                                                                src=img_url
                                                                alt="Attached error screenshot"
                                                                loading="lazy"
                                                                decoding="async"
                                                            />
                                                        </section>
                                                    }
                                                })}

                                                {if is_admin {
                                                    let diag_card = playback_snapshot.map(|snap| {
                                                        let method_tone = match snap.play_method {
                                                            PlayMethodKind::DirectPlay => "ok",
                                                            PlayMethodKind::DirectStream => "accent",
                                                            PlayMethodKind::Transcode => "warn",
                                                            PlayMethodKind::Unknown => "neutral",
                                                        };
                                                        let client_summary = [
                                                            snap.client_name.as_deref(),
                                                            snap.device_name.as_deref(),
                                                            snap.app_version.as_deref(),
                                                        ]
                                                        .into_iter()
                                                        .flatten()
                                                        .filter(|s| !s.is_empty())
                                                        .collect::<Vec<_>>()
                                                        .join(" · ");
                                                        let codecs = match (snap.video_codec.as_deref(), snap.audio_codec.as_deref()) {
                                                            (Some(v), Some(a)) => format!("{v} / {a}"),
                                                            (Some(v), None) => v.to_string(),
                                                            (None, Some(a)) => a.to_string(),
                                                            _ => "—".to_string(),
                                                        };
                                                        let bitrate = snap
                                                            .bitrate_kbps
                                                            .map(|b| format!("{:.1} Mbps", b as f64 / 1000.0))
                                                            .unwrap_or_else(|| "—".to_string());
                                                        let sub_info = match snap.subtitle_codec.as_deref() {
                                                            Some(sc) if snap.subtitle_burn_in => format!("{sc} (burn-in)"),
                                                            Some(sc) => sc.to_string(),
                                                            None if snap.subtitle_burn_in => "Burn-in active".to_string(),
                                                            None => "None".to_string(),
                                                        };
                                                        view! {
                                                            <details class="mh-diag-card">
                                                                <summary class="mh-diag-summary">
                                                                    <span>"Admin diagnostic snapshot"</span>
                                                                    <Chip tone=method_tone xs=true>{snap.play_method.label()}</Chip>
                                                                    {snap.subtitle_burn_in.then(|| view! { <Chip tone="bad" xs=true>"Burn-in"</Chip> })}
                                                                </summary>
                                                                <dl class="af-v2-facts mh-diag-facts">
                                                                    <div class="af-v2-fact">
                                                                        <dt class="af-v2-fact-label">"Client / app"</dt>
                                                                        <dd class="af-v2-fact-value">
                                                                            {if client_summary.is_empty() { snap.suggested_platform.label().to_string() } else { client_summary }}
                                                                        </dd>
                                                                    </div>
                                                                    <div class="af-v2-fact">
                                                                        <dt class="af-v2-fact-label">"Codecs / container"</dt>
                                                                        <dd class="af-v2-fact-value">
                                                                            {match snap.container.as_deref() {
                                                                                Some(c) => format!("{codecs} · {c}"),
                                                                                None => codecs,
                                                                            }}
                                                                        </dd>
                                                                    </div>
                                                                    <div class="af-v2-fact">
                                                                        <dt class="af-v2-fact-label">"Bitrate & position"</dt>
                                                                        <dd class="af-v2-fact-value">
                                                                            {if snap.is_live {
                                                                                format!("{bitrate} · Live")
                                                                            } else {
                                                                                format!("{bitrate} · {}", snap.position_label.unwrap_or_else(|| "0:00".to_string()))
                                                                            }}
                                                                        </dd>
                                                                    </div>
                                                                    <div class="af-v2-fact">
                                                                        <dt class="af-v2-fact-label">"Subtitles"</dt>
                                                                        <dd class="af-v2-fact-value">{sub_info}</dd>
                                                                    </div>
                                                                    {(!snap.transcode_reasons.is_empty()).then(|| {
                                                                        let reasons = snap
                                                                            .transcode_reasons
                                                                            .iter()
                                                                            .map(|r| humanize_transcode_reason(r))
                                                                            .collect::<Vec<_>>()
                                                                            .join(", ");
                                                                        view! {
                                                                            <div class="af-v2-fact">
                                                                                <dt class="af-v2-fact-label">"Why it converted"</dt>
                                                                                <dd class="af-v2-fact-value">{reasons}</dd>
                                                                            </div>
                                                                        }
                                                                    })}
                                                                </dl>
                                                            </details>
                                                        }
                                                    });

                                                    view! {
                                                        <>
                                                            {diag_card}
                                                            {if is_merged {
                                                                view! {
                                                                    <div id=TRIAGE_BOX_ID class="mh-triage-box">
                                                                        <div class="mh-triage-head">
                                                                            <h3 class="mh-form-step-title">"Duplicate locked"</h3>
                                                                            {delete_controls(del_issue_id.clone())}
                                                                        </div>
                                                                        <p class="af-v2-hint">
                                                                            "Unmerge this report above if you need to reopen it or edit its status."
                                                                        </p>
                                                                    </div>
                                                                }
                                                                .into_any()
                                                            } else {
                                                                view! {
                                                                    <div id=TRIAGE_BOX_ID class="mh-triage-box">
                                                                        <div class="mh-triage-head">
                                                                            <h3 class="mh-form-step-title">"Update status & note"</h3>
                                                                            <div class="af-v2-toolbar-group">
                                                                                {jellyfin_admin_url.clone().map(|url| {
                                                                                    view! {
                                                                                        <a
                                                                                            href=url
                                                                                            target="_blank"
                                                                                            rel="noopener noreferrer"
                                                                                            class="af-v2-btn af-v2-btn--xs"
                                                                                        >
                                                                                            <Icon name=IconName::ExternalLink class="af-icon--sm" />
                                                                                            <span>"Open in Jellyfin"</span>
                                                                                        </a>
                                                                                    }
                                                                                })}
                                                                                {can_refresh_metadata.then(|| {
                                                                                    let rid = refresh_issue_id.clone();
                                                                                    view! {
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-btn af-v2-btn--xs"
                                                                                            disabled=move || refresh_busy.get()
                                                                                            on:click=move |_| trigger_metadata_refresh(rid.clone())
                                                                                        >
                                                                                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                                                                            <span>{move || if refresh_busy.get() { "Refreshing..." } else { "Refresh metadata" }}</span>
                                                                                        </button>
                                                                                    }
                                                                                })}
                                                                            </div>
                                                                        </div>
                                                                        <div class="af-v2-field-row">
                                                                            <div class="af-v2-field">
                                                                                <label class="af-v2-label" for="triage-status">"Status"</label>
                                                                                <select
                                                                                    id="triage-status"
                                                                                    class="af-v2-select"
                                                                                    prop:value=move || triage_status.get().as_str()
                                                                                    on:change=move |ev| {
                                                                                        if let Some(st) = IssueStatus::parse(&event_target_value(&ev)) {
                                                                                            triage_status.set(st);
                                                                                        }
                                                                                    }
                                                                                >
                                                                                    {IssueStatus::ALL
                                                                                        .into_iter()
                                                                                        .map(|st| view! { <option value=st.as_str()>{st.label()}</option> })
                                                                                        .collect_view()}
                                                                                </select>
                                                                            </div>
                                                                            <div class="af-v2-field">
                                                                                <label class="af-v2-label" for="triage-severity">"Severity"</label>
                                                                                <select
                                                                                    id="triage-severity"
                                                                                    class="af-v2-select"
                                                                                    prop:value=move || triage_severity.get().as_str()
                                                                                    on:change=move |ev| {
                                                                                        if let Some(sv) = IssueSeverity::parse(&event_target_value(&ev)) {
                                                                                            triage_severity.set(sv);
                                                                                        }
                                                                                    }
                                                                                >
                                                                                    {IssueSeverity::ALL
                                                                                        .into_iter()
                                                                                        .map(|sv| view! { <option value=sv.as_str()>{severity_label(sv)}</option> })
                                                                                        .collect_view()}
                                                                                </select>
                                                                            </div>
                                                                        </div>
                                                                        <div class="af-v2-field">
                                                                            <span class="af-v2-label">"Quick replies"</span>
                                                                            <div class="mh-canned-bar">
                                                                                {ADMIN_CANNED_REPLIES.iter().map(|preset| {
                                                                                    view! {
                                                                                        <button
                                                                                            type="button"
                                                                                            class="mh-canned-chip"
                                                                                            on:click=move |_| {
                                                                                                triage_admin_note.set(preset.note.to_string());
                                                                                                if let Some(st) = preset.suggested_status {
                                                                                                    triage_status.set(st);
                                                                                                }
                                                                                            }
                                                                                        >
                                                                                            {preset.label}
                                                                                        </button>
                                                                                    }
                                                                                }).collect_view()}
                                                                            </div>
                                                                        </div>
                                                                        <div class="af-v2-field">
                                                                            <label class="af-v2-label" for="triage-note">"Admin note"</label>
                                                                            <textarea
                                                                                id="triage-note"
                                                                                class="af-v2-textarea"
                                                                                rows=2
                                                                                maxlength=MAX_ADMIN_NOTE_CHARS as i64
                                                                                placeholder="Share status or fix details with the reporter..."
                                                                                prop:value=move || triage_admin_note.get()
                                                                                on:input=move |ev| triage_admin_note.set(event_target_value(&ev))
                                                                            />
                                                                        </div>
                                                                        <div class="af-v2-toolbar-group">
                                                                            <button
                                                                                id=TRIAGE_SAVE_ID
                                                                                type="button"
                                                                                class="af-v2-btn af-v2-btn--sm"
                                                                                data-tone="accent"
                                                                                disabled=move || triage_saving.get()
                                                                                on:click=move |_| save_triage(triage_issue_id.clone(), TRIAGE_SAVE_ID)
                                                                            >
                                                                                {move || if triage_saving.get() { "Saving..." } else { "Save update" }}
                                                                            </button>
                                                                            <span class="af-v2-toolbar-spacer" />
                                                                            {delete_controls(del_issue_id.clone())}
                                                                        </div>
                                                                        <details class="mh-merge-box">
                                                                            <summary class="mh-merge-summary">
                                                                                <Icon name=IconName::GitMerge class="af-icon--sm" />
                                                                                <span>"This is a duplicate"</span>
                                                                            </summary>
                                                                            <div class="mh-merge-body">
                                                                                <div class="af-v2-field">
                                                                                    <label class="af-v2-label" for="issue-merge-target">"Keep this report instead:"</label>
                                                                                    <select
                                                                                        id="issue-merge-target"
                                                                                        class="af-v2-select"
                                                                                        prop:value=move || merge_target_id.get()
                                                                                        on:change=move |ev| merge_target_id.set(event_target_value(&ev))
                                                                                    >
                                                                                        <option value="">"Choose the report to keep..."</option>
                                                                                        {move || {
                                                                                            let filt_id = merge_filter_id.clone();
                                                                                            issues.get().into_iter()
                                                                                                .filter(|cand| {
                                                                                                    cand.id != filt_id
                                                                                                        && cand.merged_into_id.is_none()
                                                                                                        && matches!(cand.status, IssueStatus::Open | IssueStatus::Investigating)
                                                                                                })
                                                                                                .map(|cand| {
                                                                                                    view! {
                                                                                                        <option value=cand.id>{format!("{} ({} votes)", cand.summary, cand.vote_count)}</option>
                                                                                                    }
                                                                                                })
                                                                                                .collect_view()
                                                                                        }}
                                                                                    </select>
                                                                                </div>
                                                                                <div class="af-v2-field">
                                                                                    <label class="af-v2-label" for="issue-merge-note">"Optional note"</label>
                                                                                    <input
                                                                                        id="issue-merge-note"
                                                                                        type="text"
                                                                                        class="af-v2-input"
                                                                                        maxlength=240
                                                                                        placeholder="e.g. Same root cause as main Severance thread"
                                                                                        prop:value=move || merge_note.get()
                                                                                        on:input=move |ev| merge_note.set(event_target_value(&ev))
                                                                                    />
                                                                                </div>
                                                                                <button
                                                                                    id="issue-merge-submit"
                                                                                    type="button"
                                                                                    class="af-v2-btn af-v2-btn--sm"
                                                                                    disabled=move || merge_busy.get() || merge_target_id.get().is_empty()
                                                                                    on:click=move |_| submit_merge(merge_source_id.clone())
                                                                                >
                                                                                    {move || if merge_busy.get() { "Merging..." } else { "Merge and move votes" }}
                                                                                </button>
                                                                            </div>
                                                                        </details>
                                                                    </div>
                                                                }
                                                                .into_any()
                                                            }}
                                                        </>
                                                    }
                                                    .into_any()
                                                } else if is_reporter {
                                                    let can_resolve = matches!(
                                                        issue.status,
                                                        IssueStatus::Open | IssueStatus::Investigating
                                                    );
                                                    let can_del = issue.status == IssueStatus::Open;
                                                    (can_resolve || can_del)
                                                        .then(|| {
                                                            view! {
                                                                <div class="af-v2-toolbar-group mh-reporter-actions">
                                                                    {can_resolve.then(|| {
                                                                        let rid = resolve_issue_id.clone();
                                                                        view! {
                                                                            <button
                                                                                type="button"
                                                                                class="af-v2-btn af-v2-btn--sm"
                                                                                data-tone="ok"
                                                                                disabled=move || triage_saving.get()
                                                                                on:click=move |_| mark_resolved_by_reporter(rid.clone())
                                                                            >
                                                                                <Icon name=IconName::Check class="af-icon--sm" />
                                                                                <span>"Mark resolved"</span>
                                                                            </button>
                                                                        }
                                                                    })}
                                                                    <span class="af-v2-toolbar-spacer" />
                                                                    {can_del.then(|| delete_controls(del_issue_id.clone()))}
                                                                </div>
                                                            }
                                                        })
                                                        .into_any()
                                                } else {
                                                    ().into_any()
                                                }}

                                                <section class="mh-form-section" aria-labelledby="issue-activity-title">
                                                    <h3 id="issue-activity-title" class="mh-form-step-title">
                                                        {format!("Activity ({comment_count})")}
                                                    </h3>
                                                    <div class="mh-comments-list">
                                                        {if comments.is_empty() {
                                                            view! {
                                                                <span class="af-v2-section-meta">"No comments yet."</span>
                                                            }
                                                            .into_any()
                                                        } else {
                                                            comments
                                                                .into_iter()
                                                                .map(|c| {
                                                                    if c.is_status_note {
                                                                        view! {
                                                                            <div class="mh-comment mh-comment--system">
                                                                                <span class="mh-comment-body">{c.body}</span>
                                                                                <span class="mh-comment-sys-meta">
                                                                                    {c.author.display_name}
                                                                                    " · "
                                                                                    <span class="mh-msg-time" title=fmt_date_time(&c.created_at)>
                                                                                        {fmt_relative_time(&c.created_at)}
                                                                                    </span>
                                                                                </span>
                                                                            </div>
                                                                        }
                                                                        .into_any()
                                                                    } else {
                                                                        view! {
                                                                            <div class="mh-comment">
                                                                                <div class="mh-comment-head">
                                                                                    <Avatar user=c.author.clone() size="sm" />
                                                                                    <span class="mh-msg-author">{c.author.display_name}</span>
                                                                                    {c.author.is_admin.then(|| view! { <Chip tone="accent" xs=true>"Admin"</Chip> })}
                                                                                    <span class="mh-msg-time" title=fmt_date_time(&c.created_at)>
                                                                                        {fmt_relative_time(&c.created_at)}
                                                                                    </span>
                                                                                </div>
                                                                                <div class="mh-comment-body">{c.body}</div>
                                                                            </div>
                                                                        }
                                                                        .into_any()
                                                                    }
                                                                })
                                                                .collect_view()
                                                                .into_any()
                                                        }}
                                                    </div>

                                                    {if is_merged {
                                                        view! {
                                                            <p class="af-v2-hint">
                                                                "Comments are locked on merged duplicates. Add follow-ups on the main report instead."
                                                            </p>
                                                        }
                                                        .into_any()
                                                    } else {
                                                        view! {
                                                            <form class="mh-comment-form" on:submit=submit_comment>
                                                                {move || {
                                                                    comment_draft_notice.get().map(|(dev_label, pending_body)| {
                                                                        view! {
                                                                            <div class="mh-draft-sync-bar" role="status">
                                                                                <span>
                                                                                    {if pending_body.is_some() {
                                                                                        format!("Draft updated on {dev_label}")
                                                                                    } else {
                                                                                        format!("Live draft from {dev_label}")
                                                                                    }}
                                                                                </span>
                                                                                {pending_body.map(|body| {
                                                                                    view! {
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-btn af-v2-btn--xs"
                                                                                            data-tone="accent"
                                                                                            on:click=move |_| {
                                                                                                comment_body.set(body.clone());
                                                                                                comment_draft_notice.set(Some((dev_label.clone(), None)));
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
                                                                <label class="af-v2-label" for=COMMENT_INPUT_ID>
                                                                    "Add a comment"
                                                                </label>
                                                                <textarea
                                                                    id=COMMENT_INPUT_ID
                                                                    class="af-v2-textarea"
                                                                    rows=2
                                                                    maxlength=MAX_COMMENT_BODY_CHARS as i64
                                                                    placeholder="Share extra details or ask a follow-up question..."
                                                                    prop:value=move || comment_body.get()
                                                                    on:input=move |ev| {
                                                                        comment_body.set(event_target_value(&ev));
                                                                        schedule_comment_draft_push();
                                                                    }
                                                                />
                                                                <div>
                                                                    <button
                                                                        id=COMMENT_SUBMIT_ID
                                                                        type="submit"
                                                                        class=if is_admin {
                                                                            "af-v2-btn af-v2-btn--sm"
                                                                        } else {
                                                                            "af-v2-btn-primary af-v2-btn-primary--sm"
                                                                        }
                                                                        disabled=move || {
                                                                            comment_submitting.get() || comment_body.with(|b| b.trim().is_empty())
                                                                        }
                                                                    >
                                                                        <Icon name=IconName::Send class="af-icon--sm" />
                                                                        <span>
                                                                            {move || if comment_submitting.get() { "Posting..." } else { "Post comment" }}
                                                                        </span>
                                                                    </button>
                                                                </div>
                                                            </form>
                                                        }
                                                        .into_any()
                                                    }}
                                                </section>
                                            </>
                                        }
                                        .into_any()
                                    }}
                                </div>
                            </aside>
                        </>
                    }
                }}
            </Show>
        </section>
    }
}

#[cfg(test)]
mod tests {
    use super::{
        issue_detail_watch_aria_label, keep_parentheticals_together, path_matches_issue_detail,
        resolve_issue_detail_watch_action, should_clear_stale_detail, strip_issue_detail_query,
        IssueDetailWatchAction,
    };
    use mchub_models::MediaKind;

    #[test]
    fn keep_parentheticals_together_only_glues_inside_brackets() {
        assert_eq!(
            keep_parentheticals_together("Apple TV 4K (Living Room)"),
            "Apple TV 4K (Living\u{a0}Room)"
        );
        assert_eq!(
            keep_parentheticals_together("Web (MacBook Pro (Safari)) x"),
            "Web (MacBook\u{a0}Pro\u{a0}(Safari)) x"
        );
        assert_eq!(keep_parentheticals_together("Roku Ultra"), "Roku Ultra");
        assert_eq!(keep_parentheticals_together("a) b ( c"), "a) b (\u{a0}c");
    }

    #[test]
    fn should_clear_stale_detail_only_on_404_when_open() {
        assert!(should_clear_stale_detail(404, true));
        assert!(!should_clear_stale_detail(404, false));

        for status in [0, 200, 400, 401, 403, 500, 502, 503] {
            assert!(
                !should_clear_stale_detail(status, true),
                "status {status} must not clear detail drawer"
            );
        }
    }

    #[test]
    fn path_matches_issue_detail_checks_issues_route_and_id_or_issue_param() {
        assert!(path_matches_issue_detail("/issues?id=abc", "abc"));
        assert!(path_matches_issue_detail("/issues/?issue=abc", "abc"));
        assert!(path_matches_issue_detail(
            "/issues?platform=apple_tv&id=abc#top",
            "abc"
        ));
        assert!(path_matches_issue_detail("/issues?id=a%2Fb", "a/b"));
        assert!(path_matches_issue_detail("/issues?id=a%2fb", "a/b"));
        assert!(path_matches_issue_detail("/issues?%69d=iss%2d1", "iss-1"));
        assert!(path_matches_issue_detail(
            "/issues?platform=roku&%69ssue=iss%2D1",
            "iss-1"
        ));
        assert!(!path_matches_issue_detail("/issues?id=other", "abc"));
        assert!(!path_matches_issue_detail("/issues?platform=web", "abc"));
        assert!(!path_matches_issue_detail("/discuss?id=abc", "abc"));
        assert!(!path_matches_issue_detail("/issues", "abc"));
    }

    #[test]
    fn strip_issue_detail_query_removes_id_and_issue_params_and_preserves_others() {
        assert_eq!(strip_issue_detail_query("/issues?id=abc"), "/issues");
        assert_eq!(strip_issue_detail_query("/issues?issue=abc"), "/issues");
        assert_eq!(
            strip_issue_detail_query("/issues?platform=apple_tv&id=abc"),
            "/issues?platform=apple_tv"
        );
        assert_eq!(
            strip_issue_detail_query("/issues?id=abc&platform=roku"),
            "/issues?platform=roku"
        );
        assert_eq!(
            strip_issue_detail_query("/issues?platform=web"),
            "/issues?platform=web"
        );
        assert_eq!(strip_issue_detail_query("/issues"), "/issues");
        assert_eq!(
            strip_issue_detail_query("/issues?id=abc&issue=def"),
            "/issues"
        );
        assert_eq!(
            strip_issue_detail_query("/issues?platform=apple_tv&id=abc&sort=votes"),
            "/issues?platform=apple_tv&sort=votes"
        );
        assert_eq!(
            strip_issue_detail_query("/issues?issue=abc&platform=ios&new=1"),
            "/issues?platform=ios&new=1"
        );
        assert_eq!(strip_issue_detail_query("/issues?"), "/issues");
        assert_eq!(strip_issue_detail_query("/issues?%69d=abc"), "/issues");
        assert_eq!(
            strip_issue_detail_query("/issues?platform=roku&%69ssue=abc"),
            "/issues?platform=roku"
        );
    }

    #[test]
    fn issue_detail_watch_action_opens_watch_for_safe_playable_media() {
        for (kind, id) in [
            (MediaKind::Movie, "b778646b861175bb94a71cdc9bb5561f"),
            (MediaKind::Series, "d30b49957ead3acd7aafb38c6764cec9"),
            (MediaKind::Episode, "e1faba91c481fd6a58784288432eaa34"),
            (MediaKind::LiveTv, "d0b7f598db35a8b3d3202e62d7367412"),
        ] {
            assert_eq!(
                resolve_issue_detail_watch_action(Some(id), kind, None, None),
                IssueDetailWatchAction::WatchInMcHub {
                    item_id: id.to_string(),
                    href: format!("/watch/{id}"),
                }
            );
        }
    }

    #[test]
    fn issue_detail_watch_action_rejects_general_missing_and_unsafe_media_ids() {
        // Non-playable General kind never renders Watch in McHub or Back to watching.
        assert_eq!(
            resolve_issue_detail_watch_action(Some("demo-movie-1"), MediaKind::General, None, None),
            IssueDetailWatchAction::None
        );
        assert_eq!(
            resolve_issue_detail_watch_action(
                Some("demo-movie-1"),
                MediaKind::General,
                Some("demo-movie-1"),
                Some(90),
            ),
            IssueDetailWatchAction::None
        );

        // Missing media_item_id never renders a watch link.
        assert_eq!(
            resolve_issue_detail_watch_action(
                None,
                MediaKind::Movie,
                Some("demo-movie-1"),
                Some(90)
            ),
            IssueDetailWatchAction::None
        );

        // Unsafe ids are strictly rejected even if return_watch_item_id also carried them.
        let too_long = "x".repeat(65);
        for bad in [
            "",
            " ",
            " abc ",
            "../etc/passwd",
            "a/b",
            r"a\b",
            "id?t=10",
            "id#frag",
            "id%2fbad",
            "javascript:alert(1)",
            too_long.as_str(),
        ] {
            assert_eq!(
                resolve_issue_detail_watch_action(Some(bad), MediaKind::Movie, None, None),
                IssueDetailWatchAction::None,
                "unsafe media_item_id `{bad}` must not produce a watch link"
            );
            assert_eq!(
                resolve_issue_detail_watch_action(Some(bad), MediaKind::Movie, Some(bad), Some(42),),
                IssueDetailWatchAction::None,
                "unsafe media_item_id `{bad}` must not produce BackToWatching"
            );
        }
    }

    #[test]
    fn issue_detail_watch_action_preserves_back_to_watching_without_duplicate_watch_button() {
        // Matching active return_watch_item_id uses BackToWatching with exact timestamp.
        assert_eq!(
            resolve_issue_detail_watch_action(
                Some("ep-2"),
                MediaKind::Series,
                Some("ep-2"),
                Some(754),
            ),
            IssueDetailWatchAction::BackToWatching {
                item_id: "ep-2".to_string(),
                position_secs: Some(754),
                href: "/watch/ep-2?t=754".to_string(),
            }
        );

        // Matching return_watch_item_id with unknown/zero position resumes via ?start=resume.
        assert_eq!(
            resolve_issue_detail_watch_action(Some("ep-2"), MediaKind::Series, Some("ep-2"), None),
            IssueDetailWatchAction::BackToWatching {
                item_id: "ep-2".to_string(),
                position_secs: None,
                href: "/watch/ep-2?start=resume".to_string(),
            }
        );
        assert_eq!(
            resolve_issue_detail_watch_action(
                Some("ep-2"),
                MediaKind::Series,
                Some("ep-2"),
                Some(0),
            ),
            IssueDetailWatchAction::BackToWatching {
                item_id: "ep-2".to_string(),
                position_secs: Some(0),
                href: "/watch/ep-2?start=resume".to_string(),
            }
        );

        // Viewing a DIFFERENT issue's details while return_watch_item_id is set for another
        // title renders WatchInMcHub for the viewed issue (never hijacks to the unrelated item).
        assert_eq!(
            resolve_issue_detail_watch_action(
                Some("mov-99"),
                MediaKind::Movie,
                Some("ep-2"),
                Some(754),
            ),
            IssueDetailWatchAction::WatchInMcHub {
                item_id: "mov-99".to_string(),
                href: "/watch/mov-99".to_string(),
            }
        );
    }

    #[test]
    fn issue_detail_watch_aria_labels_include_title_with_clean_fallback() {
        let watch = IssueDetailWatchAction::WatchInMcHub {
            item_id: "mov-1".into(),
            href: "/watch/mov-1".into(),
        };
        assert_eq!(
            issue_detail_watch_aria_label(&watch, "  Dune: Part Two  "),
            Some("Watch Dune: Part Two in McHub".to_string())
        );
        assert_eq!(
            issue_detail_watch_aria_label(&watch, "   "),
            Some("Watch in McHub".to_string())
        );

        let back = IssueDetailWatchAction::BackToWatching {
            item_id: "ep-2".into(),
            position_secs: Some(30),
            href: "/watch/ep-2?t=30".into(),
        };
        assert_eq!(
            issue_detail_watch_aria_label(&back, "Harbor Lights"),
            Some("Back to watching Harbor Lights".to_string())
        );
        assert_eq!(
            issue_detail_watch_aria_label(&back, ""),
            Some("Back to watching".to_string())
        );

        assert_eq!(
            issue_detail_watch_aria_label(&IssueDetailWatchAction::None, "Dune"),
            None
        );
    }
}
