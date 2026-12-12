//! Root Leptos 0.8 application state (`AppContext`), client-side router, and theme hydration.

pub mod account;
pub mod admin_pulse;
pub mod api;
pub mod components;
pub mod icons;
pub mod modals;
pub mod pages;
pub mod player;
pub mod report_modal;
pub mod sessions;
pub mod shell;

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};

use gloo_events::EventListener;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    AdminReportsResponse, Announcement, AnnouncementsResponse, ChannelsResponse, ConnectedDevice,
    DeviceFormFactor, IssueListResponse, MediaItem, MediaKind, MediaRef, NotificationItem,
    NotificationPrefs, NotificationsResponse, Platform, PublicConfig, SessionResponse,
    SyncSnapshotResponse, SyncedDraft, UpdateWorkspaceStateRequest, UpsertDraftRequest,
    UserSummary, UserWorkspaceState, WsClientEvent, WsServerEvent,
};
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::spawn_local;

const THEME_STORAGE_KEY: &str = "mchub_theme";
const TEXT_SIZE_STORAGE_KEY: &str = "mchub_text_size";
const DEVICE_ID_STORAGE_KEY: &str = "mchub_device_id";
const SIDEBAR_STORAGE_KEY: &str = "mchub_sidebar";
const TOAST_DURATION_MS: u32 = 4_500;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Route {
    Home,
    Seerr,
    Discuss,
    Issues,
    Guide,
    Login,
    /// Native player at `/watch/{item_id}` (item id is read from `AppContext::path`).
    Watch,
}

impl Route {
    pub fn from_path(raw: &str) -> Self {
        let pathname = raw.split('?').next().unwrap_or("/");
        let trimmed = pathname.trim_end_matches('/');
        match trimmed {
            "/seerr" => Route::Seerr,
            "/discuss" => Route::Discuss,
            "/issues" => Route::Issues,
            "/guide" => Route::Guide,
            "/login" => Route::Login,
            "/watch" => Route::Watch,
            p if p.starts_with("/seerr/") => Route::Seerr,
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
            Route::Seerr => "Requests",
            Route::Discuss => "Chat",
            Route::Issues => "Help & Fixes",
            Route::Guide => "TV & App Setup",
            Route::Login => "Sign in",
            Route::Watch => "Watching",
        }
    }

    pub fn short_title(self) -> &'static str {
        match self {
            Route::Home => "Home",
            Route::Seerr => "Requests",
            Route::Discuss => "Chat",
            Route::Issues => "Help",
            Route::Guide => "TV Setup",
            Route::Login => "Sign in",
            Route::Watch => "Watch",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Route::Home => "Continue watching, library search, and live TV",
            Route::Seerr => "Ask for movies and TV shows",
            Route::Discuss => "Show talk and community channels",
            Route::Issues => "Report playback problems and track fixes",
            Route::Guide => "Connect your TV, phone, or computer",
            Route::Login => "Sign in with your media account",
            Route::Watch => "Play movies, shows, and live TV in McHub",
        }
    }

    pub fn is_full_bleed(self) -> bool {
        matches!(self, Route::Seerr | Route::Discuss | Route::Watch)
    }

    /// Routes that cover the whole viewport (no sidebar, header, or mobile nav).
    pub fn is_immersive(self) -> bool {
        matches!(self, Route::Watch)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingDiscussDraft {
    pub channel: String,
    pub media_ref: MediaRef,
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
/// reported item id. The entry right behind it is that item's player.
const REPORT_FROM_WATCH_STATE: &str = "mchub:report-from-watch:";

fn report_from_watch_state(item_id: &str) -> String {
    format!("{REPORT_FROM_WATCH_STATE}{item_id}")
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

/// Tracks unacknowledged local workspace patches and draft edits so writes sent into a
/// half-open or disconnected socket are preserved across `SyncSnapshot` and replayed on reconnect.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct PendingSyncQueue {
    workspace_patch: Option<UpdateWorkspaceStateRequest>,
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
}

fn workspace_state_matches_patch(
    state: &UserWorkspaceState,
    patch: &UpdateWorkspaceStateRequest,
) -> bool {
    patch
        .last_path
        .as_deref()
        .is_none_or(|v| state.last_path == v)
        && patch
            .last_activity_summary
            .as_deref()
            .is_none_or(|v| state.last_activity_summary == v)
        && patch.theme.as_deref().is_none_or(|v| state.theme == v)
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
        && patch
            .discuss_thread_id
            .as_ref()
            .is_none_or(|v| &state.discuss_thread_id == v)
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
        && patch
            .issues_detail_id
            .as_ref()
            .is_none_or(|v| &state.issues_detail_id == v)
        && patch
            .follow_live_devices
            .is_none_or(|v| state.follow_live_devices == v)
}

impl PendingSyncQueue {
    pub(crate) fn record_workspace_patch(&mut self, patch: UpdateWorkspaceStateRequest) {
        match self.workspace_patch.as_mut() {
            Some(existing) => merge_workspace_patch(existing, patch),
            None => self.workspace_patch = Some(patch),
        }
    }

    pub(crate) fn ack_workspace_synced(
        &mut self,
        state: &UserWorkspaceState,
        origin_device_id: &str,
        local_device_id: &str,
    ) {
        if origin_device_id != local_device_id {
            return;
        }
        if self
            .workspace_patch
            .as_ref()
            .is_some_and(|p| workspace_state_matches_patch(state, p))
        {
            self.workspace_patch = None;
        }
    }

    pub(crate) fn ack_workspace_http(&mut self, state: &UserWorkspaceState) {
        if self
            .workspace_patch
            .as_ref()
            .is_some_and(|p| workspace_state_matches_patch(state, p))
        {
            self.workspace_patch = None;
        }
    }

    pub(crate) fn has_pending_theme(&self) -> bool {
        self.workspace_patch
            .as_ref()
            .is_some_and(|p| p.theme.is_some())
    }

    pub(crate) fn has_pending_text_size(&self) -> bool {
        self.workspace_patch
            .as_ref()
            .is_some_and(|p| p.text_size.is_some())
    }

    pub(crate) fn has_pending_follow_live(&self) -> bool {
        self.workspace_patch
            .as_ref()
            .is_some_and(|p| p.follow_live_devices.is_some())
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
    pub session_expired_notice: RwSignal<Option<String>>,
    pub account_deleted_notice: RwSignal<Option<String>>,
    pub ws_event: RwSignal<Option<(u64, WsServerEvent)>>,
    pub online_users: RwSignal<Vec<UserSummary>>,
    pub open_issues_count: RwSignal<i64>,
    pub open_reports_count: RwSignal<i64>,
    pub announcements: RwSignal<Vec<Announcement>>,
    pub notifications: RwSignal<Vec<NotificationItem>>,
    pub notification_prefs: RwSignal<NotificationPrefs>,
    pub unread_notifications: RwSignal<i64>,
    pub unread_chat_count: RwSignal<i64>,
    pub quick_connect_open: RwSignal<bool>,
    pub announcement_modal_open: RwSignal<bool>,
    pub notif_popover_open: RwSignal<bool>,
    pub discuss_draft: RwSignal<Option<PendingDiscussDraft>>,
    pub issue_draft: RwSignal<Option<PendingIssueDraft>>,
    pub toast: RwSignal<Option<ToastItem>>,
    pub device_id: StoredValue<String>,
    pub device_label: RwSignal<String>,
    pub device_form_factor: RwSignal<DeviceFormFactor>,
    pub workspace_state: RwSignal<UserWorkspaceState>,
    pub synced_drafts: RwSignal<HashMap<String, SyncedDraft>>,
    pub connected_devices: RwSignal<Vec<ConnectedDevice>>,
    pub follow_live_devices: RwSignal<bool>,
    pub last_remote_sync_label: RwSignal<Option<String>>,
    pub continuity_resume: RwSignal<Option<(String, String, String)>>,
    /// True when the latest navigation was applied from another device's synced route
    /// (`follow_live_devices`), not from a gesture in this tab. The player must not autoplay then.
    pub nav_is_remote: RwSignal<bool>,
    /// True when the active `/watch` history entry was reached from an in-app non-watch,
    /// non-login route so the player's Back button can safely call `history.back()`.
    pub can_history_back_from_watch: RwSignal<bool>,
    /// Where the player starts when "Back to watching" returns to its own history entry, whose
    /// URL doesn't carry the position: the item id and whole seconds (`None` resumes).
    watch_return_start: StoredValue<Option<(String, Option<u64>)>>,
    suppress_route_sync: RwSignal<bool>,
    toast_seq: RwSignal<u64>,
    ws_out_seq: RwSignal<u64>,
    ws_outbound_queue: StoredValue<RefCell<VecDeque<WsClientEvent>>, LocalStorage>,
    pending_sync: StoredValue<RefCell<PendingSyncQueue>, LocalStorage>,
}

impl AppContext {
    pub fn navigate(&self, path: &str) {
        let normalized = if path.is_empty() { "/" } else { path };
        let prev_route = self.route.get_untracked();
        let next_route = Route::from_path(normalized);
        let watch_back = compute_watch_back_eligible(prev_route, next_route, false, false);
        push_url_with_watch_back(normalized, watch_back);
        self.can_history_back_from_watch.set(watch_back);
        self.watch_return_start.set_value(None);
        self.nav_is_remote
            .set(self.suppress_route_sync.get_untracked());
        self.path.set(normalized.to_string());
        self.route.set(next_route);

        self.clear_continuity_resume_for(normalized);
        self.sync_route(normalized, next_route);
    }

    /// Drop the "continue where you left off" offer once this tab is on that path.
    fn clear_continuity_resume_for(&self, path: &str) {
        if let Some((resume_path, _, _)) = self.continuity_resume.get_untracked() {
            if resume_path == path {
                self.continuity_resume.set(None);
            }
        }
    }

    /// Record the route this tab moved to in the synced workspace state, so following devices
    /// and the continuity offer see where it is. Skipped for moves applied from another device
    /// (`navigate_without_sync`) and for the login page.
    fn sync_route(&self, path: &str, route: Route) {
        if self.session.get_untracked().is_some()
            && !self.suppress_route_sync.get_untracked()
            && route != Route::Login
        {
            let mut patch = self.new_workspace_patch();
            patch.last_path = Some(path.to_string());
            patch.last_activity_summary = Some(route.title().to_string());
            self.push_workspace_patch(patch);
        }
    }

    /// Replace the current history entry instead of pushing a new one (no extra Back step).
    /// The route signal is only written when it changes, so the mounted page stays mounted;
    /// the player uses this for in-place episode, version, and channel changes.
    pub fn replace_path(&self, path: &str) {
        let normalized = if path.is_empty() { "/" } else { path };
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
        self.sync_route(normalized, next_route);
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
            if let Some(history) = web_sys::window().and_then(|w| w.history().ok()) {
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

    /// The path a Back / Forward traversal shows. A pending "Back to watching" start settles
    /// here: the player takes it when the entry it landed on is the reported item's player. If
    /// that entry now shows another item (the player switched items in place while the report
    /// was ahead in history), the reported item opens there instead, at its position. Any other
    /// landing drops it.
    fn resolve_watch_return(&self, landed_path: String) -> String {
        let Some((item_id, position_secs)) = self.watch_return_start.get_value() else {
            return landed_path;
        };
        match crate::pages::watch::watch_item_id(&landed_path) {
            Some(landed) if landed == item_id => landed_path,
            Some(_) => {
                self.watch_return_start.set_value(None);
                let path = watch_return_path(&item_id, position_secs);
                replace_url_with_watch_back(&path, read_watch_back_from_history());
                path
            }
            None => {
                self.watch_return_start.set_value(None);
                landed_path
            }
        }
    }

    /// The start "Back to watching" left for the player opening `item_id`: `Some(secs)` when it
    /// returned to the player's own entry for this item. Clears it either way.
    pub fn take_watch_return_start(&self, item_id: &str) -> Option<Option<u64>> {
        let (id, position_secs) = self
            .watch_return_start
            .try_update_value(|slot| slot.take())
            .flatten()?;
        (id == item_id).then_some(position_secs)
    }

    pub(crate) fn navigate_without_sync(&self, path: &str) {
        self.suppress_route_sync.set(true);
        self.navigate(path);
        self.suppress_route_sync.set(false);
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
        let _ = self.auth_loading.try_set(false);
        let _ = self.ws_connected.try_set(false);
        let _ = self.online_users.try_set(Vec::new());
        let _ = self.open_issues_count.try_set(0);
        let _ = self.open_reports_count.try_set(0);
        let _ = self.announcements.try_set(Vec::new());
        let _ = self.notifications.try_set(Vec::new());
        let _ = self
            .notification_prefs
            .try_set(NotificationPrefs::default());
        let _ = self.unread_notifications.try_set(0);
        let _ = self.unread_chat_count.try_set(0);
        let _ = self.quick_connect_open.try_set(false);
        let _ = self.announcement_modal_open.try_set(false);
        let _ = self.notif_popover_open.try_set(false);
        let _ = self.workspace_state.try_set(UserWorkspaceState::default());
        let _ = self.synced_drafts.try_set(HashMap::new());
        let _ = self.connected_devices.try_set(Vec::new());
        let _ = self.last_remote_sync_label.try_set(None);
        let _ = self.continuity_resume.try_set(None);
        let _ = self
            .ws_outbound_queue
            .try_with_value(|q| q.borrow_mut().clear());
        let _ = self.pending_sync.try_with_value(|q| q.borrow_mut().clear());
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

        let _ = self.toast.try_set(None);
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
                Ok(sess) => {
                    let _ = ctx.session.try_set(Some(sess));
                }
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

    pub fn push_workspace_patch(&self, patch: UpdateWorkspaceStateRequest) {
        if self.session.get_untracked().is_none() {
            return;
        }
        let _ = self
            .pending_sync
            .try_with_value(|q| q.borrow_mut().record_workspace_patch(patch.clone()));
        if self.ws_connected.get_untracked() {
            self.send_ws(WsClientEvent::SyncWorkspace { patch });
        } else {
            let ctx = *self;
            spawn_local(async move {
                if let Ok(state) =
                    api::api_put::<_, UserWorkspaceState>("/api/hub/sync/state", &patch).await
                {
                    let _ = ctx
                        .pending_sync
                        .try_with_value(|q| q.borrow_mut().ack_workspace_http(&state));
                    let _ = ctx.workspace_state.try_set(state);
                }
            });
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

    pub(crate) fn ack_workspace_synced(&self, state: &UserWorkspaceState, origin_device_id: &str) {
        let local_id = self.local_device_id();
        let _ = self.pending_sync.try_with_value(|q| {
            q.borrow_mut()
                .ack_workspace_synced(state, origin_device_id, &local_id)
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

    pub fn set_follow_live_devices(&self, enabled: bool) {
        self.follow_live_devices.set(enabled);
        let mut patch = self.new_workspace_patch();
        patch.follow_live_devices = Some(enabled);
        self.push_workspace_patch(patch);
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
        let (pending_theme, pending_text_size, pending_follow) = self
            .pending_sync
            .try_with_value(|q| {
                let guard = q.borrow();
                guard.overlay_draft_map(&mut draft_map, &existing_local);
                (
                    guard.has_pending_theme(),
                    guard.has_pending_text_size(),
                    guard.has_pending_follow_live(),
                )
            })
            .unwrap_or((false, false, false));

        self.synced_drafts.set(draft_map);
        self.connected_devices.set(snap.devices);
        if !pending_follow {
            self.follow_live_devices.set(state.follow_live_devices);
        }

        if state.revision > 0 {
            if !pending_theme && (state.theme == "light" || state.theme == "dark") {
                apply_theme_to_dom(&state.theme);
                save_storage(THEME_STORAGE_KEY, &state.theme);
                self.theme.set(state.theme.clone());
            }
            if !pending_text_size && (state.text_size == "normal" || state.text_size == "large") {
                apply_text_size_to_dom(&state.text_size);
                save_storage(TEXT_SIZE_STORAGE_KEY, &state.text_size);
                self.text_size.set(state.text_size.clone());
            }

            let local_id = self.local_device_id();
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
                self.continuity_resume
                    .set(Some((state.last_path.clone(), summary, device)));
            }
        }

        self.workspace_state.set(state);
    }

    pub fn show_toast(&self, tone: &str, message: impl Into<String>) {
        self.show_toast_inner(tone, message.into(), None, None, TOAST_DURATION_MS);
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
            duration_ms,
        );
    }

    fn show_toast_inner(
        &self,
        tone: &str,
        message: String,
        action_label: Option<String>,
        on_action: Option<Callback<()>>,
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
        let seq = self.toast_seq.get_untracked().wrapping_add(1);
        self.toast_seq.set(seq);
        self.toast.set(Some(ToastItem {
            tone: tone.to_string(),
            message,
            action_label,
            on_action,
        }));

        let toast = self.toast;
        let toast_seq = self.toast_seq;
        spawn_local(async move {
            TimeoutFuture::new(duration_ms).await;
            if toast_seq.get_untracked() == seq {
                toast.set(None);
            }
        });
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
        let channel = item.kind.default_channel().to_string();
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
        };
        self.discuss_draft.set(Some(PendingDiscussDraft {
            channel: channel.clone(),
            media_ref,
        }));
        self.navigate(&format!("/discuss?channel={channel}"));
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
        self.issue_draft.set(Some(PendingIssueDraft {
            media_kind: item.kind,
            media_item_id: Some(item.id.clone()),
            media_title: item.title.clone(),
            media_detail,
            platform: None,
            from_native_player: false,
            diagnostics: None,
            return_position_secs: None,
        }));
        self.navigate("/issues?new=1");
    }

    pub fn hydrate_hub_chrome(&self) {
        self.hydrate_hub_chrome_inner(true);
    }

    pub fn resync_hub_chrome(&self) {
        self.hydrate_hub_chrome_inner(false);
    }

    fn hydrate_hub_chrome_inner(&self, is_initial_boot: bool) {
        let ctx = *self;
        spawn_local(async move {
            let (ann_res, notif_res, chan_res, iss_res, sync_res) = futures::future::join5(
                api::api_get::<AnnouncementsResponse>("/api/hub/announcements"),
                api::api_get::<NotificationsResponse>("/api/hub/notifications?limit=30"),
                api::api_get::<ChannelsResponse>("/api/hub/chat/channels"),
                api::api_get::<IssueListResponse>("/api/hub/issues?limit=1"),
                api::api_get::<SyncSnapshotResponse>("/api/hub/sync"),
            )
            .await;

            if ctx.session.try_get_untracked().flatten().is_none() {
                return;
            }
            if let Ok(ann) = ann_res {
                let _ = ctx.announcements.try_set(ann.announcements);
            }
            if let Ok(notif) = notif_res {
                let _ = ctx.unread_notifications.try_set(notif.unread_count);
                let _ = ctx.notifications.try_set(notif.notifications);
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
            let is_admin = ctx
                .session
                .try_get_untracked()
                .flatten()
                .is_some_and(|s| s.user.is_admin);
            if is_admin {
                if let Ok(rep) = api::api_get::<AdminReportsResponse>(
                    "/api/hub/admin/reports?status=open&limit=1",
                )
                .await
                {
                    let _ = ctx.open_reports_count.try_set(rep.open_count);
                }
            }
        });
    }

    pub fn finish_account_deleted(&self) {
        let _ = self.toast.try_set(None);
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
        spawn_local(async move {
            let _ = api::api_post_empty::<serde_json::Value>("/api/hub/auth/logout").await;
            ctx.session_expired_notice.set(None);
            ctx.account_deleted_notice.set(None);
            ctx.clear_session_state();
            ctx.navigate("/login");
            ctx.show_toast("ok", "Signed out.");
        });
    }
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

pub(crate) fn apply_theme_to_dom(theme: &str) {
    let Some(doc) = web_sys::window().and_then(|w| w.document()) else {
        return;
    };
    let normalized = if theme == "light" { "light" } else { "dark" };
    if let Some(root) = doc.document_element() {
        let _ = root.set_attribute("data-theme", normalized);
        let _ = root.set_attribute("class", if normalized == "dark" { "dark" } else { "" });
    }
    if let Ok(Some(meta)) = doc.query_selector("meta[name='theme-color']") {
        let color = if normalized == "light" {
            "#f4f6fa"
        } else {
            "#07090e"
        };
        let _ = meta.set_attribute("content", color);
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

#[component]
pub fn App() -> impl IntoView {
    let initial_theme = read_storage(THEME_STORAGE_KEY)
        .filter(|v| v == "light" || v == "dark")
        .unwrap_or_else(|| "dark".to_string());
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
        session_expired_notice: RwSignal::new(None),
        account_deleted_notice: RwSignal::new(None),
        ws_event: RwSignal::new(None),
        online_users: RwSignal::new(Vec::new()),
        open_issues_count: RwSignal::new(0),
        open_reports_count: RwSignal::new(0),
        announcements: RwSignal::new(Vec::new()),
        notifications: RwSignal::new(Vec::new()),
        notification_prefs: RwSignal::new(NotificationPrefs::default()),
        unread_notifications: RwSignal::new(0),
        unread_chat_count: RwSignal::new(0),
        quick_connect_open: RwSignal::new(false),
        announcement_modal_open: RwSignal::new(false),
        notif_popover_open: RwSignal::new(false),
        discuss_draft: RwSignal::new(None),
        issue_draft: RwSignal::new(None),
        toast: RwSignal::new(None),
        device_id: StoredValue::new(initial_device_id),
        device_label: RwSignal::new(initial_device_label),
        device_form_factor: RwSignal::new(initial_form_factor),
        workspace_state: RwSignal::new(UserWorkspaceState::default()),
        synced_drafts: RwSignal::new(HashMap::new()),
        connected_devices: RwSignal::new(Vec::new()),
        follow_live_devices: RwSignal::new(false),
        last_remote_sync_label: RwSignal::new(None),
        continuity_resume: RwSignal::new(None),
        nav_is_remote: RwSignal::new(false),
        can_history_back_from_watch: RwSignal::new(initial_watch_back),
        watch_return_start: StoredValue::new(None),
        suppress_route_sync: RwSignal::new(false),
        toast_seq: RwSignal::new(0),
        ws_out_seq: RwSignal::new(0),
        ws_outbound_queue: StoredValue::new_local(RefCell::new(VecDeque::new())),
        pending_sync: StoredValue::new_local(RefCell::new(PendingSyncQueue::default())),
    };

    provide_context(ctx);
    api::set_unauthorized_handler(move || {
        ctx.handle_session_expired();
    });
    on_cleanup(api::clear_unauthorized_handler);

    // Persist sidebar expansion preference.
    Effect::new(move |_| {
        let expanded = ctx.sidebar_expanded.get();
        save_storage(SIDEBAR_STORAGE_KEY, if expanded { "true" } else { "false" });
    });

    // Sync client-side router with browser Back / Forward navigation.
    let popstate_listener = StoredValue::new_local(None::<EventListener>);
    if let Some(window) = web_sys::window() {
        let listener = EventListener::new(&window, "popstate", move |_| {
            let landed = format!("{}{}", api::current_pathname(), api::current_search());
            let next_path = ctx.resolve_watch_return(landed);
            let next_route = Route::from_path(&next_path);
            ctx.can_history_back_from_watch
                .set(next_route.is_immersive() && read_watch_back_from_history());
            ctx.nav_is_remote.set(false);
            ctx.path.set(next_path.clone());
            ctx.route.set(next_route);
            ctx.clear_continuity_resume_for(&next_path);
            ctx.sync_route(&next_path, next_route);
        });
        popstate_listener.set_value(Some(listener));
        on_cleanup(move || popstate_listener.set_value(None));
    }

    // Boot: fetch public config and active session in parallel.
    spawn_local(async move {
        let (cfg_res, me_res) = futures::future::join(
            api::api_get::<PublicConfig>("/api/hub/config"),
            api::api_get::<SessionResponse>("/api/hub/auth/me"),
        )
        .await;

        if let Ok(cfg) = cfg_res {
            ctx.config.set(Some(cfg));
        }

        match me_res {
            Ok(sess) => {
                if ctx.session.get_untracked().is_none() {
                    ctx.session.set(Some(sess));
                }
                ctx.auth_loading.set(false);
                ctx.hydrate_hub_chrome();
            }
            Err(_) => {
                if ctx.session.get_untracked().is_none() {
                    ctx.session.set(None);
                }
                ctx.auth_loading.set(false);
            }
        }
    });

    view! { <shell::AppShell /> }
}

#[cfg(test)]
mod tests {
    use super::*;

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
        q.record_workspace_patch(p1);

        let mut p2 = UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            ..Default::default()
        };
        p2.last_path = Some("/discuss?channel=movies".to_string());
        q.record_workspace_patch(p2);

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
            ..UserWorkspaceState::default()
        };
        q.ack_workspace_synced(&stale, "dev-1", "dev-1");
        assert_eq!(q.events_to_replay().len(), 1);

        // Echo from another device must NOT clear our pending patch.
        let mut remote = stale.clone();
        remote.last_path = "/discuss?channel=movies".to_string();
        q.ack_workspace_synced(&remote, "dev-other", "dev-1");
        assert_eq!(q.events_to_replay().len(), 1);

        // Matching echo from our own device clears the pending patch.
        q.ack_workspace_synced(&remote, "dev-1", "dev-1");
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
}
