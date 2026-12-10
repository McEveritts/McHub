//! Root Leptos 0.8 application state (`AppContext`), client-side router, and theme hydration.

pub mod admin_pulse;
pub mod api;
pub mod components;
pub mod icons;
pub mod modals;
pub mod pages;
pub mod sessions;
pub mod shell;

use std::collections::HashMap;

use gloo_events::EventListener;
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    Announcement, AnnouncementsResponse, ChannelsResponse, ConnectedDevice, DeviceFormFactor,
    IssueListResponse, MediaItem, MediaKind, MediaRef, NotificationItem, NotificationsResponse,
    PublicConfig, SessionResponse, SyncSnapshotResponse, SyncedDraft, UpdateWorkspaceStateRequest,
    UpsertDraftRequest, UserSummary, UserWorkspaceState, WsClientEvent, WsServerEvent,
};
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
            p if p.starts_with("/seerr/") => Route::Seerr,
            p if p.starts_with("/discuss/") => Route::Discuss,
            p if p.starts_with("/issues/") => Route::Issues,
            p if p.starts_with("/guide/") => Route::Guide,
            p if p.starts_with("/login/") => Route::Login,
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
        }
    }

    pub fn is_full_bleed(self) -> bool {
        matches!(self, Route::Seerr | Route::Discuss)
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
}

#[derive(Clone)]
pub struct ToastItem {
    pub tone: String,
    pub message: String,
    pub action_label: Option<String>,
    pub on_action: Option<Callback<()>>,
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
    pub ws_event: RwSignal<Option<(u64, WsServerEvent)>>,
    pub ws_outbound: RwSignal<Option<(u64, WsClientEvent)>>,
    pub online_users: RwSignal<Vec<UserSummary>>,
    pub open_issues_count: RwSignal<i64>,
    pub announcements: RwSignal<Vec<Announcement>>,
    pub notifications: RwSignal<Vec<NotificationItem>>,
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
    suppress_route_sync: RwSignal<bool>,
    toast_seq: RwSignal<u64>,
    ws_out_seq: RwSignal<u64>,
}

impl AppContext {
    pub fn navigate(&self, path: &str) {
        let normalized = if path.is_empty() { "/" } else { path };
        let next_route = Route::from_path(normalized);
        api::push_url(normalized);
        self.path.set(normalized.to_string());
        self.route.set(next_route);

        if let Some((resume_path, _, _)) = self.continuity_resume.get_untracked() {
            if resume_path == normalized {
                self.continuity_resume.set(None);
            }
        }

        if self.session.get_untracked().is_some()
            && !self.suppress_route_sync.get_untracked()
            && next_route != Route::Login
        {
            let mut patch = self.new_workspace_patch();
            patch.last_path = Some(normalized.to_string());
            patch.last_activity_summary = Some(next_route.title().to_string());
            self.push_workspace_patch(patch);
        }
    }

    pub(crate) fn navigate_without_sync(&self, path: &str) {
        self.suppress_route_sync.set(true);
        self.navigate(path);
        self.suppress_route_sync.set(false);
    }

    pub fn local_device_id(&self) -> String {
        self.device_id.get_value()
    }

    pub fn refresh_session(&self) {
        let ctx = *self;
        spawn_local(async move {
            match api::api_get::<SessionResponse>("/api/hub/auth/me").await {
                Ok(sess) => {
                    ctx.session.set(Some(sess));
                }
                Err(err) if err.status == 401 => {
                    ctx.session.set(None);
                }
                Err(_) => {}
            }
            ctx.auth_loading.set(false);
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
        if self.ws_connected.get_untracked() {
            self.send_ws(WsClientEvent::SyncWorkspace { patch });
        } else {
            let ctx = *self;
            spawn_local(async move {
                if let Ok(state) =
                    api::api_put::<_, UserWorkspaceState>("/api/hub/sync/state", &patch).await
                {
                    ctx.workspace_state.set(state);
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

        if self.ws_connected.get_untracked() {
            self.send_ws(WsClientEvent::SyncDraft {
                scope: scope_owned,
                payload_json,
                device_id,
                device_label,
            });
        } else {
            let req = UpsertDraftRequest {
                scope: scope_owned,
                payload_json,
                device_id,
                device_label,
            };
            spawn_local(async move {
                let _ = api::api_put::<_, serde_json::Value>("/api/hub/sync/drafts", &req).await;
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
        if self.ws_connected.get_untracked() {
            self.send_ws(WsClientEvent::ClearDraft {
                scope: scope_owned,
                device_id,
                device_label,
            });
        } else {
            let url = format!(
                "/api/hub/sync/drafts/{}?device_id={}&device_label={}",
                api::encode_uri_component(&scope_owned),
                api::encode_uri_component(&device_id),
                api::encode_uri_component(&device_label),
            );
            spawn_local(async move {
                let _ = api::api_delete::<serde_json::Value>(&url).await;
            });
        }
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

    pub(crate) fn apply_sync_snapshot(&self, snap: SyncSnapshotResponse, is_initial_boot: bool) {
        let state = snap.state;
        let has_drafts = !snap.drafts.is_empty();

        let mut draft_map = HashMap::with_capacity(snap.drafts.len());
        for draft in snap.drafts {
            draft_map.insert(draft.scope.clone(), draft);
        }
        self.synced_drafts.set(draft_map);
        self.connected_devices.set(snap.devices);
        self.follow_live_devices.set(state.follow_live_devices);

        if state.revision > 0 {
            if state.theme == "light" || state.theme == "dark" {
                apply_theme_to_dom(&state.theme);
                save_storage(THEME_STORAGE_KEY, &state.theme);
                self.theme.set(state.theme.clone());
            }
            if state.text_size == "normal" || state.text_size == "large" {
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
                && (is_initial_boot || current_path == "/")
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
        let seq = self.ws_out_seq.get_untracked().wrapping_add(1);
        self.ws_out_seq.set(seq);
        self.ws_outbound.set(Some((seq, event)));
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
        }));
        self.navigate("/issues?new=1");
    }

    pub fn hydrate_hub_chrome(&self) {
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

            if let Ok(ann) = ann_res {
                ctx.announcements.set(ann.announcements);
            }
            if let Ok(notif) = notif_res {
                ctx.unread_notifications.set(notif.unread_count);
                ctx.notifications.set(notif.notifications);
            }
            if let Ok(chans) = chan_res {
                let total_unread: i64 = chans.channels.iter().map(|c| c.unread_count.max(0)).sum();
                ctx.unread_chat_count.set(total_unread);
                if ctx.online_users.get_untracked().is_empty() && !chans.online.is_empty() {
                    ctx.online_users.set(chans.online);
                }
            }
            if let Ok(list) = iss_res {
                ctx.open_issues_count
                    .set(list.counts.open + list.counts.investigating);
            }
            if let Ok(snap) = sync_res {
                ctx.apply_sync_snapshot(snap, true);
            }
        });
    }

    pub fn logout(&self) {
        let ctx = *self;
        spawn_local(async move {
            let _ = api::api_post_empty::<serde_json::Value>("/api/hub/auth/logout").await;
            ctx.session.set(None);
            ctx.ws_connected.set(false);
            ctx.online_users.set(Vec::new());
            ctx.open_issues_count.set(0);
            ctx.announcements.set(Vec::new());
            ctx.notifications.set(Vec::new());
            ctx.unread_notifications.set(0);
            ctx.unread_chat_count.set(0);
            ctx.quick_connect_open.set(false);
            ctx.announcement_modal_open.set(false);
            ctx.notif_popover_open.set(false);
            ctx.workspace_state.set(UserWorkspaceState::default());
            ctx.synced_drafts.set(HashMap::new());
            ctx.connected_devices.set(Vec::new());
            ctx.last_remote_sync_label.set(None);
            ctx.continuity_resume.set(None);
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
        ws_event: RwSignal::new(None),
        ws_outbound: RwSignal::new(None),
        online_users: RwSignal::new(Vec::new()),
        open_issues_count: RwSignal::new(0),
        announcements: RwSignal::new(Vec::new()),
        notifications: RwSignal::new(Vec::new()),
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
        suppress_route_sync: RwSignal::new(false),
        toast_seq: RwSignal::new(0),
        ws_out_seq: RwSignal::new(0),
    };

    provide_context(ctx);

    // Persist sidebar expansion preference.
    Effect::new(move |_| {
        let expanded = ctx.sidebar_expanded.get();
        save_storage(SIDEBAR_STORAGE_KEY, if expanded { "true" } else { "false" });
    });

    // Sync client-side router with browser Back / Forward navigation.
    let popstate_listener = StoredValue::new_local(None::<EventListener>);
    if let Some(window) = web_sys::window() {
        let listener = EventListener::new(&window, "popstate", move |_| {
            let next_path = format!("{}{}", api::current_pathname(), api::current_search());
            ctx.path.set(next_path.clone());
            ctx.route.set(Route::from_path(&next_path));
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
