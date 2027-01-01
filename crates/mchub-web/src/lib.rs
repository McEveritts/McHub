//! Root Leptos 0.8 application state (`AppContext`), client-side router, and theme hydration.

pub mod account;
pub mod admin_pulse;
pub mod admin_s3_backups;
pub mod admin_tube_account;
pub mod admin_updates;
pub mod api;
pub mod command_palette;
pub mod components;
pub mod crash;
pub mod dialog;
pub mod icons;
pub mod modals;
pub mod music;
pub mod pages;
pub mod playback_arbiter;
pub mod player;
pub mod push_devices;
pub mod remote;
pub mod report_modal;
pub mod sessions;
pub mod shell;
pub mod startup;
pub mod tube;

use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::panic::AssertUnwindSafe;

use gloo_events::EventListener;
use gloo_timers::callback::Timeout;
use leptos::prelude::*;
use mchub_models::{
    AdminReportsResponse, Announcement, AnnouncementsResponse, ChannelsResponse, ConnectedDevice,
    DeviceFormFactor, IssueListResponse, MediaItem, MediaKind, MediaRef, NotificationItem,
    NotificationPrefs, NotificationsResponse, Platform, PublicConfig, SessionResponse,
    SyncSnapshotResponse, SyncedDraft, UpdateMode, UpdateStatusResponse,
    UpdateWorkspaceStateRequest, UpsertDraftRequest, UserSummary, UserWorkspaceState,
    WsClientEvent, WsServerEvent,
};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

pub const WEB_VERSION: &str = env!("MCHUB_WEB_VERSION");
pub const WEB_BUILD_ID: &str = env!("MCHUB_WEB_BUILD_ID");

const THEME_STORAGE_KEY: &str = "mchub_theme";
const TEXT_SIZE_STORAGE_KEY: &str = "mchub_text_size";
const DEVICE_ID_STORAGE_KEY: &str = "mchub_device_id";
const SIDEBAR_STORAGE_KEY: &str = "mchub_sidebar";
/// Written after each sign-in so that other open tabs check at once whose session they now have.
const SIGNED_IN_AT_STORAGE_KEY: &str = "mchub_signed_in_at";
/// Per-device "Live device mirror" switch. Not synced: each device decides whether it follows.
const FOLLOW_LIVE_DEVICES_STORAGE_KEY: &str = "mchub_follow_live_devices";
/// Prefix for this device's own workspace snapshot (`{prefix}{user_id}`), used to restore
/// pages while the mirror is off instead of another device's search, channel or filters.
const LOCAL_WORKSPACE_STORAGE_PREFIX: &str = "mchub_local_workspace:";
const TOAST_DURATION_MS: u32 = 4_500;
const TOAST_ERROR_DURATION_MS: u32 = 5_500;
const TOAST_RESUME_MIN_MS: u32 = 800;
const MAX_QUEUED_TOASTS: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Home,
    Requests,
    /// Native library browse & title detail (`/library` and `/library/*`).
    Library,
    Epg,
    Discuss,
    Issues,
    Guide,
    Login,
    /// Native player at `/watch/{item_id}` (item id is read from `AppContext::path`).
    Watch,
    /// Native YouTube frontend: `/youtube*`, `/feed/*`, `/shorts/*`, `/@*`, `/channel/*`,
    /// `/playlist`, `/results`, and `/watch?v=` (never Jellyfin's `/watch/{item_id}`).
    Tube,
    /// Native Music frontend (`/music` and `/music/*`).
    Music,
}

impl Route {
    pub fn from_path(raw: &str) -> Self {
        // Checked before `/watch`, so `/watch?v=…` opens YouTube while `/watch/{id}` stays
        // Jellyfin's player.
        if crate::tube::is_youtube_path(raw) {
            return Route::Tube;
        }
        if crate::music::is_music_path(raw) {
            return Route::Music;
        }
        let pathname = raw.split('?').next().unwrap_or("/");
        let trimmed = pathname.trim_end_matches('/');
        match trimmed {
            "/requests" | "/seerr" => Route::Requests,
            "/library" => Route::Library,
            "/epg" => Route::Epg,
            "/discuss" => Route::Discuss,
            "/issues" => Route::Issues,
            "/guide" => Route::Guide,
            "/login" => Route::Login,
            "/watch" => Route::Watch,
            p if p.starts_with("/requests/") || p.starts_with("/seerr/") => Route::Requests,
            p if p.starts_with("/library/") => Route::Library,
            p if p.starts_with("/epg/") => Route::Epg,
            p if p.starts_with("/discuss/") => Route::Discuss,
            p if p.starts_with("/issues/") => Route::Issues,
            p if p.starts_with("/guide/") => Route::Guide,
            p if p.starts_with("/login/") => Route::Login,
            p if p.starts_with("/watch/") => Route::Watch,
            _ => Route::Home,
        }
    }

    pub fn title(self) -> &'static str {
        match self {
            Route::Home => "Home",
            Route::Requests => "Requests",
            Route::Library => "Library",
            Route::Epg => "TV Guide",
            Route::Discuss => "Chat",
            Route::Issues => "Help & Fixes",
            Route::Guide => "TV & App Setup",
            Route::Login => "Sign in",
            Route::Watch => "Watching",
            Route::Tube => "YouTube",
            Route::Music => "Music",
        }
    }

    pub fn short_title(self) -> &'static str {
        match self {
            Route::Home => "Home",
            Route::Requests => "Requests",
            Route::Library => "Library",
            Route::Epg => "Guide",
            Route::Discuss => "Chat",
            Route::Issues => "Help",
            Route::Guide => "TV Setup",
            Route::Login => "Sign in",
            Route::Watch => "Watch",
            Route::Tube => "YouTube",
            Route::Music => "Music",
        }
    }

    pub fn is_full_bleed(self) -> bool {
        matches!(self, Route::Discuss | Route::Watch)
    }

    /// Routes that cover the whole viewport (no sidebar, header, or mobile nav).
    pub fn is_immersive(self) -> bool {
        matches!(self, Route::Watch)
    }

    /// Pages that derive everything from `AppContext::path`, so a move between two of their
    /// paths (a tab, filter, title or search change) updates them in place. Other pages read
    /// the URL once when they mount and are rebuilt on every navigation.
    ///
    /// YouTube sub-navigation (feed, watch, channel, search) never remounts `<TubePage />`,
    /// so the persistent `<TubePlayerHost />` and its page state survive every move.
    pub fn keeps_page_on_path_change(self) -> bool {
        matches!(
            self,
            Route::Library | Route::Requests | Route::Tube | Route::Music
        )
    }
}

/// Whether moving from `prev` to `next` must rebuild the page component.
pub(crate) fn route_change_remounts_page(prev: Route, next: Route) -> bool {
    prev != next || !next.keeps_page_on_path_change()
}

pub(crate) fn page_title_for_route_kind(
    is_authenticated: Option<bool>,
    route: Route,
) -> &'static str {
    if route == Route::Login || is_authenticated == Some(false) {
        return "Sign in — McHub";
    }
    if is_authenticated != Some(true) {
        return "McHub";
    }
    match route {
        Route::Home => "Home — McHub",
        Route::Requests => "Requests — McHub",
        Route::Library => "Library — McHub",
        Route::Epg => "TV Guide — McHub",
        Route::Discuss => "Chat — McHub",
        Route::Issues => "Help & Fixes — McHub",
        Route::Guide => "TV & App Setup — McHub",
        Route::Watch => "Watch — McHub",
        Route::Tube => "YouTube — McHub",
        Route::Music => "Music — McHub",
        Route::Login => "Sign in — McHub",
    }
}

#[cfg(test)]
pub(crate) fn page_title_for_route(is_authenticated: Option<bool>, path: &str) -> &'static str {
    page_title_for_route_kind(is_authenticated, Route::from_path(path))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDiscussDraft {
    pub channel: String,
    pub media_ref: MediaRef,
    pub prefill_body: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingIssueDraft {
    pub media_kind: MediaKind,
    pub media_item_id: Option<String>,
    pub media_title: String,
    pub media_detail: Option<String>,
    /// Preselected device platform when handed off from the native player.
    pub platform: Option<Platform>,
    /// True when opened from `/watch/{id}` so the form auto-applies device & playback context.
    pub from_native_player: bool,
    /// Optional client-side player diagnostics (play method, codecs, bitrate, errors).
    pub diagnostics: Option<String>,
    /// Where "Back to watching" resumes, in whole seconds; `None` for live TV or an unknown
    /// position.
    pub return_position_secs: Option<u64>,
}

/// The `/watch` path "Back to watching" returns to: the reported position when it's known,
/// otherwise the saved resume point. Live TV ignores both and joins live.
pub fn watch_return_path(item_id: &str, position_secs: Option<u64>) -> String {
    match position_secs.filter(|p| *p >= 1) {
        Some(pos) => format!("/watch/{item_id}?t={pos}"),
        None => format!("/watch/{item_id}?start=resume"),
    }
}

/// Pure history eligibility rule for the player's Back button:
/// `history.back()` is safe only when the current `/watch` history entry was pushed directly
/// from an in-app non-immersive, non-login route (or preserved via `replace_path` across
/// in-player episode/channel switches). Forward navigation away from a directly-opened `/watch`
/// (e.g. to `/issues?new=1`) followed by browser Back must NEVER make player Back leave the app.
pub(crate) fn compute_watch_back_eligible(
    prev_route: Route,
    next_route: Route,
    prev_eligible: bool,
    is_replace: bool,
) -> bool {
    if !next_route.is_immersive() {
        return false;
    }
    if is_replace {
        prev_route.is_immersive() && prev_eligible
    } else {
        !prev_route.is_immersive() && prev_route != Route::Login
    }
}

fn push_url_with_watch_back(path: &str, eligible: bool) {
    if let Some(window) = web_sys::window() {
        if let Ok(history) = window.history() {
            let _ = history.push_state_with_url(&JsValue::from_bool(eligible), "", Some(path));
        }
    }
}

fn replace_url_with_watch_back(path: &str, eligible: bool) {
    if let Some(window) = web_sys::window() {
        if let Ok(history) = window.history() {
            let _ = history.replace_state_with_url(&JsValue::from_bool(eligible), "", Some(path));
        }
    }
}

fn read_watch_back_from_history() -> bool {
    web_sys::window()
        .and_then(|w| w.history().ok())
        .and_then(|h| h.state().ok())
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

/// History state of a report entry that the player's "Report a problem" pushed, followed by the
/// reported item id and this page load's start time. The entry right behind it is that item's
/// player, and stepping back to it stays in this document only while the page hasn't reloaded,
/// so a reloaded report page no longer matches and replaces its entry instead.
const REPORT_FROM_WATCH_STATE: &str = "mchub:report-from-watch:";

fn report_from_watch_state(item_id: &str) -> String {
    let page_load = web_sys::window()
        .and_then(|w| w.performance())
        .map_or(0.0, |p| p.time_origin());
    format!("{REPORT_FROM_WATCH_STATE}{item_id}@{page_load:.3}")
}

fn current_history_state_string() -> Option<String> {
    web_sys::window()?.history().ok()?.state().ok()?.as_string()
}

#[derive(Clone)]
pub struct ToastItem {
    pub tone: String,
    pub message: String,
    pub action_label: Option<String>,
    pub on_action: Option<Callback<()>>,
    pub on_expire: Option<Callback<()>>,
}

fn default_toast_duration_ms(tone: &str) -> u32 {
    if tone == "bad" {
        TOAST_ERROR_DURATION_MS
    } else {
        TOAST_DURATION_MS
    }
}

#[derive(Clone)]
pub(crate) struct QueuedToast {
    pub(crate) item: ToastItem,
    pub(crate) duration_ms: u32,
}

/// Pure FIFO queue backing `AppContext::toast` with consecutive duplicate suppression
/// and bounded waiting capacity (`MAX_QUEUED_TOASTS`, dropping the oldest waiting entry).
#[derive(Clone, Default)]
pub(crate) struct ToastQueueState {
    pending: VecDeque<QueuedToast>,
}

impl ToastQueueState {
    /// Returns `(display_immediately, evicted_to_expire)`.
    pub(crate) fn enqueue(
        &mut self,
        active: Option<&ToastItem>,
        incoming: QueuedToast,
    ) -> (Option<QueuedToast>, Vec<ToastItem>) {
        let Some(current) = active else {
            return (Some(incoming), Vec::new());
        };
        if incoming.item.on_action.is_none() {
            let tail = self.pending.back().map_or(current, |entry| &entry.item);
            if tail.on_action.is_none()
                && tail.tone == incoming.item.tone
                && tail.message == incoming.item.message
            {
                return (None, Vec::new());
            }
        }
        let mut evicted = Vec::new();
        while self.pending.len() >= MAX_QUEUED_TOASTS {
            let drop_idx = self
                .pending
                .iter()
                .position(|entry| entry.item.on_action.is_none())
                .unwrap_or(0);
            if let Some(removed) = self.pending.remove(drop_idx) {
                evicted.push(removed.item);
            }
        }
        self.pending.push_back(incoming);
        (None, evicted)
    }

    pub(crate) fn pop_next(&mut self) -> Option<QueuedToast> {
        self.pending.pop_front()
    }

    pub(crate) fn drain_all(&mut self) -> Vec<ToastItem> {
        self.pending.drain(..).map(|entry| entry.item).collect()
    }
}

#[derive(Default)]
struct ToastTimerState {
    timeout: Option<Timeout>,
    started_at_ms: Option<f64>,
    remaining_ms: u32,
    paused_hover: bool,
    paused_focus: bool,
}

impl ToastTimerState {
    fn is_paused(&self) -> bool {
        self.paused_hover || self.paused_focus
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PendingDraftOp {
    Upsert {
        payload_json: String,
        device_id: String,
        device_label: String,
    },
    Clear {
        device_id: String,
        device_label: String,
    },
}

/// When to send a workspace change recorded by [`PendingSyncQueue::record_workspace_patch`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspaceFlush {
    /// First change of a burst: send it now, then end the burst on the next tick
    /// ([`PendingSyncQueue::end_burst`]) and send what it collected.
    Now,
    /// A burst is open: the change goes out with the send at its end.
    AtBurstEnd,
}

/// Tracks unacknowledged local workspace patches and draft edits so writes sent into a
/// half-open or disconnected socket are preserved across `SyncSnapshot` and replayed on reconnect.
///
/// Workspace changes are sent in bursts: [`Self::record_workspace_patch`] has the first change
/// of a burst sent at once and collects the rest until [`Self::end_burst`], and
/// [`Self::take_unsent_workspace`] hands each send out as one patch tagged with a fresh
/// `client_seq`. The server echoes that number, so the sender acknowledges exactly what it
/// sent even when the server trims or rewrites values.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingSyncQueue {
    /// Workspace changes recorded but not sent yet.
    unsent_workspace: Option<UpdateWorkspaceStateRequest>,
    /// A burst's first change went out and its end-of-burst send is scheduled.
    burst_open: bool,
    /// Workspace changes sent but not yet acknowledged, merged; `client_seq` is the newest send.
    workspace_patch: Option<UpdateWorkspaceStateRequest>,
    /// Last `client_seq` handed out. Each tab starts at a random offset so tabs that share a
    /// device id never acknowledge each other's patches.
    last_seq: u64,
    drafts: HashMap<String, PendingDraftOp>,
}

fn merge_workspace_patch(
    base: &mut UpdateWorkspaceStateRequest,
    next: UpdateWorkspaceStateRequest,
) {
    base.device_id = next.device_id;
    base.device_label = next.device_label;
    base.form_factor = next.form_factor;
    if next.last_path.is_some() {
        base.last_path = next.last_path;
    }
    if next.last_activity_summary.is_some() {
        base.last_activity_summary = next.last_activity_summary;
    }
    if next.theme.is_some() {
        base.theme = next.theme;
    }
    if next.text_size.is_some() {
        base.text_size = next.text_size;
    }
    if next.home_search_query.is_some() {
        base.home_search_query = next.home_search_query;
    }
    if next.home_search_kind.is_some() {
        base.home_search_kind = next.home_search_kind;
    }
    if next.discuss_channel.is_some() {
        base.discuss_channel = next.discuss_channel;
    }
    if next.discuss_thread_id.is_some() {
        base.discuss_thread_id = next.discuss_thread_id;
    }
    if next.issues_status_filter.is_some() {
        base.issues_status_filter = next.issues_status_filter;
    }
    if next.issues_media_filter.is_some() {
        base.issues_media_filter = next.issues_media_filter;
    }
    if next.issues_platform_filter.is_some() {
        base.issues_platform_filter = next.issues_platform_filter;
    }
    if next.issues_sort.is_some() {
        base.issues_sort = next.issues_sort;
    }
    if next.issues_mine_only.is_some() {
        base.issues_mine_only = next.issues_mine_only;
    }
    if next.issues_search_query.is_some() {
        base.issues_search_query = next.issues_search_query;
    }
    if next.issues_detail_id.is_some() {
        base.issues_detail_id = next.issues_detail_id;
    }
    if next.follow_live_devices.is_some() {
        base.follow_live_devices = next.follow_live_devices;
    }
    if next.player_prefs.is_some() {
        base.player_prefs = next.player_prefs;
    }
    if next.client_seq.is_some() {
        base.client_seq = next.client_seq;
    }
}

fn workspace_state_matches_patch(
    state: &UserWorkspaceState,
    patch: &UpdateWorkspaceStateRequest,
) -> bool {
    patch.last_path.as_deref().is_none_or(|v| {
        state.last_path == v
            || ((v.starts_with("/issues?") || v.starts_with("/issues/?"))
                && pages::issues::strip_issue_detail_query(v) == state.last_path)
            || ((v.starts_with("/discuss?") || v.starts_with("/discuss/?"))
                && pages::discuss::strip_thread_query(v) == state.last_path)
    }) && patch.last_activity_summary.as_deref().is_none_or(|v| {
        state.last_activity_summary == v
            || (v == "Help & Fixes · Viewing report"
                && state.last_activity_summary == "Help & Fixes"
                && state.issues_detail_id.is_none())
    }) && patch.theme.as_deref().is_none_or(|v| state.theme == v)
        && patch
            .text_size
            .as_deref()
            .is_none_or(|v| state.text_size == v)
        && patch
            .home_search_query
            .as_deref()
            .is_none_or(|v| state.home_search_query == v)
        && patch
            .home_search_kind
            .as_deref()
            .is_none_or(|v| state.home_search_kind == v)
        && patch
            .discuss_channel
            .as_deref()
            .is_none_or(|v| state.discuss_channel == v)
        && patch.discuss_thread_id.as_ref().is_none_or(|v| {
            &state.discuss_thread_id == v || (v.is_some() && state.discuss_thread_id.is_none())
        })
        && patch
            .issues_status_filter
            .as_deref()
            .is_none_or(|v| state.issues_status_filter == v)
        && patch
            .issues_media_filter
            .as_deref()
            .is_none_or(|v| state.issues_media_filter == v)
        && patch
            .issues_platform_filter
            .as_deref()
            .is_none_or(|v| state.issues_platform_filter == v)
        && patch
            .issues_sort
            .as_deref()
            .is_none_or(|v| state.issues_sort == v)
        && patch
            .issues_mine_only
            .is_none_or(|v| state.issues_mine_only == v)
        && patch
            .issues_search_query
            .as_deref()
            .is_none_or(|v| state.issues_search_query == v)
        && patch.issues_detail_id.as_ref().is_none_or(|v| {
            &state.issues_detail_id == v || (v.is_some() && state.issues_detail_id.is_none())
        })
        && patch
            .follow_live_devices
            .is_none_or(|v| state.follow_live_devices == v)
        && patch
            .player_prefs
            .as_ref()
            .is_none_or(|v| state.player_prefs.as_ref() == Some(&v.sanitized()))
}

impl PendingSyncQueue {
    /// A queue whose first `client_seq` is `start + 1`.
    pub(crate) fn with_seq_start(start: u64) -> Self {
        Self {
            last_seq: start,
            ..Self::default()
        }
    }

    /// Records a local workspace change and says when to send it. The first change of a burst
    /// goes out at once, so a route change reaches the other devices before this page renders.
    /// Changes made while the burst is open (the new page's own redirect or restore, in the
    /// same tick) are merged and sent together when it ends.
    pub(crate) fn record_workspace_patch(
        &mut self,
        mut patch: UpdateWorkspaceStateRequest,
    ) -> WorkspaceFlush {
        patch.client_seq = None;
        match self.unsent_workspace.as_mut() {
            Some(existing) => merge_workspace_patch(existing, patch),
            None => self.unsent_workspace = Some(patch),
        }
        if self.burst_open {
            WorkspaceFlush::AtBurstEnd
        } else {
            self.burst_open = true;
            WorkspaceFlush::Now
        }
    }

    /// Closes the current burst. The caller then sends whatever the burst collected.
    pub(crate) fn end_burst(&mut self) {
        self.burst_open = false;
    }

    /// Takes the changes not sent yet as one patch with a fresh `client_seq` and keeps them as
    /// unacknowledged until the server echoes that number.
    pub(crate) fn take_unsent_workspace(&mut self) -> Option<UpdateWorkspaceStateRequest> {
        let mut patch = self.unsent_workspace.take()?;
        self.last_seq = self.last_seq.wrapping_add(1).max(1);
        patch.client_seq = Some(self.last_seq);
        match self.workspace_patch.as_mut() {
            Some(existing) => merge_workspace_patch(existing, patch.clone()),
            None => self.workspace_patch = Some(patch.clone()),
        }
        Some(patch)
    }

    /// Acknowledges this device's own `WorkspaceStateSynced` echo.
    pub(crate) fn ack_workspace_synced(
        &mut self,
        state: &UserWorkspaceState,
        origin_device_id: &str,
        local_device_id: &str,
        origin_client_seq: Option<u64>,
    ) {
        if origin_device_id != local_device_id {
            return;
        }
        self.ack_workspace(state, origin_client_seq);
    }

    /// Acknowledges an HTTP `PUT /api/hub/sync/state` that sent `sent_seq`.
    pub(crate) fn ack_workspace_http(&mut self, state: &UserWorkspaceState, sent_seq: Option<u64>) {
        self.ack_workspace(state, sent_seq);
    }

    /// The server applies one socket's patches in order, so the echo of the newest send
    /// covers every earlier one. An echo without a number (an older server) falls back to
    /// comparing the merged fields with the new state.
    fn ack_workspace(&mut self, state: &UserWorkspaceState, seq: Option<u64>) {
        let Some(pending) = self.workspace_patch.as_ref() else {
            return;
        };
        let acked = match (seq, pending.client_seq) {
            (Some(echo), Some(newest)) => echo == newest,
            _ => workspace_state_matches_patch(state, pending),
        };
        if acked {
            self.workspace_patch = None;
        }
    }

    fn any_pending_workspace(&self, has: impl Fn(&UpdateWorkspaceStateRequest) -> bool) -> bool {
        self.unsent_workspace.as_ref().is_some_and(&has)
            || self.workspace_patch.as_ref().is_some_and(&has)
    }

    pub(crate) fn has_pending_theme(&self) -> bool {
        self.any_pending_workspace(|p| p.theme.is_some())
    }

    pub(crate) fn has_pending_text_size(&self) -> bool {
        self.any_pending_workspace(|p| p.text_size.is_some())
    }

    pub(crate) fn has_pending_player_prefs(&self) -> bool {
        self.any_pending_workspace(|p| p.player_prefs.is_some())
    }

    pub(crate) fn record_draft_upsert(
        &mut self,
        scope: String,
        payload_json: String,
        device_id: String,
        device_label: String,
    ) {
        self.drafts.insert(
            scope,
            PendingDraftOp::Upsert {
                payload_json,
                device_id,
                device_label,
            },
        );
    }

    pub(crate) fn record_draft_clear(
        &mut self,
        scope: String,
        device_id: String,
        device_label: String,
    ) {
        self.drafts.insert(
            scope,
            PendingDraftOp::Clear {
                device_id,
                device_label,
            },
        );
    }

    pub(crate) fn ack_draft_synced(&mut self, draft: &SyncedDraft, local_device_id: &str) {
        if draft.updated_by_device_id != local_device_id {
            return;
        }
        let matches = matches!(
            self.drafts.get(&draft.scope),
            Some(PendingDraftOp::Upsert { payload_json, .. }) if payload_json == &draft.payload_json
        );
        if matches {
            self.drafts.remove(&draft.scope);
        }
    }

    pub(crate) fn ack_draft_cleared(
        &mut self,
        scope: &str,
        origin_device_id: &str,
        local_device_id: &str,
    ) {
        if origin_device_id != local_device_id {
            return;
        }
        if matches!(self.drafts.get(scope), Some(PendingDraftOp::Clear { .. })) {
            self.drafts.remove(scope);
        }
    }

    pub(crate) fn ack_draft_upsert_http(&mut self, scope: &str, sent_payload: &str) {
        let matches = matches!(
            self.drafts.get(scope),
            Some(PendingDraftOp::Upsert { payload_json, .. }) if payload_json == sent_payload
        );
        if matches {
            self.drafts.remove(scope);
        }
    }

    pub(crate) fn ack_draft_clear_http(&mut self, scope: &str) {
        if matches!(self.drafts.get(scope), Some(PendingDraftOp::Clear { .. })) {
            self.drafts.remove(scope);
        }
    }

    pub(crate) fn events_to_replay(&self) -> Vec<WsClientEvent> {
        let mut events = Vec::with_capacity(self.drafts.len() + 1);
        if let Some(patch) = &self.workspace_patch {
            events.push(WsClientEvent::SyncWorkspace {
                patch: patch.clone(),
            });
        }
        let mut scopes: Vec<&String> = self.drafts.keys().collect();
        scopes.sort();
        for scope in scopes {
            if let Some(op) = self.drafts.get(scope) {
                match op {
                    PendingDraftOp::Upsert {
                        payload_json,
                        device_id,
                        device_label,
                    } => events.push(WsClientEvent::SyncDraft {
                        scope: scope.clone(),
                        payload_json: payload_json.clone(),
                        device_id: device_id.clone(),
                        device_label: device_label.clone(),
                    }),
                    PendingDraftOp::Clear {
                        device_id,
                        device_label,
                    } => events.push(WsClientEvent::ClearDraft {
                        scope: scope.clone(),
                        device_id: device_id.clone(),
                        device_label: device_label.clone(),
                    }),
                }
            }
        }
        events
    }

    pub(crate) fn overlay_draft_map(
        &self,
        map: &mut HashMap<String, SyncedDraft>,
        existing_local: &HashMap<String, SyncedDraft>,
    ) {
        for (scope, op) in &self.drafts {
            match op {
                PendingDraftOp::Upsert {
                    payload_json,
                    device_id,
                    device_label,
                } => {
                    let preserved =
                        existing_local
                            .get(scope)
                            .cloned()
                            .unwrap_or_else(|| SyncedDraft {
                                scope: scope.clone(),
                                payload_json: payload_json.clone(),
                                updated_by_device_id: device_id.clone(),
                                updated_by_device_label: device_label.clone(),
                                revision: map
                                    .get(scope)
                                    .map(|d| d.revision.saturating_add(1))
                                    .unwrap_or(1),
                                updated_at: String::new(),
                            });
                    map.insert(scope.clone(), preserved);
                }
                PendingDraftOp::Clear { .. } => {
                    map.remove(scope);
                }
            }
        }
    }

    pub(crate) fn clear(&mut self) {
        self.unsent_workspace = None;
        self.burst_open = false;
        self.workspace_patch = None;
        self.drafts.clear();
    }
}

#[derive(Clone, Copy)]
pub struct AppContext {
    pub route: RwSignal<Route>,
    pub path: RwSignal<String>,
    pub config: RwSignal<Option<PublicConfig>>,
    pub session: RwSignal<Option<SessionResponse>>,
    pub auth_loading: RwSignal<bool>,
    pub theme: RwSignal<String>,
    pub text_size: RwSignal<String>,
    pub sidebar_expanded: RwSignal<bool>,
    pub ws_connected: RwSignal<bool>,
    pub resync_epoch: RwSignal<u64>,
    /// The Music player of the signed-in shell. Kept here because a session can end in code that
    /// runs outside any component, where `use_context` finds nothing.
    music_ui: StoredValue<Option<music::MusicUiContext>>,
    pub session_expired_notice: RwSignal<Option<String>>,
    pub account_deleted_notice: RwSignal<Option<String>>,
    pub ws_event: RwSignal<Option<(u64, WsServerEvent)>>,
    pub online_users: RwSignal<Vec<UserSummary>>,
    pub open_issues_count: RwSignal<i64>,
    pub open_reports_count: RwSignal<i64>,
    pub update_available_tag: RwSignal<Option<String>>,
    pub server_updated_version: RwSignal<Option<String>>,
    pub server_update_dismissed: RwSignal<bool>,
    boot_build_id: RwSignal<Option<String>>,
    chrome_hydrated_for: RwSignal<Option<String>>,
    pub announcements: RwSignal<Vec<Announcement>>,
    pub notifications: RwSignal<Vec<NotificationItem>>,
    /// `None` while the notification list has yet to load.
    pub notifications_load: RwSignal<Option<Result<(), String>>>,
    pub notification_prefs: RwSignal<NotificationPrefs>,
    pub unread_notifications: RwSignal<i64>,
    pub unread_chat_count: RwSignal<i64>,
    pub quick_connect_open: RwSignal<bool>,
    pub announcement_modal_open: RwSignal<bool>,
    pub notif_popover_open: RwSignal<bool>,
    pub discuss_draft: RwSignal<Option<PendingDiscussDraft>>,
    /// Something from Music on its way to Chat, until a channel is chosen.
    pub music_share: RwSignal<Option<PendingDiscussDraft>>,
    pub issue_draft: RwSignal<Option<PendingIssueDraft>>,
    pub toast: RwSignal<Option<ToastItem>>,
    pub device_id: StoredValue<String>,
    pub device_label: RwSignal<String>,
    pub device_form_factor: RwSignal<DeviceFormFactor>,
    pub workspace_state: RwSignal<UserWorkspaceState>,
    pub synced_drafts: RwSignal<HashMap<String, SyncedDraft>>,
    pub connected_devices: RwSignal<Vec<ConnectedDevice>>,
    /// "Live device mirror" for this device only (stored in localStorage, never synced).
    pub follow_live_devices: RwSignal<bool>,
    pub last_remote_sync_label: RwSignal<Option<String>>,
    pub continuity_resume: RwSignal<Option<(String, String, String)>>,
    /// Devices whose "Continue from …" offer was dismissed in this tab; they are not offered
    /// again until the next sign-in or reload, however often they change pages.
    continuity_dismissed: StoredValue<HashSet<String>>,
    /// This device's own workspace fields `(user id, state)`, loaded lazily from localStorage.
    local_workspace: StoredValue<Option<(String, UserWorkspaceState)>>,
    /// Bumped by each `navigate_without_sync`; only the newest one ends the suppression.
    remote_nav_gen: StoredValue<u64>,
    /// True when the latest navigation was applied from another device's synced route
    /// (`follow_live_devices`), not from a gesture in this tab. The player must not autoplay then.
    pub nav_is_remote: RwSignal<bool>,
    /// True when the active `/watch` history entry was reached from an in-app non-watch,
    /// non-login route so the player's Back button can safely call `history.back()`.
    pub can_history_back_from_watch: RwSignal<bool>,
    /// Set while "Back to watching" steps back to the player's own history entry, whose URL
    /// doesn't carry the position: the item id and whole seconds (`None` resumes).
    watch_return_start: StoredValue<Option<(String, Option<u64>)>>,
    suppress_route_sync: RwSignal<bool>,
    toast_queue: RwSignal<ToastQueueState>,
    toast_timer: StoredValue<RefCell<ToastTimerState>, LocalStorage>,
    ws_out_seq: RwSignal<u64>,
    ws_outbound_queue: StoredValue<RefCell<VecDeque<WsClientEvent>>, LocalStorage>,
    pending_sync: StoredValue<RefCell<PendingSyncQueue>, LocalStorage>,
}

fn local_workspace_storage_key(user_id: &str) -> String {
    format!("{LOCAL_WORKSPACE_STORAGE_PREFIX}{user_id}")
}

/// Copy the fields pages restore on mount (search, channel, thread, filters, last path) from a
/// patch this device sent into its own snapshot.
pub(crate) fn apply_patch_to_local_workspace(
    state: &mut UserWorkspaceState,
    patch: &UpdateWorkspaceStateRequest,
) {
    if let Some(v) = &patch.last_path {
        state.last_path = v.clone();
    }
    if let Some(v) = &patch.last_activity_summary {
        state.last_activity_summary = v.clone();
    }
    if let Some(v) = &patch.home_search_query {
        state.home_search_query = v.clone();
    }
    if let Some(v) = &patch.home_search_kind {
        state.home_search_kind = v.clone();
    }
    if let Some(v) = &patch.discuss_channel {
        state.discuss_channel = v.clone();
    }
    if let Some(v) = &patch.discuss_thread_id {
        state.discuss_thread_id = v.clone();
    }
    if let Some(v) = &patch.issues_status_filter {
        state.issues_status_filter = v.clone();
    }
    if let Some(v) = &patch.issues_media_filter {
        state.issues_media_filter = v.clone();
    }
    if let Some(v) = &patch.issues_platform_filter {
        state.issues_platform_filter = v.clone();
    }
    if let Some(v) = &patch.issues_sort {
        state.issues_sort = v.clone();
    }
    if let Some(v) = patch.issues_mine_only {
        state.issues_mine_only = v;
    }
    if let Some(v) = &patch.issues_search_query {
        state.issues_search_query = v.clone();
    }
    if let Some(v) = &patch.issues_detail_id {
        state.issues_detail_id = v.clone();
    }
}

/// Canonicalize the path published to multi-device workspace sync.
/// For `/watch/{id}` routes, strip ephemeral query parameters like `?t=120` or `?start=resume`
/// so seeking / return-to-watch links never cause PATCH storms or pollute other devices' resume URLs.
pub(crate) fn canonical_sync_path(path: &str, route: Route) -> String {
    if route == Route::Watch {
        if let Some(id) = pages::watch::watch_item_id(path) {
            return format!("/watch/{id}");
        }
    }
    if route == Route::Tube {
        if let tube::TubeView::Watch {
            video_id,
            start_secs: Some(_),
            playlist_id,
            party_code,
            is_short,
        } = tube::parse_tube_view(path)
        {
            // Drop the ephemeral `t=` so other devices never resume from a stale offset
            // (progress syncs separately through `TubeProgressUpdated`).
            return tube::TubeView::Watch {
                video_id,
                start_secs: None,
                playlist_id,
                party_code,
                is_short,
            }
            .to_href();
        }
    }
    path.to_string()
}

/// The YouTube video id `path` plays, if it is a YouTube watch or Shorts path.
fn tube_watch_video_id(path: &str) -> Option<String> {
    if !tube::is_youtube_path(path) {
        return None;
    }
    match tube::parse_tube_view(path) {
        tube::TubeView::Watch { video_id, .. } => Some(video_id),
        _ => None,
    }
}

/// Decide whether a client route transition should publish a workspace sync patch.
/// Skips login routes and skips query-only `/watch/{id}` transitions for the same item id
/// (e.g., `?t=` updates), preventing PATCH storms and preserving rich `Watching · <Title>` summaries.
pub(crate) fn should_sync_route_change(
    prev_path: &str,
    next_path: &str,
    next_route: Route,
) -> bool {
    if next_route == Route::Login {
        return false;
    }
    if next_route == Route::Watch {
        if let (Some(prev_id), Some(next_id)) = (
            pages::watch::watch_item_id(prev_path),
            pages::watch::watch_item_id(next_path),
        ) {
            if prev_id == next_id {
                return false;
            }
        }
    }
    if next_route == Route::Tube {
        // Query-only changes on the same YouTube video (`t=`, `list=`) never re-sync.
        if let (Some(prev_id), Some(next_id)) = (
            tube_watch_video_id(prev_path),
            tube_watch_video_id(next_path),
        ) {
            if prev_id == next_id {
                return false;
            }
        }
    }
    true
}

impl AppContext {
    pub fn navigate(&self, path: &str) {
        self.navigate_with_history(path, false);
    }

    /// Move to `path`, pushing a history entry or (`replace`) rewriting the current one.
    /// The page is rebuilt only when [`route_change_remounts_page`] says so; pages that
    /// follow `path` (Library, Requests) update in place.
    fn navigate_with_history(&self, path: &str, replace: bool) {
        let normalized = if path.is_empty() { "/" } else { path };
        let prev_path = self.path.get_untracked();
        let prev_route = self.route.get_untracked();
        let next_route = Route::from_path(normalized);
        let watch_back = if replace {
            let prev_eligible = self.can_history_back_from_watch.get_untracked();
            let eligible = compute_watch_back_eligible(prev_route, next_route, prev_eligible, true);
            replace_url_with_watch_back(normalized, eligible);
            eligible
        } else {
            let eligible = compute_watch_back_eligible(prev_route, next_route, false, false);
            push_url_with_watch_back(normalized, eligible);
            eligible
        };
        self.can_history_back_from_watch.set(watch_back);
        self.watch_return_start.set_value(None);
        self.nav_is_remote
            .set(self.suppress_route_sync.get_untracked());
        self.path.set(normalized.to_string());
        if route_change_remounts_page(prev_route, next_route) {
            self.route.set(next_route);
        }

        self.clear_continuity_resume_for(normalized);
        self.sync_route(&prev_path, normalized, next_route);
    }

    /// Drop the "continue where you left off" offer once this tab is on that path.
    fn clear_continuity_resume_for(&self, path: &str) {
        if let Some((resume_path, _, _)) = self.continuity_resume.get_untracked() {
            let same_watch = pages::watch::watch_item_id(&resume_path).is_some()
                && pages::watch::watch_item_id(&resume_path) == pages::watch::watch_item_id(path);
            if resume_path == path || same_watch {
                self.continuity_resume.set(None);
            }
        }
    }

    /// Record the route this tab moved to in the synced workspace state, so following devices
    /// and the continuity offer see where it is. Skipped for moves applied from another device
    /// (`navigate_without_sync`), for the login page, and for query-only `/watch/{id}` changes.
    fn sync_route(&self, prev_path: &str, path: &str, route: Route) {
        if self.session.get_untracked().is_some()
            && !self.suppress_route_sync.get_untracked()
            && should_sync_route_change(prev_path, path, route)
        {
            let mut patch = self.new_workspace_patch();
            patch.last_path = Some(canonical_sync_path(path, route));
            patch.last_activity_summary = Some(route.title().to_string());
            self.push_workspace_patch(patch);
        }
    }

    /// Replace the current history entry instead of pushing a new one (no extra Back step).
    /// The route signal is only written when it changes, so the mounted page stays mounted;
    /// the player uses this for in-place episode, version, and channel changes.
    pub fn replace_path(&self, path: &str) {
        let normalized = if path.is_empty() { "/" } else { path };
        let prev_path = self.path.get_untracked();
        let prev_route = self.route.get_untracked();
        let next_route = Route::from_path(normalized);
        let prev_eligible = self.can_history_back_from_watch.get_untracked();
        let watch_back = compute_watch_back_eligible(prev_route, next_route, prev_eligible, true);
        replace_url_with_watch_back(normalized, watch_back);
        self.can_history_back_from_watch.set(watch_back);
        self.nav_is_remote.set(false);
        self.path.set(normalized.to_string());
        if prev_route != next_route {
            self.route.set(next_route);
        }
        self.sync_route(&prev_path, normalized, next_route);
    }

    /// Open the report page from the player for `item_id`, tagging the new history entry so
    /// "Back to watching" can return to the player's entry instead of adding another one.
    pub fn navigate_to_report_from_watch(&self, path: &str, item_id: Option<&str>) {
        self.navigate(path);
        let Some(item_id) = item_id else {
            return;
        };
        if let Some(history) = web_sys::window().and_then(|w| w.history().ok()) {
            let state = JsValue::from_str(&report_from_watch_state(item_id));
            let _ = history.replace_state(&state, "");
        }
    }

    /// Leave the report page for the player of `item_id` at `position_secs` (whole seconds;
    /// `None` resumes). If this entry came from that player's "Report a problem", go back to the
    /// player's own entry: the history gains no duplicate player entry and the player's Back
    /// keeps its destination. Otherwise replace this entry with the player.
    pub fn return_to_watch(&self, item_id: &str, position_secs: Option<u64>) {
        // A second activation before the first traversal lands (a double click, or the toast
        // and the page link) would step back past the player.
        if self.watch_return_start.with_value(Option::is_some) {
            return;
        }
        let from_player =
            current_history_state_string().is_some_and(|s| s == report_from_watch_state(item_id));
        if from_player {
            // A tab restored with only this entry has no player entry behind it.
            if let Some(history) = web_sys::window()
                .and_then(|w| w.history().ok())
                .filter(|h| h.length().is_ok_and(|len| len > 1))
            {
                self.watch_return_start
                    .set_value(Some((item_id.to_string(), position_secs)));
                if history.back().is_ok() {
                    return;
                }
                self.watch_return_start.set_value(None);
            }
        }
        self.replace_path(&watch_return_path(item_id, position_secs));
    }

    /// The path a Back / Forward traversal shows. A pending "Back to watching" settles here: when
    /// it lands on a player entry, that entry is rewritten to open the reported item at its
    /// position (it still carries how it was first opened, say `?t=30` from a chat timestamp, or
    /// shows another item the player switched to in place while the report was ahead). The
    /// player, a reload, and the synced route then all see that one path. Any other landing
    /// drops it.
    fn resolve_watch_return(&self, landed_path: String) -> String {
        let Some((item_id, position_secs)) = self
            .watch_return_start
            .try_update_value(|slot| slot.take())
            .flatten()
        else {
            return landed_path;
        };
        if crate::pages::watch::watch_item_id(&landed_path).is_none() {
            return landed_path;
        }
        let path = watch_return_path(&item_id, position_secs);
        replace_url_with_watch_back(&path, read_watch_back_from_history());
        path
    }

    /// Apply a navigation that came from another device (Live device mirror).
    ///
    /// Nothing this device does while the new page settles is published back: the page's
    /// mount effects (a Library tab redirect, a deep-linked thread) run as microtasks after
    /// this returns, so the suppression lasts until a zero-delay timeout. A move within the
    /// same page rewrites the current history entry instead of adding one, so Back on this
    /// device does not step through every filter, tab and keystroke of the other device.
    pub(crate) fn navigate_without_sync(&self, path: &str) {
        let gen = self.remote_nav_gen.get_value().wrapping_add(1);
        self.remote_nav_gen.set_value(gen);
        self.suppress_route_sync.set(true);
        let same_route = Route::from_path(path) == self.route.get_untracked();
        self.navigate_with_history(path, same_route);
        let ctx = *self;
        Timeout::new(0, move || {
            if ctx.remote_nav_gen.try_get_value() == Some(gen) {
                let _ = ctx.suppress_route_sync.try_set(false);
            }
        })
        .forget();
    }

    pub fn local_device_id(&self) -> String {
        self.device_id.get_value()
    }

    pub fn bump_resync_epoch(&self) {
        let _ = self
            .resync_epoch
            .try_update(|epoch| *epoch = epoch.wrapping_add(1));
    }

    pub fn clear_session_state(&self) {
        let _ = self
            .watch_return_start
            .try_update_value(|slot| *slot = None);
        let _ = self.session.try_set(None);
        let _ = self.chrome_hydrated_for.try_set(None);
        let _ = self.auth_loading.try_set(false);
        let _ = self.ws_connected.try_set(false);
        let _ = self.online_users.try_set(Vec::new());
        let _ = self.open_issues_count.try_set(0);
        let _ = self.open_reports_count.try_set(0);
        let _ = self.update_available_tag.try_set(None);
        let _ = self.announcements.try_set(Vec::new());
        let _ = self.notifications.try_set(Vec::new());
        let _ = self.notifications_load.try_set(None);
        let _ = self
            .notification_prefs
            .try_set(NotificationPrefs::default());
        let _ = self.unread_notifications.try_set(0);
        let _ = self.unread_chat_count.try_set(0);
        let _ = self.quick_connect_open.try_set(false);
        let _ = self.announcement_modal_open.try_set(false);
        let _ = self.notif_popover_open.try_set(false);
        let _ = self.workspace_state.try_set(UserWorkspaceState::default());
        let _ = self.discuss_draft.try_set(None);
        let _ = self.music_share.try_set(None);
        let _ = self.synced_drafts.try_set(HashMap::new());
        let _ = self.connected_devices.try_set(Vec::new());
        let _ = self.last_remote_sync_label.try_set(None);
        let _ = self.continuity_resume.try_set(None);
        let _ = self.continuity_dismissed.try_update_value(HashSet::clear);
        // Signing out leaves nothing of this user's searches or threads on a shared device.
        if let Some(Some((user_id, _))) = self.local_workspace.try_update_value(Option::take) {
            remove_storage(&local_workspace_storage_key(&user_id));
        }
        self.clear_toasts();
        let _ = self
            .ws_outbound_queue
            .try_with_value(|q| q.borrow_mut().clear());
        let _ = self.pending_sync.try_with_value(|q| q.borrow_mut().clear());
        crate::player::clear_pending_player_prefs_sync();
        if let Some(music_ui) = self.music_ui.try_get_value().flatten() {
            music_ui.teardown();
        } else {
            crate::music::bridge::clear_music_storage_keys();
        }
    }

    pub(crate) fn set_music_ui(&self, music_ui: Option<music::MusicUiContext>) {
        let _ = self.music_ui.try_set_value(music_ui);
    }

    /// Stores a fresh session. Signing in as somebody else in another tab changes the account of
    /// this tab too: everything of the previous user is dropped first, unsent.
    pub(crate) fn replace_session(&self, session: SessionResponse) {
        let current_id = self
            .session
            .try_with_untracked(|s| s.as_ref().map(|s| s.user.id.clone()))
            .flatten();
        if current_id.is_some_and(|id| id != session.user.id) {
            if let Some(music_ui) = self.music_ui.try_get_value().flatten() {
                music_ui.teardown_without_saving();
            }
            self.clear_session_state();
        }
        let _ = self.session.try_set(Some(session));
    }

    pub fn handle_session_expired(&self) {
        if self.session.try_get_untracked().flatten().is_none() {
            return;
        }
        if self.route.try_get_untracked() == Some(Route::Login) {
            self.clear_session_state();
            return;
        }

        let current = self
            .path
            .try_get_untracked()
            .unwrap_or_else(|| "/".to_string());
        let safe_target = api::safe_return_to(&current);
        let login_url = if safe_target == "/" {
            "/login".to_string()
        } else {
            format!(
                "/login?returnTo={}",
                api::encode_uri_component(&safe_target)
            )
        };

        let _ = self.session_expired_notice.try_set(Some(
            "Your session ended. Please sign in again.".to_string(),
        ));
        self.clear_session_state();
        api::replace_url(&login_url);
        let _ = self.path.try_set(login_url);
        let _ = self.route.try_set(Route::Login);
    }

    pub fn refresh_session(&self) {
        let ctx = *self;
        spawn_local(async move {
            match api::api_get::<SessionResponse>("/api/hub/auth/me").await {
                Ok(sess) => ctx.replace_session(sess),
                Err(err) if err.status == 401 => {
                    ctx.handle_session_expired();
                }
                Err(_) => {}
            }
            let _ = ctx.auth_loading.try_set(false);
        });
    }

    pub fn toggle_theme(&self) {
        let next = if self.theme.get_untracked() == "light" {
            "dark".to_string()
        } else {
            "light".to_string()
        };
        apply_theme_to_dom(&next);
        save_storage(THEME_STORAGE_KEY, &next);
        self.theme.set(next.clone());

        if self.session.get_untracked().is_some() {
            let mut patch = self.new_workspace_patch();
            patch.theme = Some(next);
            self.push_workspace_patch(patch);
        }
    }

    pub fn is_light(&self) -> bool {
        self.theme.get() == "light"
    }

    pub fn toggle_text_size(&self) {
        let next = if self.text_size.get_untracked() == "large" {
            "normal".to_string()
        } else {
            "large".to_string()
        };
        apply_text_size_to_dom(&next);
        save_storage(TEXT_SIZE_STORAGE_KEY, &next);
        self.text_size.set(next.clone());

        if self.session.get_untracked().is_some() {
            let mut patch = self.new_workspace_patch();
            patch.text_size = Some(next);
            self.push_workspace_patch(patch);
        }
    }

    pub fn is_large_text(&self) -> bool {
        self.text_size.get() == "large"
    }

    pub fn new_workspace_patch(&self) -> UpdateWorkspaceStateRequest {
        UpdateWorkspaceStateRequest {
            device_id: self.local_device_id(),
            device_label: self.device_label.get_untracked(),
            form_factor: self.device_form_factor.get_untracked(),
            ..Default::default()
        }
    }

    /// Publish a workspace change. The first change of a burst is sent at once; changes made
    /// while it settles (the new page's own redirect or restore, in the same tick) are merged
    /// and sent as one patch on the next tick.
    ///
    /// While a navigation from another device is being applied, nothing is published: those
    /// changes are echoes of the other device's own state.
    pub fn push_workspace_patch(&self, patch: UpdateWorkspaceStateRequest) {
        if self.session.get_untracked().is_none() {
            return;
        }
        self.record_local_workspace(&patch);
        if self.suppress_route_sync.get_untracked() {
            return;
        }
        let flush = self
            .pending_sync
            .try_with_value(|q| q.borrow_mut().record_workspace_patch(patch));
        if flush == Some(WorkspaceFlush::Now) {
            // The server applies one socket's patches in order. Without the socket, the whole
            // burst goes out as one HTTP request at its end, so two requests of one burst can
            // never be applied out of order.
            if self.ws_connected.get_untracked() {
                self.flush_workspace_patches();
            }
            let ctx = *self;
            Timeout::new(0, move || {
                let _ = ctx
                    .pending_sync
                    .try_with_value(|q| q.borrow_mut().end_burst());
                ctx.flush_workspace_patches();
            })
            .forget();
        }
    }

    fn flush_workspace_patches(&self) {
        if self.session.try_with_untracked(Option::is_some) != Some(true) {
            return;
        }
        let Some(patch) = self
            .pending_sync
            .try_with_value(|q| q.borrow_mut().take_unsent_workspace())
            .flatten()
        else {
            return;
        };
        if self.ws_connected.get_untracked() {
            self.send_ws(WsClientEvent::SyncWorkspace { patch });
        } else {
            let ctx = *self;
            let sent_seq = patch.client_seq;
            spawn_local(async move {
                if let Ok(state) =
                    api::api_put::<_, UserWorkspaceState>("/api/hub/sync/state", &patch).await
                {
                    let _ = ctx
                        .pending_sync
                        .try_with_value(|q| q.borrow_mut().ack_workspace_http(&state, sent_seq));
                    let _ = ctx.workspace_state.try_set(state);
                }
            });
        }
    }

    /// Keep this device's own snapshot of what it last showed, for page restores while the
    /// mirror is off.
    fn record_local_workspace(&self, patch: &UpdateWorkspaceStateRequest) {
        let Some(user_id) = self
            .session
            .with_untracked(|s| s.as_ref().map(|s| s.user.id.clone()))
        else {
            return;
        };
        let encoded = self.with_local_workspace(&user_id, |state| {
            apply_patch_to_local_workspace(state, patch);
            serde_json::to_string(state).ok()
        });
        if let Some(Some(json)) = encoded {
            save_storage(&local_workspace_storage_key(&user_id), &json);
        }
    }

    fn with_local_workspace<R>(
        &self,
        user_id: &str,
        f: impl FnOnce(&mut UserWorkspaceState) -> R,
    ) -> Option<R> {
        self.local_workspace
            .try_update_value(|slot| {
                if slot.as_ref().is_none_or(|(owner, _)| owner != user_id) {
                    let loaded = read_storage(&local_workspace_storage_key(user_id))
                        .and_then(|raw| serde_json::from_str::<UserWorkspaceState>(&raw).ok())
                        .unwrap_or_default();
                    *slot = Some((user_id.to_string(), loaded));
                }
                slot.as_mut().map(|(_, state)| f(state))
            })
            .flatten()
    }

    /// The workspace a page restores when it mounts: the shared account state while this
    /// device follows the others, otherwise this device's own last search, channel and filters.
    pub fn hydration_workspace_state(&self) -> UserWorkspaceState {
        if self.follow_live_devices.get_untracked() {
            return self.workspace_state.get_untracked();
        }
        self.session
            .with_untracked(|s| s.as_ref().map(|s| s.user.id.clone()))
            .and_then(|user_id| self.with_local_workspace(&user_id, |state| state.clone()))
            .unwrap_or_default()
    }

    /// Show the "Continue from …" offer unless the user dismissed this device's offers.
    pub(crate) fn offer_continuity(&self, path: String, summary: String, device_label: String) {
        if self
            .continuity_dismissed
            .with_value(|dismissed| dismissed.contains(&device_label))
        {
            return;
        }
        let next = Some((path, summary, device_label));
        if self.continuity_resume.with_untracked(|cur| cur != &next) {
            self.continuity_resume.set(next);
        }
    }

    /// Hide the continuity offer and stop offering that device's pages in this tab.
    pub fn dismiss_continuity_resume(&self) {
        if let Some((_, _, device_label)) = self.continuity_resume.get_untracked() {
            self.continuity_dismissed.update_value(|dismissed| {
                dismissed.insert(device_label);
            });
            self.continuity_resume.set(None);
        }
    }

    pub fn push_draft(&self, scope: &str, payload_json: String) {
        if payload_json.trim().is_empty() {
            self.clear_draft(scope);
            return;
        }
        let device_id = self.local_device_id();
        let device_label = self.device_label.get_untracked();
        let scope_owned = scope.to_string();

        self.synced_drafts.update(|map| {
            let next_rev = map
                .get(&scope_owned)
                .map(|d| d.revision.saturating_add(1))
                .unwrap_or(1);
            map.insert(
                scope_owned.clone(),
                SyncedDraft {
                    scope: scope_owned.clone(),
                    payload_json: payload_json.clone(),
                    updated_by_device_id: device_id.clone(),
                    updated_by_device_label: device_label.clone(),
                    revision: next_rev,
                    updated_at: js_sys::Date::new_0()
                        .to_iso_string()
                        .as_string()
                        .unwrap_or_default(),
                },
            );
        });

        if self.session.get_untracked().is_none() {
            return;
        }

        let _ = self.pending_sync.try_with_value(|q| {
            q.borrow_mut().record_draft_upsert(
                scope_owned.clone(),
                payload_json.clone(),
                device_id.clone(),
                device_label.clone(),
            )
        });

        if self.ws_connected.get_untracked() {
            self.send_ws(WsClientEvent::SyncDraft {
                scope: scope_owned,
                payload_json,
                device_id,
                device_label,
            });
        } else {
            let ctx = *self;
            let sent_scope = scope_owned.clone();
            let sent_payload = payload_json.clone();
            let req = UpsertDraftRequest {
                scope: scope_owned,
                payload_json,
                device_id,
                device_label,
            };
            spawn_local(async move {
                if api::api_put::<_, serde_json::Value>("/api/hub/sync/drafts", &req)
                    .await
                    .is_ok()
                {
                    let _ = ctx.pending_sync.try_with_value(|q| {
                        q.borrow_mut()
                            .ack_draft_upsert_http(&sent_scope, &sent_payload)
                    });
                }
            });
        }
    }

    pub fn clear_draft(&self, scope: &str) {
        let scope_owned = scope.to_string();
        self.synced_drafts.update(|map| {
            map.remove(&scope_owned);
        });

        if self.session.get_untracked().is_none() {
            return;
        }

        let device_id = self.local_device_id();
        let device_label = self.device_label.get_untracked();
        let _ = self.pending_sync.try_with_value(|q| {
            q.borrow_mut().record_draft_clear(
                scope_owned.clone(),
                device_id.clone(),
                device_label.clone(),
            )
        });

        if self.ws_connected.get_untracked() {
            self.send_ws(WsClientEvent::ClearDraft {
                scope: scope_owned,
                device_id,
                device_label,
            });
        } else {
            let ctx = *self;
            let sent_scope = scope_owned.clone();
            let url = format!(
                "/api/hub/sync/drafts/{}?device_id={}&device_label={}",
                api::encode_uri_component(&scope_owned),
                api::encode_uri_component(&device_id),
                api::encode_uri_component(&device_label),
            );
            spawn_local(async move {
                if api::api_delete::<serde_json::Value>(&url).await.is_ok() {
                    let _ = ctx
                        .pending_sync
                        .try_with_value(|q| q.borrow_mut().ack_draft_clear_http(&sent_scope));
                }
            });
        }
    }

    pub(crate) fn pending_sync_events(&self) -> Vec<WsClientEvent> {
        self.pending_sync
            .try_with_value(|q| q.borrow().events_to_replay())
            .unwrap_or_default()
    }

    pub(crate) fn has_pending_player_prefs(&self) -> bool {
        self.pending_sync
            .try_with_value(|q| q.borrow().has_pending_player_prefs())
            .unwrap_or(false)
    }

    pub(crate) fn ack_workspace_synced(
        &self,
        state: &UserWorkspaceState,
        origin_device_id: &str,
        origin_client_seq: Option<u64>,
    ) {
        let local_id = self.local_device_id();
        let _ = self.pending_sync.try_with_value(|q| {
            q.borrow_mut().ack_workspace_synced(
                state,
                origin_device_id,
                &local_id,
                origin_client_seq,
            )
        });
    }

    pub(crate) fn ack_draft_synced(&self, draft: &SyncedDraft) {
        let local_id = self.local_device_id();
        let _ = self
            .pending_sync
            .try_with_value(|q| q.borrow_mut().ack_draft_synced(draft, &local_id));
    }

    pub(crate) fn ack_draft_cleared(&self, scope: &str, origin_device_id: &str) {
        let local_id = self.local_device_id();
        let _ = self.pending_sync.try_with_value(|q| {
            q.borrow_mut()
                .ack_draft_cleared(scope, origin_device_id, &local_id)
        });
    }

    pub(crate) fn ws_out_seq(&self) -> RwSignal<u64> {
        self.ws_out_seq
    }

    pub(crate) fn take_ws_outbound(&self) -> Vec<WsClientEvent> {
        self.ws_outbound_queue
            .try_with_value(|q| q.borrow_mut().drain(..).collect())
            .unwrap_or_default()
    }

    pub fn get_synced_draft(&self, scope: &str) -> Option<SyncedDraft> {
        self.synced_drafts.with(|m| m.get(scope).cloned())
    }

    /// Turn "Live device mirror" on or off for this device only.
    pub fn set_follow_live_devices(&self, enabled: bool) {
        save_storage(
            FOLLOW_LIVE_DEVICES_STORAGE_KEY,
            if enabled { "true" } else { "false" },
        );
        if self.follow_live_devices.get_untracked() != enabled {
            self.follow_live_devices.set(enabled);
        }
    }

    pub(crate) fn apply_synced_preferences(&self, theme: &str, text_size: &str) {
        if (theme == "light" || theme == "dark") && self.theme.get_untracked() != theme {
            apply_theme_to_dom(theme);
            save_storage(THEME_STORAGE_KEY, theme);
            self.theme.set(theme.to_string());
        }
        if (text_size == "normal" || text_size == "large")
            && self.text_size.get_untracked() != text_size
        {
            apply_text_size_to_dom(text_size);
            save_storage(TEXT_SIZE_STORAGE_KEY, text_size);
            self.text_size.set(text_size.to_string());
        }
    }

    pub(crate) fn apply_sync_snapshot(&self, snap: SyncSnapshotResponse) {
        let state = snap.state;
        let has_drafts = !snap.drafts.is_empty();

        let mut draft_map = HashMap::with_capacity(snap.drafts.len());
        for draft in snap.drafts {
            draft_map.insert(draft.scope.clone(), draft);
        }
        let existing_local = self.synced_drafts.get_untracked();
        let (pending_theme, pending_text_size) = self
            .pending_sync
            .try_with_value(|q| {
                let guard = q.borrow();
                guard.overlay_draft_map(&mut draft_map, &existing_local);
                (guard.has_pending_theme(), guard.has_pending_text_size())
            })
            .unwrap_or((false, false));

        // Every reconnect delivers a snapshot; only notify readers when something changed.
        if existing_local != draft_map {
            self.synced_drafts.set(draft_map);
        }
        if self
            .connected_devices
            .with_untracked(|cur| cur != &snap.devices)
        {
            self.connected_devices.set(snap.devices);
        }

        if state.revision > 0 {
            let local_id = self.local_device_id();
            let has_local_theme = read_storage(THEME_STORAGE_KEY).is_some();
            let should_apply_synced_theme = !pending_theme
                && (state.theme == "light" || state.theme == "dark")
                && (has_local_theme
                    || state.theme == "light"
                    || (!state.last_device_id.is_empty() && state.last_device_id != local_id));
            if should_apply_synced_theme {
                save_storage(THEME_STORAGE_KEY, &state.theme);
                if self.theme.get_untracked() != state.theme {
                    apply_theme_to_dom(&state.theme);
                    self.theme.set(state.theme.clone());
                }
            }
            if !pending_text_size && (state.text_size == "normal" || state.text_size == "large") {
                save_storage(TEXT_SIZE_STORAGE_KEY, &state.text_size);
                if self.text_size.get_untracked() != state.text_size {
                    apply_text_size_to_dom(&state.text_size);
                    self.text_size.set(state.text_size.clone());
                }
            }

            let current_path = self.path.get_untracked();
            if !state.last_device_id.is_empty()
                && state.last_device_id != local_id
                && !state.last_path.is_empty()
                && state.last_path != "/"
                && !state.last_path.starts_with("/login")
                && current_path == "/"
            {
                let base_summary = if state.last_activity_summary.trim().is_empty() {
                    Route::from_path(&state.last_path).title().to_string()
                } else {
                    state.last_activity_summary.clone()
                };
                let summary = if has_drafts {
                    format!("{base_summary} · saved draft ready")
                } else {
                    base_summary
                };
                let device = if state.last_device_label.trim().is_empty() {
                    "another device".to_string()
                } else {
                    state.last_device_label.clone()
                };
                self.offer_continuity(state.last_path.clone(), summary, device);
            }
        }

        if self.workspace_state.with_untracked(|cur| cur != &state) {
            self.workspace_state.set(state);
        }
    }

    pub fn show_toast(&self, tone: &str, message: impl Into<String>) {
        self.show_toast_inner(
            tone,
            message.into(),
            None,
            None,
            None,
            default_toast_duration_ms(tone),
        );
    }

    pub fn show_toast_with_action(
        &self,
        tone: &str,
        message: impl Into<String>,
        action_label: impl Into<String>,
        on_action: Callback<()>,
        duration_ms: u32,
    ) {
        self.show_toast_inner(
            tone,
            message.into(),
            Some(action_label.into()),
            Some(on_action),
            None,
            duration_ms,
        );
    }

    /// Shows an actionable toast whose `on_expire` callback fires only if the toast leaves the
    /// screen without its action button being invoked (respecting FIFO delay and hover/focus pause).
    pub fn show_toast_with_action_and_expire(
        &self,
        tone: &str,
        message: impl Into<String>,
        action_label: impl Into<String>,
        on_action: Callback<()>,
        on_expire: Callback<()>,
        duration_ms: u32,
    ) {
        self.show_toast_inner(
            tone,
            message.into(),
            Some(action_label.into()),
            Some(on_action),
            Some(on_expire),
            duration_ms,
        );
    }

    fn cancel_toast_timer(&self, reset_hover: bool) {
        let old_timeout = self
            .toast_timer
            .try_with_value(|slot| {
                let mut state = slot.borrow_mut();
                state.started_at_ms = None;
                state.remaining_ms = 0;
                if reset_hover {
                    state.paused_hover = false;
                }
                state.paused_focus = false;
                state.timeout.take()
            })
            .flatten();
        drop(old_timeout);
    }

    fn arm_toast_timer(&self, duration_ms: u32) {
        let already_paused = self
            .toast_timer
            .try_with_value(|slot| {
                let mut state = slot.borrow_mut();
                if state.is_paused() {
                    state.started_at_ms = None;
                    state.remaining_ms = duration_ms.max(TOAST_RESUME_MIN_MS);
                    true
                } else {
                    false
                }
            })
            .unwrap_or(false);
        if already_paused {
            return;
        }
        // Force Rust 2021 to capture the full `AssertUnwindSafe` wrapper so `gloo-timers` 0.4's
        // unwind-safety bound stays satisfied under unwind builds.
        let ctx = AssertUnwindSafe(*self);
        let timeout = Timeout::new(duration_ms, move || {
            let _ = &ctx;
            ctx.0.dismiss_toast();
        });
        let now_ms = js_sys::Date::now();
        let old_timeout = self
            .toast_timer
            .try_with_value(|slot| {
                let mut state = slot.borrow_mut();
                state.started_at_ms = Some(now_ms);
                state.remaining_ms = duration_ms;
                state.timeout.replace(timeout)
            })
            .flatten();
        drop(old_timeout);
    }

    fn clear_toasts(&self) {
        self.cancel_toast_timer(true);
        let prev_active = self.toast.try_get_untracked().flatten();
        let queued = self
            .toast_queue
            .try_update(ToastQueueState::drain_all)
            .unwrap_or_default();
        let _ = self.toast.try_set(None);
        if let Some(item) = prev_active {
            if let Some(cb) = item.on_expire {
                let _ = cb.try_run(());
            }
        }
        for item in queued {
            if let Some(cb) = item.on_expire {
                let _ = cb.try_run(());
            }
        }
    }

    pub fn dismiss_toast(&self) {
        self.dismiss_toast_inner(true);
    }

    /// Dismisses the active toast because the user triggered its action callback (skips `on_expire`).
    pub fn dismiss_toast_after_action(&self) {
        self.dismiss_toast_inner(false);
    }

    fn dismiss_toast_inner(&self, fire_expire: bool) {
        let prev_active = self.toast.try_get_untracked().flatten();
        let next = self
            .toast_queue
            .try_update(ToastQueueState::pop_next)
            .flatten();
        self.cancel_toast_timer(true);
        match next {
            Some(entry) => {
                if self.toast.try_set(Some(entry.item)).is_none() {
                    self.arm_toast_timer(entry.duration_ms);
                }
            }
            None => {
                let _ = self.toast.try_set(None);
            }
        }
        if fire_expire {
            if let Some(item) = prev_active {
                if let Some(cb) = item.on_expire {
                    let _ = cb.try_run(());
                }
            }
        }
    }

    pub fn set_toast_hover_paused(&self, paused: bool) {
        self.set_toast_pause_flag(true, paused);
    }

    pub fn set_toast_focus_paused(&self, paused: bool) {
        self.set_toast_pause_flag(false, paused);
    }

    fn set_toast_pause_flag(&self, is_hover: bool, paused: bool) {
        if paused {
            let now_ms = js_sys::Date::now();
            let old_timeout = self
                .toast_timer
                .try_with_value(|slot| {
                    let mut state = slot.borrow_mut();
                    let was_paused = state.is_paused();
                    if is_hover {
                        state.paused_hover = true;
                    } else {
                        state.paused_focus = true;
                    }
                    if was_paused || state.timeout.is_none() {
                        return None;
                    }
                    let elapsed_ms = state.started_at_ms.map_or(0, |started| {
                        (now_ms - started).clamp(0.0, f64::from(u32::MAX)) as u32
                    });
                    state.remaining_ms = state
                        .remaining_ms
                        .saturating_sub(elapsed_ms)
                        .max(TOAST_RESUME_MIN_MS);
                    state.started_at_ms = None;
                    state.timeout.take()
                })
                .flatten();
            drop(old_timeout);
            return;
        }

        let has_active_toast = self
            .toast
            .try_with_untracked(Option::is_some)
            .unwrap_or(false);
        let remaining = self
            .toast_timer
            .try_with_value(|slot| {
                let mut state = slot.borrow_mut();
                if is_hover {
                    state.paused_hover = false;
                } else {
                    state.paused_focus = false;
                }
                if !has_active_toast || state.is_paused() || state.timeout.is_some() {
                    None
                } else {
                    Some(state.remaining_ms.max(TOAST_RESUME_MIN_MS))
                }
            })
            .flatten();
        if !has_active_toast {
            self.cancel_toast_timer(true);
        } else if let Some(ms) = remaining {
            self.arm_toast_timer(ms);
        }
    }

    fn show_toast_inner(
        &self,
        tone: &str,
        message: String,
        action_label: Option<String>,
        on_action: Option<Callback<()>>,
        on_expire: Option<Callback<()>>,
        duration_ms: u32,
    ) {
        // Avoid flashing a raw 401 error toast over the friendly session-ended banner on /login.
        if tone == "bad"
            && self.route.try_get_untracked() == Some(Route::Login)
            && self
                .session_expired_notice
                .try_with_untracked(Option::is_some)
                .unwrap_or(false)
        {
            return;
        }
        let incoming = QueuedToast {
            item: ToastItem {
                tone: tone.to_string(),
                message,
                action_label,
                on_action,
                on_expire,
            },
            duration_ms,
        };
        let Some(active) = self.toast.try_get_untracked() else {
            return;
        };
        let Some((immediate, evicted)) = self
            .toast_queue
            .try_update(|queue| queue.enqueue(active.as_ref(), incoming))
        else {
            return;
        };
        if let Some(next) = immediate {
            if self.toast.try_set(Some(next.item)).is_none() {
                self.arm_toast_timer(next.duration_ms);
            }
        }
        for item in evicted {
            if let Some(cb) = item.on_expire {
                let _ = cb.try_run(());
            }
        }
    }

    pub fn send_ws(&self, event: WsClientEvent) {
        let _ = self
            .ws_outbound_queue
            .try_with_value(|q| q.borrow_mut().push_back(event));
        let seq = self.ws_out_seq.get_untracked().wrapping_add(1);
        self.ws_out_seq.set(seq);
    }

    pub fn open_watch(&self, item_id: &str) {
        if mchub_models::is_safe_media_id(item_id) {
            self.navigate(&format!("/watch/{item_id}"));
        }
    }

    pub fn open_discuss_with_media(&self, item: &MediaItem) {
        let subtitle = item
            .subtitle
            .clone()
            .or_else(|| item.current_program.clone())
            .or_else(|| item.series_name.clone());
        let media_ref = MediaRef {
            item_id: Some(item.id.clone()),
            title: item.title.clone(),
            kind: item.kind,
            subtitle,
            year: item.year,
            tmdb_id: None,
        };
        self.open_discuss_with_media_ref(media_ref);
    }

    pub fn open_discuss_with_media_ref(&self, media_ref: MediaRef) {
        self.open_discuss_with_media_ref_and_body(media_ref, None);
    }

    pub fn open_discuss_with_media_ref_and_body(
        &self,
        media_ref: MediaRef,
        prefill_body: Option<String>,
    ) {
        let channel = media_ref.kind.default_channel().to_string();
        let draft = PendingDiscussDraft {
            channel: channel.clone(),
            media_ref,
            prefill_body,
        };
        if draft.media_ref.kind == MediaKind::Music {
            self.music_share.set(Some(draft));
            return;
        }
        self.discuss_draft.set(Some(draft));
        self.navigate(&format!("/discuss?channel={channel}"));
    }

    pub fn open_issue_for_title(
        &self,
        kind: MediaKind,
        item_id: Option<String>,
        title: String,
        detail: Option<String>,
    ) {
        self.issue_draft.set(Some(PendingIssueDraft {
            media_kind: kind,
            media_item_id: item_id,
            media_title: title,
            media_detail: detail,
            platform: None,
            from_native_player: false,
            diagnostics: None,
            return_position_secs: None,
        }));
        self.navigate("/issues?new=1");
    }

    pub fn open_issue_with_media(&self, item: &MediaItem) {
        let media_detail = match (item.season_number, item.episode_number) {
            (Some(s), Some(e)) => Some(format!("S{s:02}E{e:02}")),
            _ => item
                .channel_number
                .as_deref()
                .map(|ch| format!("Channel {ch}"))
                .or_else(|| item.subtitle.clone()),
        };
        self.open_issue_for_title(
            item.kind,
            Some(item.id.clone()),
            item.title.clone(),
            media_detail,
        );
    }

    pub fn check_server_build_skew(&self) {
        let ctx = *self;
        spawn_local(async move {
            let Ok(cfg) = api::api_get::<PublicConfig>("/api/hub/config").await else {
                return;
            };
            let next_build = cfg
                .build_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(build_id) = next_build {
                match ctx.boot_build_id.try_get_untracked().flatten() {
                    None => {
                        let _ = ctx.boot_build_id.try_set(Some(build_id.to_string()));
                    }
                    Some(initial) => {
                        let web_id = WEB_BUILD_ID.trim();
                        if !web_id.is_empty() && build_id != web_id && build_id != initial {
                            let ver = cfg
                                .version
                                .clone()
                                .filter(|v| !v.trim().is_empty())
                                .unwrap_or_else(|| build_id.to_string());
                            let prev = ctx.server_updated_version.try_get_untracked().flatten();
                            if prev.as_deref() != Some(ver.as_str()) {
                                let _ = ctx.server_update_dismissed.try_set(false);
                            }
                            let _ = ctx.server_updated_version.try_set(Some(ver));
                            if ctx
                                .toast
                                .try_with_untracked(|t| {
                                    t.as_ref()
                                        .is_some_and(|item| item.message == "Back online.")
                                })
                                .unwrap_or(false)
                            {
                                ctx.dismiss_toast();
                            }
                        }
                    }
                }
            }
            let _ = ctx.config.try_set(Some(cfg));
        });
    }

    pub fn hydrate_hub_chrome(&self) {
        self.hydrate_hub_chrome_inner(true);
    }

    pub fn resync_hub_chrome(&self) {
        self.check_server_build_skew();
        self.hydrate_hub_chrome_inner(false);
    }

    fn hydrate_hub_chrome_inner(&self, is_initial_boot: bool) {
        let Some(started_uid) = self
            .session
            .try_with_untracked(|s| s.as_ref().map(|x| x.user.id.clone()))
            .flatten()
        else {
            return;
        };
        let boot_uid = if is_initial_boot {
            let already_hydrated = self
                .chrome_hydrated_for
                .try_with_untracked(|id| id.as_deref() == Some(started_uid.as_str()))
                .unwrap_or(false);
            if already_hydrated {
                return;
            }
            let _ = self.chrome_hydrated_for.try_set(Some(started_uid.clone()));
            Some(started_uid.clone())
        } else {
            None
        };
        let ctx = *self;
        spawn_local(async move {
            let is_same_user = || {
                ctx.session
                    .try_with_untracked(|s| s.as_ref().is_some_and(|x| x.user.id == started_uid))
                    .unwrap_or(false)
            };
            let is_same_admin = || {
                ctx.session
                    .try_with_untracked(|s| {
                        s.as_ref()
                            .is_some_and(|x| x.user.id == started_uid && x.user.is_admin)
                    })
                    .unwrap_or(false)
            };
            let (ann_res, notif_res, chan_res, iss_res, sync_res) = futures::future::join5(
                api::api_get::<AnnouncementsResponse>("/api/hub/announcements"),
                api::api_get::<NotificationsResponse>("/api/hub/notifications?limit=30"),
                api::api_get::<ChannelsResponse>("/api/hub/chat/channels"),
                api::api_get::<IssueListResponse>("/api/hub/issues?limit=1"),
                api::api_get::<SyncSnapshotResponse>("/api/hub/sync"),
            )
            .await;

            if !is_same_user() {
                return;
            }
            let any_ok = ann_res.is_ok()
                || notif_res.is_ok()
                || chan_res.is_ok()
                || iss_res.is_ok()
                || sync_res.is_ok();
            ctx.apply_notifications(notif_res);
            if let Some(uid) = boot_uid {
                if !any_ok {
                    let _ = ctx.chrome_hydrated_for.try_update(|slot| {
                        if slot.as_deref() == Some(uid.as_str()) {
                            *slot = None;
                        }
                    });
                    return;
                }
            }
            if let Ok(ann) = ann_res {
                ctx.apply_announcements(ann.announcements);
            }
            if let Ok(chans) = chan_res {
                let total_unread: i64 = chans.channels.iter().map(|c| c.unread_count.max(0)).sum();
                let _ = ctx.unread_chat_count.try_set(total_unread);
                if (!is_initial_boot
                    || ctx
                        .online_users
                        .try_get_untracked()
                        .is_some_and(|u| u.is_empty()))
                    && !chans.online.is_empty()
                {
                    let _ = ctx.online_users.try_set(chans.online);
                }
            }
            if let Ok(list) = iss_res {
                let _ = ctx
                    .open_issues_count
                    .try_set(list.counts.open + list.counts.investigating);
            }
            if let Ok(snap) = sync_res {
                ctx.apply_sync_snapshot(snap);
            }
            if is_same_admin() {
                if let Ok(rep) = api::api_get::<AdminReportsResponse>(
                    "/api/hub/admin/reports?status=open&limit=1",
                )
                .await
                {
                    if is_same_admin() {
                        let _ = ctx.open_reports_count.try_set(rep.open_count);
                    }
                }
                let is_demo = ctx
                    .config
                    .try_get_untracked()
                    .flatten()
                    .is_some_and(|c| c.demo_mode);
                if !is_demo && is_same_admin() {
                    if let Ok(upd) =
                        api::api_get::<UpdateStatusResponse>("/api/hub/admin/updates").await
                    {
                        if is_same_admin() {
                            let tag = if upd.mode != UpdateMode::Demo && upd.update_available {
                                upd.available.map(|r| r.tag)
                            } else {
                                None
                            };
                            let _ = ctx.update_available_tag.try_set(tag);
                        }
                    }
                }
            }
        });
    }

    pub fn finish_account_deleted(&self) {
        let _ = self.session_expired_notice.try_set(None);
        let _ = self.account_deleted_notice.try_set(Some(
            "Your McHub data has been deleted. Your media account stays — sign in again anytime to start fresh."
                .to_string(),
        ));
        self.clear_session_state();
        api::replace_url("/login");
        let _ = self.path.try_set("/login".to_string());
        let _ = self.route.try_set(Route::Login);
    }

    pub fn logout(&self) {
        let ctx = *self;
        // Send the final YouTube progress beacon while the session cookie is still valid.
        if let Some(tube_ui) = crate::tube::tube_ctx() {
            tube_ui.flush_progress_before_logout();
        }
        if let Some(music_ui) = self.music_ui.try_get_value().flatten() {
            music_ui.teardown();
        }
        spawn_local(async move {
            account::unsubscribe_current_browser_push().await;
            if let Err(err) = api::api_post_empty::<serde_json::Value>("/api/hub/auth/logout").await
            {
                if session_survives_logout_error(err.status) {
                    ctx.show_toast(
                        "bad",
                        format!("Couldn't sign out, you're still signed in. {}", err.message),
                    );
                    return;
                }
            }
            ctx.session_expired_notice.set(None);
            ctx.account_deleted_notice.set(None);
            ctx.clear_session_state();
            ctx.navigate("/login");
            ctx.show_toast("ok", "Signed out.");
        });
    }
}

/// Whether a failed sign-out leaves the session cookie working. A 401 means the session was
/// already gone, and a 2xx with an unreadable body still signed out.
fn session_survives_logout_error(status: u16) -> bool {
    status != 401 && !(200..300).contains(&status)
}

pub fn app() -> AppContext {
    expect_context::<AppContext>()
}

pub(crate) fn read_storage(key: &str) -> Option<String> {
    web_sys::window()?
        .local_storage()
        .ok()
        .flatten()?
        .get_item(key)
        .ok()
        .flatten()
}

pub(crate) fn save_storage(key: &str, value: &str) {
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = storage.set_item(key, value);
    }
}

/// Tells the other open tabs of this browser that somebody has just signed in.
pub(crate) fn announce_sign_in() {
    save_storage(SIGNED_IN_AT_STORAGE_KEY, &js_sys::Date::now().to_string());
}

pub(crate) fn remove_storage(key: &str) {
    if let Some(storage) = web_sys::window().and_then(|w| w.local_storage().ok().flatten()) {
        let _ = storage.remove_item(key);
    }
}

pub(crate) fn apply_theme_to_dom(theme: &str) {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let normalized = if theme == "light" { "light" } else { "dark" };
    if let Some(root) = doc.document_element() {
        let _ = root.set_attribute("data-theme", normalized);
        let _ = root.set_attribute("class", if normalized == "dark" { "dark" } else { "" });
    }
    let color = if normalized == "light" {
        "#f4f6fa"
    } else {
        "#07090e"
    };
    for selector in [
        "meta[name='theme-color'][media*='dark']",
        "meta[name='theme-color'][media*='light']",
        "meta[name='theme-color']:not([media])",
    ] {
        if let Ok(Some(meta)) = doc.query_selector(selector) {
            let _ = meta.set_attribute("content", color);
        }
    }
}

pub(crate) fn apply_text_size_to_dom(size: &str) {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let normalized = if size == "large" { "large" } else { "normal" };
    if let Some(root) = doc.document_element() {
        let _ = root.set_attribute("data-text-size", normalized);
    }
}

fn load_or_create_device_id() -> String {
    if let Some(existing) = read_storage(DEVICE_ID_STORAGE_KEY) {
        if mchub_models::is_safe_device_id(&existing) {
            return existing;
        }
    }
    let ts = (js_sys::Date::now() as u64) & 0xFFFF_FFFF_FFFF;
    let rand_a = (js_sys::Math::random() * 4_294_967_295.0) as u32;
    let rand_b = (js_sys::Math::random() * 4_294_967_295.0) as u32;
    let generated = format!("dev-{ts:012x}{rand_a:08x}{rand_b:08x}");
    save_storage(DEVICE_ID_STORAGE_KEY, &generated);
    generated
}

fn default_system_theme() -> String {
    let prefers_light = web_sys::window()
        .and_then(|w| {
            w.match_media("(prefers-color-scheme: light)")
                .ok()
                .flatten()
        })
        .is_some_and(|mql| mql.matches());
    if prefers_light {
        "light".to_string()
    } else {
        "dark".to_string()
    }
}

#[component]
pub fn App() -> impl IntoView {
    let initial_theme = read_storage(THEME_STORAGE_KEY)
        .filter(|v| v == "light" || v == "dark")
        .unwrap_or_else(default_system_theme);
    apply_theme_to_dom(&initial_theme);

    let initial_text_size = read_storage(TEXT_SIZE_STORAGE_KEY)
        .filter(|v| v == "normal" || v == "large")
        .unwrap_or_else(|| "normal".to_string());
    apply_text_size_to_dom(&initial_text_size);

    let initial_sidebar = read_storage(SIDEBAR_STORAGE_KEY)
        .map(|v| v != "false")
        .unwrap_or(true);

    let initial_device_id = load_or_create_device_id();
    let (initial_form_factor, initial_device_label) = api::detect_device_profile();

    let initial_path = format!("{}{}", api::current_pathname(), api::current_search());
    let initial_route = Route::from_path(&initial_path);
    let initial_watch_back = initial_route.is_immersive() && read_watch_back_from_history();

    let ctx = AppContext {
        route: RwSignal::new(initial_route),
        path: RwSignal::new(initial_path),
        config: RwSignal::new(None),
        session: RwSignal::new(None),
        auth_loading: RwSignal::new(true),
        theme: RwSignal::new(initial_theme),
        text_size: RwSignal::new(initial_text_size),
        sidebar_expanded: RwSignal::new(initial_sidebar),
        ws_connected: RwSignal::new(false),
        resync_epoch: RwSignal::new(0),
        music_ui: StoredValue::new(None),
        session_expired_notice: RwSignal::new(None),
        account_deleted_notice: RwSignal::new(None),
        ws_event: RwSignal::new(None),
        online_users: RwSignal::new(Vec::new()),
        open_issues_count: RwSignal::new(0),
        open_reports_count: RwSignal::new(0),
        update_available_tag: RwSignal::new(None),
        server_updated_version: RwSignal::new(None),
        server_update_dismissed: RwSignal::new(false),
        boot_build_id: RwSignal::new(None),
        chrome_hydrated_for: RwSignal::new(None),
        announcements: RwSignal::new(Vec::new()),
        notifications: RwSignal::new(Vec::new()),
        notifications_load: RwSignal::new(None),
        notification_prefs: RwSignal::new(NotificationPrefs::default()),
        unread_notifications: RwSignal::new(0),
        unread_chat_count: RwSignal::new(0),
        quick_connect_open: RwSignal::new(false),
        announcement_modal_open: RwSignal::new(false),
        notif_popover_open: RwSignal::new(false),
        discuss_draft: RwSignal::new(None),
        music_share: RwSignal::new(None),
        issue_draft: RwSignal::new(None),
        toast: RwSignal::new(None),
        device_id: StoredValue::new(initial_device_id),
        device_label: RwSignal::new(initial_device_label),
        device_form_factor: RwSignal::new(initial_form_factor),
        workspace_state: RwSignal::new(UserWorkspaceState::default()),
        synced_drafts: RwSignal::new(HashMap::new()),
        connected_devices: RwSignal::new(Vec::new()),
        follow_live_devices: RwSignal::new(
            read_storage(FOLLOW_LIVE_DEVICES_STORAGE_KEY).as_deref() == Some("true"),
        ),
        last_remote_sync_label: RwSignal::new(None),
        continuity_resume: RwSignal::new(None),
        continuity_dismissed: StoredValue::new(HashSet::new()),
        local_workspace: StoredValue::new(None),
        remote_nav_gen: StoredValue::new(0),
        nav_is_remote: RwSignal::new(false),
        can_history_back_from_watch: RwSignal::new(initial_watch_back),
        watch_return_start: StoredValue::new(None),
        suppress_route_sync: RwSignal::new(false),
        toast_queue: RwSignal::new(ToastQueueState::default()),
        toast_timer: StoredValue::new_local(RefCell::new(ToastTimerState::default())),
        ws_out_seq: RwSignal::new(0),
        ws_outbound_queue: StoredValue::new_local(RefCell::new(VecDeque::new())),
        // Random per-tab start so tabs sharing a device id never ack each other's patches;
        // below 2^48 so the numbers stay exact in JavaScript too.
        pending_sync: StoredValue::new_local(RefCell::new(PendingSyncQueue::with_seq_start(
            (js_sys::Math::random() * 281_474_976_710_656.0) as u64,
        ))),
    };

    provide_context(ctx);
    api::set_unauthorized_handler(move || {
        ctx.handle_session_expired();
    });
    on_cleanup(move || {
        ctx.cancel_toast_timer(true);
        api::clear_unauthorized_handler();
    });

    // Persist sidebar expansion preference.
    Effect::new(move |_| {
        let expanded = ctx.sidebar_expanded.get();
        save_storage(SIDEBAR_STORAGE_KEY, if expanded { "true" } else { "false" });
    });

    // Keep `document.title` synchronized with auth status and active route.
    Effect::new(move |_| {
        let has_session = ctx.session.with(Option::is_some);
        let is_authenticated = if has_session {
            Some(true)
        } else if ctx.auth_loading.get() {
            None
        } else {
            Some(false)
        };
        let title = page_title_for_route_kind(is_authenticated, ctx.route.get());
        if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
            doc.set_title(title);
        }
    });

    // Sync client-side router with browser Back / Forward navigation.
    let popstate_listener = StoredValue::new_local(None::<EventListener>);
    if let Some(window) = web_sys::window() {
        let listener = EventListener::new(&window, "popstate", move |_| {
            let prev_path = ctx.path.get_untracked();
            let landed = format!("{}{}", api::current_pathname(), api::current_search());
            let next_path = ctx.resolve_watch_return(landed);
            let next_route = Route::from_path(&next_path);
            ctx.can_history_back_from_watch
                .set(next_route.is_immersive() && read_watch_back_from_history());
            ctx.nav_is_remote.set(false);
            let prev_route = ctx.route.get_untracked();
            ctx.path.set(next_path.clone());
            if route_change_remounts_page(prev_route, next_route) {
                ctx.route.set(next_route);
            }
            ctx.clear_continuity_resume_for(&next_path);
            ctx.sync_route(&prev_path, &next_path, next_route);
        });
        popstate_listener.set_value(Some(listener));
        on_cleanup(move || popstate_listener.set_value(None));
    }

    // Tabs share the session cookie. A sign-in elsewhere may have changed the account.
    let sign_in_listener = StoredValue::new_local(None::<EventListener>);
    if let Some(window) = web_sys::window() {
        let listener = EventListener::new(&window, "storage", move |ev| {
            let is_sign_in = js_sys::Reflect::get(ev, &JsValue::from_str("key"))
                .is_ok_and(|key| key == SIGNED_IN_AT_STORAGE_KEY);
            if is_sign_in && ctx.session.with_untracked(Option::is_some) {
                ctx.refresh_session();
            }
        });
        sign_in_listener.set_value(Some(listener));
        on_cleanup(move || sign_in_listener.set_value(None));
    }

    startup::begin(ctx);

    view! { <shell::AppShell /> }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records `patch` as a lone change (sent at once, then its burst ends); returns its seq.
    fn record_and_flush(q: &mut PendingSyncQueue, patch: UpdateWorkspaceStateRequest) -> u64 {
        assert_eq!(q.record_workspace_patch(patch), WorkspaceFlush::Now);
        let seq = q
            .take_unsent_workspace()
            .and_then(|p| p.client_seq)
            .expect("flushed patch carries a client_seq");
        q.end_burst();
        assert!(
            q.take_unsent_workspace().is_none(),
            "nothing left for the burst end"
        );
        seq
    }

    fn laptop_patch() -> UpdateWorkspaceStateRequest {
        UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            ..Default::default()
        }
    }

    #[test]
    fn pending_sync_queue_sends_first_change_at_once_and_coalesces_the_rest_of_its_burst() {
        let mut q = PendingSyncQueue::with_seq_start(1000);

        // A route change opens a burst and goes out before the new page renders.
        assert_eq!(
            q.record_workspace_patch(UpdateWorkspaceStateRequest {
                last_path: Some("/library".to_string()),
                ..laptop_patch()
            }),
            WorkspaceFlush::Now
        );
        let first = q
            .take_unsent_workspace()
            .expect("first change sent at once");
        assert_eq!(first.last_path.as_deref(), Some("/library"));
        assert_eq!(first.client_seq, Some(1001), "callers never choose the seq");

        // The new page's redirect and a preference change in the same tick wait for the end.
        assert_eq!(
            q.record_workspace_patch(UpdateWorkspaceStateRequest {
                last_path: Some("/library/movies".to_string()),
                ..laptop_patch()
            }),
            WorkspaceFlush::AtBurstEnd
        );
        assert_eq!(
            q.record_workspace_patch(UpdateWorkspaceStateRequest {
                theme: Some("dark".to_string()),
                client_seq: Some(7),
                ..laptop_patch()
            }),
            WorkspaceFlush::AtBurstEnd
        );
        assert!(
            q.has_pending_theme(),
            "unsent changes still shield local prefs"
        );
        match q.events_to_replay().as_slice() {
            [WsClientEvent::SyncWorkspace { patch }] => {
                assert_eq!(
                    patch.last_path.as_deref(),
                    Some("/library"),
                    "a reconnect replays only what was sent; the rest goes out at the burst end"
                );
            }
            other => panic!("unexpected replay: {other:?}"),
        }

        q.end_burst();
        let rest = q
            .take_unsent_workspace()
            .expect("one patch for the rest of the burst");
        assert_eq!(rest.last_path.as_deref(), Some("/library/movies"));
        assert_eq!(rest.theme.as_deref(), Some("dark"));
        assert_eq!(rest.client_seq, Some(1002));
        assert!(q.take_unsent_workspace().is_none());
        assert!(q.has_pending_theme(), "sent but unacknowledged");

        // The next change after the burst ended opens a new one.
        assert_eq!(
            q.record_workspace_patch(UpdateWorkspaceStateRequest {
                last_path: Some("/requests".to_string()),
                ..laptop_patch()
            }),
            WorkspaceFlush::Now
        );
    }

    #[test]
    fn pending_sync_queue_acks_by_client_seq_when_server_normalizes_values() {
        let mut q = PendingSyncQueue::with_seq_start(40);
        let seq = record_and_flush(
            &mut q,
            UpdateWorkspaceStateRequest {
                home_search_query: Some("  dune   part two ".to_string()),
                last_activity_summary: Some(format!("Searching “{}”", "x".repeat(300))),
                ..laptop_patch()
            },
        );
        // The server trims and clamps, so the fields never compare equal.
        let normalized = UserWorkspaceState {
            home_search_query: "dune part two".to_string(),
            last_activity_summary: "Searching".to_string(),
            ..Default::default()
        };
        q.ack_workspace_synced(&normalized, "dev-1", "dev-1", None);
        assert_eq!(q.events_to_replay().len(), 1, "field fallback cannot match");

        // Another tab on the same device (same device id, other seq range) is not our ack.
        q.ack_workspace_synced(&normalized, "dev-1", "dev-1", Some(seq + 5_000));
        assert_eq!(q.events_to_replay().len(), 1);

        q.ack_workspace_synced(&normalized, "dev-1", "dev-1", Some(seq));
        assert!(
            q.events_to_replay().is_empty(),
            "the seq echo acknowledges it"
        );
    }

    #[test]
    fn pending_sync_queue_replays_merged_patch_and_waits_for_newest_echo() {
        let mut q = PendingSyncQueue::with_seq_start(0);
        let older = record_and_flush(
            &mut q,
            UpdateWorkspaceStateRequest {
                theme: Some("light".to_string()),
                ..laptop_patch()
            },
        );
        let newer = record_and_flush(
            &mut q,
            UpdateWorkspaceStateRequest {
                last_path: Some("/requests".to_string()),
                ..laptop_patch()
            },
        );
        assert!(newer > older);

        let replay = q.events_to_replay();
        assert_eq!(replay.len(), 1);
        match &replay[0] {
            WsClientEvent::SyncWorkspace { patch } => {
                assert_eq!(patch.theme.as_deref(), Some("light"));
                assert_eq!(patch.last_path.as_deref(), Some("/requests"));
                assert_eq!(patch.client_seq, Some(newer));
            }
            other => panic!("expected SyncWorkspace, got {other:?}"),
        }

        let state = UserWorkspaceState::default();
        q.ack_workspace_synced(&state, "dev-1", "dev-1", Some(older));
        assert_eq!(q.events_to_replay().len(), 1, "older echo is only partial");
        q.ack_workspace_http(&state, Some(newer));
        assert!(q.events_to_replay().is_empty());
        assert!(!q.has_pending_theme());
    }

    #[test]
    fn local_workspace_snapshot_keeps_only_this_devices_page_state() {
        let mut local = UserWorkspaceState {
            home_search_query: "alien".to_string(),
            discuss_channel: "movies".to_string(),
            discuss_thread_id: Some("t-1".to_string()),
            issues_sort: "votes".to_string(),
            ..Default::default()
        };
        apply_patch_to_local_workspace(
            &mut local,
            &UpdateWorkspaceStateRequest {
                last_path: Some("/discuss?channel=tv".to_string()),
                discuss_channel: Some("tv".to_string()),
                discuss_thread_id: Some(None),
                issues_mine_only: Some(true),
                theme: Some("light".to_string()),
                ..laptop_patch()
            },
        );
        assert_eq!(local.last_path, "/discuss?channel=tv");
        assert_eq!(local.discuss_channel, "tv");
        assert_eq!(local.discuss_thread_id, None, "an explicit clear is kept");
        assert!(local.issues_mine_only);
        assert_eq!(local.home_search_query, "alien", "untouched fields stay");
        assert_eq!(local.issues_sort, "votes");
        assert_eq!(
            local.theme,
            UserWorkspaceState::default().theme,
            "account preferences are not part of the snapshot"
        );
    }

    #[test]
    fn route_change_remounts_only_pages_that_read_the_url_once() {
        assert!(route_change_remounts_page(Route::Home, Route::Library));
        assert!(route_change_remounts_page(Route::Library, Route::Requests));
        assert!(!route_change_remounts_page(Route::Library, Route::Library));
        assert!(!route_change_remounts_page(
            Route::Requests,
            Route::Requests
        ));
        for route in [
            Route::Home,
            Route::Discuss,
            Route::Issues,
            Route::Epg,
            Route::Guide,
            Route::Watch,
        ] {
            assert!(
                route_change_remounts_page(route, route),
                "{route:?} reads its URL at mount, so it is rebuilt"
            );
        }
    }

    #[test]
    fn youtube_paths_route_to_tube_without_claiming_jellyfin_watch() {
        // YouTube-shaped URLs open the native YouTube frontend.
        assert_eq!(Route::from_path("/watch?v=dQw4w9WgXcQ"), Route::Tube);
        assert_eq!(Route::from_path("/watch?v=dQw4w9WgXcQ&t=42"), Route::Tube);
        assert_eq!(Route::from_path("/@john.doe"), Route::Tube);
        assert_eq!(Route::from_path("/@john.doe/videos"), Route::Tube);
        assert_eq!(Route::from_path("/shorts/dQw4w9WgXcQ"), Route::Tube);
        assert_eq!(Route::from_path("/feed/subscriptions"), Route::Tube);
        assert_eq!(Route::from_path("/feed/channels"), Route::Tube);
        assert_eq!(Route::from_path("/youtube"), Route::Tube);
        assert_eq!(Route::from_path("/youtube/channels"), Route::Tube);
        assert_eq!(Route::from_path("/youtube/subscriptions"), Route::Tube);
        assert_eq!(Route::from_path("/youtube/settings"), Route::Tube);
        assert_eq!(
            Route::from_path("/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw"),
            Route::Tube
        );
        assert_eq!(
            Route::from_path("/playlist?list=PL590L5WQmH8dsxxjXuVgJ6"),
            Route::Tube
        );
        assert_eq!(Route::from_path("/results?search_query=rust"), Route::Tube);

        // Jellyfin's native player keeps `/watch/{item_id}` (with or without query).
        assert_eq!(Route::from_path("/watch/movie-42"), Route::Watch);
        assert_eq!(Route::from_path("/watch/movie-42?t=120"), Route::Watch);
        assert_eq!(Route::from_path("/watch"), Route::Watch);
        assert_eq!(Route::from_path("/watch?t=10"), Route::Watch);

        // Unrelated routes are untouched.
        assert_eq!(Route::from_path("/library"), Route::Library);
        assert_eq!(Route::from_path("/@"), Route::Home);

        assert_eq!(Route::Tube.title(), "YouTube");
        assert_eq!(Route::Tube.short_title(), "YouTube");
        assert!(!Route::Tube.is_immersive());
        assert_eq!(
            page_title_for_route(Some(true), "/watch?v=dQw4w9WgXcQ"),
            "YouTube — McHub"
        );
        assert_eq!(
            page_title_for_route(Some(true), "/youtube/channels"),
            "YouTube — McHub"
        );
        assert_eq!(
            page_title_for_route(Some(false), "/feed/subscriptions"),
            "Sign in — McHub"
        );
    }

    #[test]
    fn tube_sub_navigation_never_remounts_the_tube_page() {
        assert!(Route::Tube.keeps_page_on_path_change());
        assert!(!route_change_remounts_page(Route::Tube, Route::Tube));
        assert!(route_change_remounts_page(Route::Home, Route::Tube));
        assert!(route_change_remounts_page(Route::Tube, Route::Watch));
    }

    #[test]
    fn tube_route_sync_drops_start_offset_and_skips_same_video_updates() {
        assert_eq!(
            canonical_sync_path("/watch?v=dQw4w9WgXcQ&t=42", Route::Tube),
            "/youtube/watch?v=dQw4w9WgXcQ"
        );
        // Paths without an offset are published verbatim.
        assert_eq!(
            canonical_sync_path("/feed/subscriptions", Route::Tube),
            "/feed/subscriptions"
        );
        assert_eq!(
            canonical_sync_path("/youtube/channels", Route::Tube),
            "/youtube/channels"
        );
        assert_eq!(
            canonical_sync_path("/watch?v=dQw4w9WgXcQ", Route::Tube),
            "/watch?v=dQw4w9WgXcQ"
        );

        assert!(should_sync_route_change(
            "/feed/subscriptions",
            "/watch?v=dQw4w9WgXcQ",
            Route::Tube
        ));
        assert!(!should_sync_route_change(
            "/watch?v=dQw4w9WgXcQ",
            "/watch?v=dQw4w9WgXcQ&t=90",
            Route::Tube
        ));
        assert!(should_sync_route_change(
            "/watch?v=dQw4w9WgXcQ",
            "/watch?v=9bZkp7q19f0",
            Route::Tube
        ));
    }

    #[test]
    fn watch_return_path_prefers_the_reported_position() {
        assert_eq!(watch_return_path("abc", Some(754)), "/watch/abc?t=754");
        assert_eq!(watch_return_path("abc", Some(0)), "/watch/abc?start=resume");
        assert_eq!(watch_return_path("abc", None), "/watch/abc?start=resume");
    }

    #[test]
    fn pending_sync_queue_merges_workspace_patches_and_acks_on_match() {
        let mut q = PendingSyncQueue::default();

        let mut p1 = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            ..Default::default()
        };
        p1.theme = Some("light".to_string());
        record_and_flush(&mut q, p1);

        let mut p2 = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            ..Default::default()
        };
        p2.last_path = Some("/discuss?channel=movies".to_string());
        record_and_flush(&mut q, p2);

        let replay = q.events_to_replay();
        assert_eq!(replay.len(), 1);
        match &replay[0] {
            WsClientEvent::SyncWorkspace { patch } => {
                assert_eq!(patch.theme.as_deref(), Some("light"));
                assert_eq!(patch.last_path.as_deref(), Some("/discuss?channel=movies"));
            }
            other => panic!("expected SyncWorkspace, got {other:?}"),
        }

        // Partial echo (older state) must NOT clear the queue.
        let stale = UserWorkspaceState {
            theme: "light".to_string(),
            last_path: "/".to_string(),
            ..Default::default()
        };
        q.ack_workspace_synced(&stale, "dev-1", "dev-1", None);
        assert_eq!(q.events_to_replay().len(), 1);

        // Echo from another device must NOT clear our pending patch.
        let mut remote = stale.clone();
        remote.last_path = "/discuss?channel=movies".to_string();
        q.ack_workspace_synced(&remote, "dev-other", "dev-1", None);
        assert_eq!(q.events_to_replay().len(), 1);

        // Matching echo from our own device clears the pending patch.
        q.ack_workspace_synced(&remote, "dev-1", "dev-1", None);
        assert!(q.events_to_replay().is_empty());
    }

    #[test]
    fn pending_sync_queue_preserves_and_replays_drafts_across_snapshot() {
        let mut q = PendingSyncQueue::default();
        q.record_draft_upsert(
            "chat:tv".to_string(),
            r#"{"body":"unsent half-open text"}"#.to_string(),
            "dev-1".to_string(),
            "Phone".to_string(),
        );
        q.record_draft_clear(
            "chat:movies".to_string(),
            "dev-1".to_string(),
            "Phone".to_string(),
        );

        // Older server snapshot tries to restore stale drafts; overlay protects local edits.
        let mut server_map = HashMap::new();
        server_map.insert(
            "chat:tv".to_string(),
            SyncedDraft {
                scope: "chat:tv".to_string(),
                payload_json: r#"{"body":"old text"}"#.to_string(),
                updated_by_device_id: "dev-1".to_string(),
                updated_by_device_label: "Phone".to_string(),
                revision: 2,
                updated_at: "2026-12-09T00:00:00Z".to_string(),
            },
        );
        server_map.insert(
            "chat:movies".to_string(),
            SyncedDraft {
                scope: "chat:movies".to_string(),
                payload_json: r#"{"body":"should stay cleared"}"#.to_string(),
                updated_by_device_id: "dev-1".to_string(),
                updated_by_device_label: "Phone".to_string(),
                revision: 1,
                updated_at: "2026-12-09T00:00:00Z".to_string(),
            },
        );
        let mut local_map = HashMap::new();
        local_map.insert(
            "chat:tv".to_string(),
            SyncedDraft {
                scope: "chat:tv".to_string(),
                payload_json: r#"{"body":"unsent half-open text"}"#.to_string(),
                updated_by_device_id: "dev-1".to_string(),
                updated_by_device_label: "Phone".to_string(),
                revision: 3,
                updated_at: "2026-12-09T00:01:00Z".to_string(),
            },
        );
        q.overlay_draft_map(&mut server_map, &local_map);
        assert_eq!(
            server_map["chat:tv"].payload_json,
            r#"{"body":"unsent half-open text"}"#
        );
        assert!(!server_map.contains_key("chat:movies"));

        // Replay produces both operations in deterministic order.
        let replay = q.events_to_replay();
        assert_eq!(replay.len(), 2);

        // Ack draft upsert & clear.
        q.ack_draft_synced(&local_map["chat:tv"], "dev-1");
        q.ack_draft_cleared("chat:movies", "dev-1", "dev-1");
        assert!(q.events_to_replay().is_empty());
    }

    fn make_toast(tone: &str, message: &str) -> QueuedToast {
        QueuedToast {
            item: ToastItem {
                tone: tone.to_string(),
                message: message.to_string(),
                action_label: None,
                on_action: None,
                on_expire: None,
            },
            duration_ms: default_toast_duration_ms(tone),
        }
    }

    #[test]
    fn sign_out_is_only_claimed_when_the_session_is_gone() {
        for status in [0, 403, 500, 502] {
            assert!(session_survives_logout_error(status), "{status}");
        }
        for status in [200, 401] {
            assert!(!session_survives_logout_error(status), "{status}");
        }
    }

    #[test]
    fn toast_queue_preserves_fifo_dedups_consecutive_and_caps_capacity() {
        let mut queue = ToastQueueState::default();

        let (first, _) = queue.enqueue(None, make_toast("ok", "Saved"));
        let first = first.expect("first toast displays immediately");
        assert_eq!(first.duration_ms, TOAST_DURATION_MS);
        let active = first.item;

        // Consecutive duplicate matching the active toast is dropped.
        assert!(queue
            .enqueue(Some(&active), make_toast("ok", "Saved"))
            .0
            .is_none());

        // Same text with a different tone is distinct and queued with error duration.
        assert!(queue
            .enqueue(Some(&active), make_toast("bad", "Saved"))
            .0
            .is_none());
        // Consecutive duplicate matching the tail of the queue is dropped.
        assert!(queue
            .enqueue(Some(&active), make_toast("bad", "Saved"))
            .0
            .is_none());
        // Non-consecutive repeat is allowed.
        assert!(queue
            .enqueue(Some(&active), make_toast("ok", "Saved"))
            .0
            .is_none());

        let next_a = queue.pop_next().expect("second toast");
        assert_eq!(next_a.item.tone, "bad");
        assert_eq!(next_a.item.message, "Saved");
        assert_eq!(next_a.duration_ms, TOAST_ERROR_DURATION_MS);

        let next_b = queue.pop_next().expect("third toast");
        assert_eq!(next_b.item.tone, "ok");
        assert_eq!(next_b.item.message, "Saved");
        assert!(queue.pop_next().is_none());

        // Overflow drops the oldest queued waiting item while keeping MAX_QUEUED_TOASTS entries.
        for idx in 1..=(MAX_QUEUED_TOASTS + 2) {
            assert!(queue
                .enqueue(Some(&active), make_toast("ok", &format!("msg-{idx}")))
                .0
                .is_none());
        }
        // Duplicate at the tail of a full queue does not evict the oldest entry.
        assert!(queue
            .enqueue(
                Some(&active),
                make_toast("ok", &format!("msg-{}", MAX_QUEUED_TOASTS + 2)),
            )
            .0
            .is_none());

        let drained: Vec<String> = std::iter::from_fn(|| queue.pop_next())
            .map(|entry| entry.item.message)
            .collect();
        assert_eq!(drained, vec!["msg-3", "msg-4", "msg-5", "msg-6", "msg-7"]);
    }

    #[test]
    fn page_title_for_route_maps_auth_state_and_known_paths() {
        assert_eq!(page_title_for_route(Some(false), "/"), "Sign in — McHub");
        assert_eq!(
            page_title_for_route(Some(false), "/issues"),
            "Sign in — McHub"
        );
        assert_eq!(page_title_for_route(None, "/"), "McHub");
        assert_eq!(page_title_for_route(None, "/login"), "Sign in — McHub");
        assert_eq!(page_title_for_route(Some(true), "/"), "Home — McHub");
        assert_eq!(
            page_title_for_route(Some(true), "/requests"),
            "Requests — McHub"
        );
        assert_eq!(
            page_title_for_route(Some(true), "/requests/movie/42"),
            "Requests — McHub"
        );
        assert_eq!(
            page_title_for_route(Some(true), "/seerr"),
            "Requests — McHub"
        );
        assert_eq!(
            page_title_for_route(Some(true), "/seerr/movie/42"),
            "Requests — McHub"
        );
        assert!(!Route::Requests.is_full_bleed());
        assert_eq!(
            page_title_for_route(Some(true), "/discuss?channel=tv"),
            "Chat — McHub"
        );
        assert_eq!(
            page_title_for_route(Some(true), "/issues"),
            "Help & Fixes — McHub"
        );
        assert_eq!(
            page_title_for_route(Some(true), "/guide"),
            "TV & App Setup — McHub"
        );
        assert_eq!(
            page_title_for_route(Some(true), "/watch/demo-movie-1"),
            "Watch — McHub"
        );
        assert_eq!(page_title_for_route(Some(true), "/unknown"), "Home — McHub");
    }

    #[test]
    fn merge_workspace_patch_handles_double_option_clears_and_preservation() {
        let mut base = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            issues_detail_id: Some(Some("issue-42".to_string())),
            discuss_thread_id: Some(Some("thread-99".to_string())),
            ..Default::default()
        };

        // `None` (absent in patch) preserves earlier `Some(Some(id))` values.
        let preserve_patch = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            theme: Some("light".to_string()),
            ..Default::default()
        };
        merge_workspace_patch(&mut base, preserve_patch);
        assert_eq!(base.issues_detail_id, Some(Some("issue-42".to_string())));
        assert_eq!(base.discuss_thread_id, Some(Some("thread-99".to_string())));
        assert_eq!(base.theme.as_deref(), Some("light"));

        // `Some(None)` explicitly clears an earlier queued `Some(Some(id))`.
        let clear_patch = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            issues_detail_id: Some(None),
            discuss_thread_id: Some(None),
            ..Default::default()
        };
        merge_workspace_patch(&mut base, clear_patch);
        assert_eq!(base.issues_detail_id, Some(None));
        assert_eq!(base.discuss_thread_id, Some(None));

        // Subsequent `None` preserves the queued explicit `Some(None)` clear.
        let follow_up = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            text_size: Some("large".to_string()),
            ..Default::default()
        };
        merge_workspace_patch(&mut base, follow_up);
        assert_eq!(base.issues_detail_id, Some(None));
        assert_eq!(base.discuss_thread_id, Some(None));
        assert_eq!(base.text_size.as_deref(), Some("large"));
    }

    #[test]
    fn pending_sync_queue_acks_server_healed_issue_and_thread_patches_without_dropping_explicit_clears(
    ) {
        // 1. Deleted issue healed by server clears pending patch via WS ack.
        let mut q = PendingSyncQueue::default();
        let issue_patch = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            issues_detail_id: Some(Some("deleted-issue".to_string())),
            last_path: Some("/issues?id=deleted-issue".to_string()),
            last_activity_summary: Some("Help & Fixes · Viewing report".to_string()),
            ..Default::default()
        };
        record_and_flush(&mut q, issue_patch);

        // Must NOT ack if summary changed while issue ID is still present (non-healed mismatch).
        let unhealed = UserWorkspaceState {
            issues_detail_id: Some("deleted-issue".to_string()),
            last_path: "/issues?id=deleted-issue".to_string(),
            last_activity_summary: "Help & Fixes".to_string(),
            ..Default::default()
        };
        q.ack_workspace_synced(&unhealed, "dev-1", "dev-1", None);
        assert_eq!(q.events_to_replay().len(), 1);

        // Server-healed echo clears the pending patch.
        let healed_issue = UserWorkspaceState {
            issues_detail_id: None,
            last_path: "/issues".to_string(),
            last_activity_summary: "Help & Fixes".to_string(),
            ..Default::default()
        };
        q.ack_workspace_synced(&healed_issue, "dev-1", "dev-1", None);
        assert!(q.events_to_replay().is_empty());

        // 2. Deleted chat thread healed by server clears pending patch via HTTP ack.
        let thread_patch = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            discuss_channel: Some("tv".to_string()),
            discuss_thread_id: Some(Some("deleted-thread".to_string())),
            last_path: Some("/discuss?channel=tv&thread=deleted-thread".to_string()),
            ..Default::default()
        };
        record_and_flush(&mut q, thread_patch);

        let healed_thread = UserWorkspaceState {
            discuss_channel: "tv".to_string(),
            discuss_thread_id: None,
            last_path: "/discuss?channel=tv".to_string(),
            ..Default::default()
        };
        q.ack_workspace_http(&healed_thread, None);
        assert!(q.events_to_replay().is_empty());

        // 3. Explicit `Some(None)` clears must NOT be acked while server still reports `Some(id)`.
        let clear_issue_patch = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            issues_detail_id: Some(None),
            last_path: Some("/issues".to_string()),
            ..Default::default()
        };
        record_and_flush(&mut q, clear_issue_patch);

        let still_open_issue = UserWorkspaceState {
            issues_detail_id: Some("live-issue".to_string()),
            last_path: "/issues".to_string(),
            ..Default::default()
        };
        q.ack_workspace_synced(&still_open_issue, "dev-1", "dev-1", None);
        q.ack_workspace_http(&still_open_issue, None);
        assert_eq!(q.events_to_replay().len(), 1);

        let cleared_issue = UserWorkspaceState {
            issues_detail_id: None,
            last_path: "/issues".to_string(),
            ..Default::default()
        };
        q.ack_workspace_synced(&cleared_issue, "dev-1", "dev-1", None);
        assert!(q.events_to_replay().is_empty());

        let clear_thread_patch = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            discuss_thread_id: Some(None),
            last_path: Some("/discuss?channel=tv".to_string()),
            ..Default::default()
        };
        record_and_flush(&mut q, clear_thread_patch);

        let still_open_thread = UserWorkspaceState {
            discuss_thread_id: Some("live-thread".to_string()),
            last_path: "/discuss?channel=tv".to_string(),
            ..Default::default()
        };
        q.ack_workspace_http(&still_open_thread, None);
        assert_eq!(q.events_to_replay().len(), 1);

        let cleared_thread = UserWorkspaceState {
            discuss_thread_id: None,
            last_path: "/discuss?channel=tv".to_string(),
            ..Default::default()
        };
        q.ack_workspace_http(&cleared_thread, None);
        assert!(q.events_to_replay().is_empty());
    }

    #[test]
    fn watch_back_eligibility_never_leaves_app_after_forward_navigation() {
        // Navigating from Home to /watch marks the history entry as eligible for history.back().
        assert!(compute_watch_back_eligible(
            Route::Home,
            Route::Watch,
            false,
            false
        ));
        // Replacing in place across episodes preserves eligibility.
        assert!(compute_watch_back_eligible(
            Route::Watch,
            Route::Watch,
            true,
            true
        ));
        // Replacing in place when opened directly stays ineligible.
        assert!(!compute_watch_back_eligible(
            Route::Watch,
            Route::Watch,
            false,
            true
        ));
        // Forward navigation from directly-opened /watch to /issues is not eligible.
        assert!(!compute_watch_back_eligible(
            Route::Watch,
            Route::Issues,
            false,
            false
        ));
        // Navigating from Login to /watch never goes back to /login.
        assert!(!compute_watch_back_eligible(
            Route::Login,
            Route::Watch,
            false,
            false
        ));
    }

    #[test]
    fn watch_route_sync_canonicalizes_and_skips_same_item_query_updates() {
        assert_eq!(
            canonical_sync_path("/watch/mov-42?t=120&start=resume", Route::Watch),
            "/watch/mov-42"
        );
        assert_eq!(
            canonical_sync_path("/discuss?channel=movies", Route::Discuss),
            "/discuss?channel=movies"
        );

        // Navigating to /watch/mov-42 from Home DOES sync.
        assert!(should_sync_route_change(
            "/",
            "/watch/mov-42?t=15",
            Route::Watch
        ));
        // Updating `?t=` on the same `/watch/mov-42` does NOT re-sync (prevents PATCH storms).
        assert!(!should_sync_route_change(
            "/watch/mov-42?t=15",
            "/watch/mov-42?t=90",
            Route::Watch
        ));
        assert!(!should_sync_route_change(
            "/watch/mov-42",
            "/watch/mov-42?start=resume",
            Route::Watch
        ));
        // Switching to a different episode DOES sync.
        assert!(should_sync_route_change(
            "/watch/ep-1",
            "/watch/ep-2",
            Route::Watch
        ));
        // Login never syncs.
        assert!(!should_sync_route_change("/", "/login", Route::Login));
    }

    #[test]
    fn pending_sync_queue_merges_and_acks_player_prefs() {
        let mut q = PendingSyncQueue::default();
        let p1 = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            last_path: Some("/watch/ep-1".to_string()),
            ..Default::default()
        };
        record_and_flush(&mut q, p1);
        assert!(!q.has_pending_player_prefs());

        let mut prefs = mchub_models::SyncedPlayerPrefs {
            skip_back_secs: 0,
            skip_forward_secs: 999,
            autoplay_next: Some(false),
            ..Default::default()
        };
        prefs.subtitle_appearance.color = mchub_models::SubtitleColor::Yellow;
        let p2 = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            player_prefs: Some(prefs),
            ..Default::default()
        };
        record_and_flush(&mut q, p2);
        assert!(q.has_pending_player_prefs());

        // Stale echo without `player_prefs` must NOT ack the pending patch.
        let stale = UserWorkspaceState {
            last_path: "/watch/ep-1".to_string(),
            player_prefs: None,
            ..Default::default()
        };
        q.ack_workspace_synced(&stale, "dev-1", "dev-1", None);
        assert!(q.has_pending_player_prefs());

        // Echo with server-sanitized `player_prefs` DOES ack the pending patch.
        let acked = UserWorkspaceState {
            last_path: "/watch/ep-1".to_string(),
            player_prefs: Some(prefs.sanitized()),
            ..Default::default()
        };
        q.ack_workspace_synced(&acked, "dev-1", "dev-1", None);
        assert!(!q.has_pending_player_prefs());
        assert!(q.events_to_replay().is_empty());
    }
}
