use gloo_events::{EventListener, EventListenerOptions};
use gloo_timers::future::TimeoutFuture;
use leptos::prelude::*;
use mchub_models::{
    slugify_channel_name, AdminAuditEntry, AdminChannelsResponse, AdminLivePulseResponse,
    AdminMessageReport, AdminReportsResponse, AlertTestResponse, BackupFileInfo,
    BackupStatusResponse, ChannelSummary, CreateBanRequest, CreateChannelRequest,
    CreateMuteRequest, MusicAdminCachePurgeResponse, MusicAdminCanaryResponse,
    MusicAdminHealthResponse, NativePlayerPulseSummary, OpsStatusResponse, PlayMethodKind,
    PurgeUserMessagesResponse, ReorderChannelsRequest, ReportResolveAction, ReportStatus,
    ResolveMessageReportRequest, ResolveMessageReportResponse, S3BackupStatus,
    S3BackupUploadOutcome, StopNativePlayerHandleResponse, TubeAccessUpdateRequest,
    TubeAdminHealthResponse, TubeAdminUserRow, TubeClientHealthEntry, UpdateChannelRequest,
    UsageInsightsResponse, UserBan, UserMute, UserSummary, WsServerEvent, CHANNEL_ICON_CHOICES,
    MAX_ACTIVE_CHANNELS, MAX_BAN_REASON_CHARS, MAX_CHANNEL_DESC_CHARS, MAX_CHANNEL_NAME_CHARS,
    MAX_MUTE_REASON_CHARS,
};
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::spawn_local;

use crate::admin_tube_account::AdminTubeAccount;
use crate::api::{
    api_delete, api_get, api_patch, api_post, api_post_empty, clean_display_name,
    encode_uri_component, fmt_date_time, fmt_relative_time, focus_by_id, get_json_cancellable,
    humanize_transcode_reason, ApiErr, RequestCanceler,
};
use crate::components::{Callout, Chip, EmptyState, KpiTile};
use crate::icons::{Icon, IconName};

const OPS_DRAWER_ID: &str = "admin-ops-drawer";
const OPS_CLOSE_ID: &str = "admin-ops-close";
const EDIT_CHAN_DIALOG_ID: &str = "admin-channel-edit-dialog";
const EDIT_CHAN_NAME_ID: &str = "admin-chan-edit-name";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpsTab {
    Pulse,
    Insights,
    Channels,
    Moderation,
    Backups,
    Updates,
}

impl OpsTab {
    const ALL: [OpsTab; 6] = [
        OpsTab::Pulse,
        OpsTab::Insights,
        OpsTab::Channels,
        OpsTab::Moderation,
        OpsTab::Backups,
        OpsTab::Updates,
    ];

    fn tab_id(self) -> &'static str {
        match self {
            OpsTab::Pulse => "ops-tab-pulse",
            OpsTab::Insights => "ops-tab-insights",
            OpsTab::Channels => "ops-tab-channels",
            OpsTab::Moderation => "ops-tab-moderation",
            OpsTab::Backups => "ops-tab-backups",
            OpsTab::Updates => "ops-tab-updates",
        }
    }

    fn panel_id(self) -> &'static str {
        match self {
            OpsTab::Pulse => "ops-panel-pulse",
            OpsTab::Insights => "ops-panel-insights",
            OpsTab::Channels => "ops-panel-channels",
            OpsTab::Moderation => "ops-panel-moderation",
            OpsTab::Backups => "ops-panel-backups",
            OpsTab::Updates => "ops-panel-updates",
        }
    }

    fn label(self) -> &'static str {
        match self {
            OpsTab::Pulse => "Pulse",
            OpsTab::Insights => "Insights",
            OpsTab::Channels => "Channels",
            OpsTab::Moderation => "Moderation",
            OpsTab::Backups => "Backups",
            OpsTab::Updates => "Updates",
        }
    }

    fn icon(self) -> IconName {
        match self {
            OpsTab::Pulse => IconName::Activity,
            OpsTab::Insights => IconName::BarChart2,
            OpsTab::Channels => IconName::Hash,
            OpsTab::Moderation => IconName::Flag,
            OpsTab::Backups => IconName::Database,
            OpsTab::Updates => IconName::Download,
        }
    }

    fn index(self) -> usize {
        match self {
            OpsTab::Pulse => 0,
            OpsTab::Insights => 1,
            OpsTab::Channels => 2,
            OpsTab::Moderation => 3,
            OpsTab::Backups => 4,
            OpsTab::Updates => 5,
        }
    }
}

fn audit_action_label(slug: &str) -> String {
    match slug.trim() {
        "issue_updated" => "Report updated".to_string(),
        "issue_deleted" => "Report deleted".to_string(),
        "issue_merged" => "Report merged".to_string(),
        "issue_unmerged" => "Report unmerged".to_string(),
        "screenshot_deleted" => "Photo removed".to_string(),
        "metadata_refreshed" => "Metadata refreshed".to_string(),
        "backup_created" => "Backup created".to_string(),
        "backup_downloaded" => "Backup downloaded".to_string(),
        "backup_s3_uploaded" => "S3 backup uploaded".to_string(),
        "backup_s3_failed" => "S3 backup failed".to_string(),
        "backup_s3_pruned" => "Old S3 backups pruned".to_string(),
        "backup_s3_tested" => "S3 connection tested".to_string(),
        "backup_s3_downloaded" => "S3 backup downloaded".to_string(),
        "player_handle_stopped" => "Native stream stopped".to_string(),
        "user_muted" => "Member timed out".to_string(),
        "user_unmuted" => "Timeout removed".to_string(),
        "user_banned" => "Account suspended".to_string(),
        "user_unbanned" => "Suspension lifted".to_string(),
        "user_messages_purged" => "Messages purged".to_string(),
        "report_resolved" => "Report reviewed".to_string(),
        "message_pinned" => "Message pinned".to_string(),
        "message_unpinned" => "Message unpinned".to_string(),
        "message_deleted" => "Message deleted".to_string(),
        "alert_test_sent" => "Test alert sent".to_string(),
        "account_data_deleted" => "Account data deleted".to_string(),
        "channel_created" => "Channel created".to_string(),
        "channel_updated" => "Channel updated".to_string(),
        "channel_archived" => "Channel archived".to_string(),
        "channel_unarchived" => "Channel restored".to_string(),
        "channels_reordered" => "Channels reordered".to_string(),
        "update_channel_changed" => "Changed update channel".to_string(),
        "update_requested" => "Started system update".to_string(),
        "update_rollback_requested" => "Started system rollback".to_string(),
        "update_succeeded" => "System update succeeded".to_string(),
        "update_rolled_back" => "System update rolled back".to_string(),
        "update_failed" => "System update failed".to_string(),
        "update_recovery_required" => "System update needs recovery".to_string(),
        "update_auto_apply_queued" => "Queued automatic update".to_string(),
        "update_auto_apply_skipped" => "Skipped automatic update".to_string(),
        "update_container_hook_requested" => "Requested container update".to_string(),
        "announcement_created" => "Published announcement".to_string(),
        "announcement_deleted" => "Removed announcement".to_string(),
        "tube_account_signed_in" => "YouTube account signed in".to_string(),
        "tube_account_refreshed" => "YouTube account refreshed".to_string(),
        "tube_account_removed" => "YouTube account removed".to_string(),
        "music_canary_run" => "Music canary run".to_string(),
        "music_cache_purged" => "Music cache purged".to_string(),
        other => {
            let spaced = other.replace('_', " ");
            let mut chars = spaced.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => "Action".to_string(),
            }
        }
    }
}

fn humanize_audit_summary(raw: &str) -> String {
    raw.replace("(Unwatchable)", "(Can't watch)")
        .replace(" KiB", " KB")
        .replace("in Discuss", "in Chat")
}

fn s3_status_chip(s3: &S3BackupStatus) -> (&'static str, &'static str) {
    if !s3.enabled {
        return ("neutral", "Not configured");
    }
    match s3.last_outcome {
        Some(S3BackupUploadOutcome::Uploaded) => ("ok", "Uploaded"),
        Some(S3BackupUploadOutcome::Failed) => ("bad", "Last upload failed"),
        None => ("accent", "Configured"),
    }
}

/// The lists the Moderation tab loads side by side, any of which can fail on its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModerationList {
    Members,
    Reports,
    Suspensions,
    Timeouts,
    Audit,
}

impl ModerationList {
    fn label(self) -> &'static str {
        match self {
            Self::Members => "members",
            Self::Reports => "reported messages",
            Self::Suspensions => "suspended accounts",
            Self::Timeouts => "active timeouts",
            Self::Audit => "audit trail",
        }
    }
}

const MODERATION_NOT_LOADED_HINT: &str = "Couldn't load this list. Refresh to try again.";

fn moderation_load_error(failed: &[(ModerationList, String)]) -> Option<String> {
    let (_, reason) = failed.first()?;
    let names: Vec<&str> = failed.iter().map(|(list, _)| list.label()).collect();
    Some(format!("Couldn't load {}. {reason}", names.join(", ")))
}

/// An empty list only means "nothing here" when it actually loaded.
fn moderation_empty_hint(
    failed: &[ModerationList],
    list: ModerationList,
    empty: &'static str,
) -> &'static str {
    if failed.contains(&list) {
        MODERATION_NOT_LOADED_HINT
    } else {
        empty
    }
}

fn s3_prefix_display(prefix: Option<&str>) -> String {
    match prefix.map(str::trim).filter(|s| !s.is_empty()) {
        Some(p) => p.to_string(),
        None => "Bucket root".to_string(),
    }
}

fn s3_last_outcome_label(s3: &S3BackupStatus) -> &'static str {
    match s3.last_outcome {
        Some(S3BackupUploadOutcome::Uploaded) => "Uploaded",
        Some(S3BackupUploadOutcome::Failed) => "Failed",
        None => "No upload recorded yet",
    }
}

fn format_compact_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format!("{}h {}m", secs / 3600, (secs % 3600) / 60)
    }
}

fn native_player_breakdown_text(summary: &NativePlayerPulseSummary) -> Option<String> {
    if summary.active_handles == 0 {
        return None;
    }
    let mut parts = Vec::new();
    if summary.direct_play_count > 0 {
        parts.push(format!("{} direct play", summary.direct_play_count));
    }
    if summary.direct_stream_count > 0 {
        parts.push(format!("{} direct stream", summary.direct_stream_count));
    }
    if summary.transcode_count > 0 {
        parts.push(format!("{} transcode", summary.transcode_count));
    }
    if summary.live_count > 0 {
        parts.push(format!("{} live", summary.live_count));
    }
    if summary.paused_count > 0 {
        parts.push(format!("{} paused", summary.paused_count));
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}

fn stop_native_handle_url(handle_id: &str) -> String {
    format!(
        "/api/hub/admin/pulse/handles/{}/stop",
        encode_uri_component(handle_id)
    )
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum StopConfirmEscapeAction {
    /// No active confirmation bar for a currently mounted handle; fall through to next Escape handler.
    FallThrough,
    /// Active confirmation bar is open and idle; dismiss it.
    Dismiss,
    /// Stop request is currently in flight for an active confirmation bar; swallow Escape without dismissing.
    WaitInFlight,
}

fn should_clear_stale_stop_confirm(
    confirm_id: Option<&str>,
    active_ids: &[String],
    in_flight: bool,
) -> bool {
    if in_flight {
        return false;
    }
    confirm_id.is_some_and(|id| !active_ids.iter().any(|cur| cur == id))
}

fn decide_stop_confirm_escape(
    confirm_id: Option<&str>,
    active_ids: &[String],
    in_flight: bool,
) -> StopConfirmEscapeAction {
    let mounted = confirm_id.is_some_and(|id| active_ids.iter().any(|cur| cur == id));
    if !mounted {
        StopConfirmEscapeAction::FallThrough
    } else if in_flight {
        StopConfirmEscapeAction::WaitInFlight
    } else {
        StopConfirmEscapeAction::Dismiss
    }
}

/// Status chip `(label, tone)` for the YouTube engine.
fn tube_engine_status(health: &TubeAdminHealthResponse) -> (&'static str, &'static str) {
    if !health.enabled {
        ("Disabled", "neutral")
    } else if health.demo_mode {
        ("Demo", "accent")
    } else {
        ("Enabled", "ok")
    }
}

/// PO-token provider `(label, tone)`.
fn tube_pot_status(health: &TubeAdminHealthResponse) -> (&'static str, &'static str) {
    match (health.pot_configured, health.pot_healthy) {
        (false, _) => ("Not configured", "neutral"),
        (true, Some(true)) => ("Healthy", "ok"),
        (true, Some(false)) => ("Failing", "bad"),
        (true, None) => ("Configured", "accent"),
    }
}

/// Channel RSS circuit breaker / feed poller `(label, tone)`.
fn tube_rss_status(health: &TubeAdminHealthResponse) -> (&'static str, &'static str) {
    if health.feed_poll_paused_reason.is_some() {
        ("Paused (player cooldown)", "warn")
    } else if health.rss_breaker_open {
        ("Paused (breaker open)", "warn")
    } else {
        ("Healthy", "ok")
    }
}

/// The newest alert delivery error that is not over yet, with how long ago it happened.
fn alert_last_error_text(error: Option<&str>, when: Option<String>) -> String {
    match (error, when) {
        (Some(error), Some(when)) => format!("{error} ({when})"),
        (Some(error), None) => error.to_string(),
        (None, _) => "None".to_string(),
    }
}

/// Last live canary `(label, tone)`.
fn tube_canary_status(last_ok: Option<bool>) -> (&'static str, &'static str) {
    match last_ok {
        Some(true) => ("Passed", "ok"),
        Some(false) => ("Failed", "bad"),
        None => ("Never run", "neutral"),
    }
}

/// Chip tone for one InnerTube client: healthy, backing off, or failing.
fn tube_client_tone(client: &TubeClientHealthEntry) -> &'static str {
    if client.healthy {
        "ok"
    } else if client.backoff_until.is_some() {
        "warn"
    } else {
        "bad"
    }
}

/// Tooltip / accessible description for one InnerTube client chip.
fn tube_client_detail(client: &TubeClientHealthEntry) -> String {
    let mut parts = vec![if client.healthy {
        format!("{}: healthy", client.client)
    } else {
        format!("{}: unhealthy", client.client)
    }];
    if client.consecutive_failures > 0 {
        let n = client.consecutive_failures;
        parts.push(if n == 1 {
            "1 failure in a row".to_string()
        } else {
            format!("{n} failures in a row")
        });
    }
    if let Some(until) = client.backoff_until.as_deref().filter(|u| !u.is_empty()) {
        parts.push(format!("backing off until {until}"));
    }
    if let Some(err) = client
        .last_error
        .as_deref()
        .map(str::trim)
        .filter(|e| !e.is_empty())
    {
        parts.push(format!("last error: {err}"));
    }
    parts.join(" · ")
}

/// Pass/fail read from a `POST /api/hub/admin/tube/canary` body, whatever its exact shape.
fn tube_canary_outcome(body: &serde_json::Value) -> Option<bool> {
    ["ok", "passed", "success", "last_canary_ok"]
        .iter()
        .find_map(|key| body.get(*key).and_then(serde_json::Value::as_bool))
}

/// Optional error text read from a `POST /api/hub/admin/tube/canary` response body.
fn tube_canary_error(body: &serde_json::Value) -> Option<String> {
    ["error", "last_canary_error"]
        .iter()
        .find_map(|key| body.get(*key).and_then(serde_json::Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// True when any InnerTube client breaker or the RSS breaker is currently open.
fn tube_has_open_breakers(health: &TubeAdminHealthResponse) -> bool {
    health.rss_breaker_open || health.clients.iter().any(|c| !c.healthy)
}

/// Flattens YouTube Engine diagnostics (canary failure, PO-token failure,
/// paused feed poller, and cooling-down clients) into uniform `(tone_class, key, message)` rows.
fn tube_engine_diag_rows(h: &TubeAdminHealthResponse) -> Vec<(&'static str, String, String)> {
    let mut rows = Vec::new();
    if h.last_canary_ok == Some(false) {
        if let Some(err) = h
            .last_canary_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rows.push((
                "mh-tube-engine-diag-row mh-tube-engine-diag-row--bad",
                "canary".to_string(),
                err.to_string(),
            ));
        }
    }
    if h.pot_configured && h.pot_healthy == Some(false) {
        if let Some(err) = h
            .pot_last_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rows.push((
                "mh-tube-engine-diag-row mh-tube-engine-diag-row--bad",
                "pot".to_string(),
                err.to_string(),
            ));
        }
    }
    if let Some(reason) = h
        .feed_poll_paused_reason
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        rows.push((
            "mh-tube-engine-diag-row mh-tube-engine-diag-row--warn",
            "feed".to_string(),
            reason.to_string(),
        ));
    }
    for c in &h.clients {
        let err = c
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if c.healthy && err.is_none() {
            continue;
        }
        let row_cls = if c.backoff_until.is_some() {
            "mh-tube-engine-diag-row mh-tube-engine-diag-row--warn"
        } else {
            "mh-tube-engine-diag-row mh-tube-engine-diag-row--bad"
        };
        let mut meta = Vec::new();
        if c.trips > 0 {
            meta.push(format!("trip #{}", c.trips));
        } else if c.consecutive_failures > 0 {
            meta.push(format!("{} failed", c.consecutive_failures));
        }
        if let Some(until) = c.backoff_until.as_deref().filter(|u| !u.is_empty()) {
            meta.push(format!("until {until}"));
        }
        let msg = err.unwrap_or("cooling down");
        let summary = if meta.is_empty() {
            msg.to_string()
        } else {
            format!("{msg} ({})", meta.join(" · "))
        };
        rows.push((row_cls, c.client.clone(), summary));
    }
    rows
}

fn render_tube_engine_facts(h: TubeAdminHealthResponse) -> AnyView {
    let (pot_label, pot_tone) = tube_pot_status(&h);
    let (rss_label, rss_tone) = tube_rss_status(&h);
    let (canary_label, canary_tone) = tube_canary_status(h.last_canary_ok);
    let canary_when = h
        .last_canary_at
        .as_deref()
        .filter(|at| !at.is_empty())
        .map(fmt_relative_time);
    let canary_meta = match (
        h.last_canary_ok,
        h.last_canary_client.as_deref(),
        h.last_canary_latency_ms,
    ) {
        (Some(true), Some(cl), Some(ms)) => Some(format!("{cl} · {ms} ms")),
        (Some(true), None, Some(ms)) => Some(format!("{ms} ms")),
        _ => None,
    };
    let jsc = if h.jsc_mode.trim().is_empty() {
        "—".to_string()
    } else {
        h.jsc_mode.clone()
    };
    let decoded_scripts = h.cached_preprocessed_players;
    let egress = h.egress_family.clone();
    let player_id = h.player_id.clone();
    let pot_title = h.pot_last_error.clone().unwrap_or_default();
    let pot_hint = h
        .pot_blocked
        .clone()
        .unwrap_or_else(|| pot_label.to_string());
    let pot_builtin = h.pot_builtin;
    let rss_title = h
        .rss_breaker_until
        .as_deref()
        .map(|u| format!("Breaker open until {u}"))
        .unwrap_or_default();
    let diag_rows = tube_engine_diag_rows(&h);
    let clients = h.clients;
    view! {
        <dl class="af-v2-facts mh-ops-facts mh-tube-engine-facts">
            <div class="af-v2-fact">
                <dt class="af-v2-fact-label">"JS challenge solver"</dt>
                <dd class="af-v2-fact-value">
                    <Chip tone="neutral" xs=true class="mh-tube-engine-mono">{jsc}</Chip>
                    {(decoded_scripts > 0).then(|| view! {
                        <span class="mh-muted">{format!("{decoded_scripts} decoded")}</span>
                    })}
                </dd>
            </div>
            <div class="af-v2-fact">
                <dt class="af-v2-fact-label">"PO token"</dt>
                <dd class="af-v2-fact-value">
                    {if pot_tone == "neutral" {
                        view! { <span class="af-v2-hint">{pot_hint}</span> }.into_any()
                    } else {
                        view! {
                            <span title=pot_title>
                                <Chip tone=pot_tone xs=true>{pot_label}</Chip>
                            </span>
                            {pot_builtin.then(|| view! { <span class="mh-muted">"built in"</span> })}
                        }.into_any()
                    }}
                </dd>
            </div>
            <div class="af-v2-fact">
                <dt class="af-v2-fact-label">"Channel RSS feeds"</dt>
                <dd class="af-v2-fact-value">
                    <span title=rss_title>
                        <Chip tone=rss_tone xs=true>{rss_label}</Chip>
                    </span>
                </dd>
            </div>
            <div class="af-v2-fact">
                <dt class="af-v2-fact-label">"Last live canary"</dt>
                <dd class="af-v2-fact-value">
                    {if canary_tone == "neutral" {
                        view! { <span class="af-v2-hint">{canary_label}</span> }.into_any()
                    } else {
                        view! { <Chip tone=canary_tone xs=true>{canary_label}</Chip> }.into_any()
                    }}
                    {canary_when.map(|when| view! { <span class="mh-muted">{when}</span> })}
                    {canary_meta.map(|meta| view! { <span class="mh-muted mh-tube-engine-mono">{format!("· {meta}")}</span> })}
                </dd>
            </div>
            <div class="af-v2-fact mh-tube-engine-facts-wide">
                <dt class="af-v2-fact-label">
                    <span>"InnerTube clients"</span>
                    {egress.map(|fam| view! {
                        <span class="mh-tube-engine-meta mh-tube-engine-mono">{format!("egress: {fam}")}</span>
                    })}
                    {player_id.map(|pid| view! {
                        <span class="mh-tube-engine-meta mh-tube-engine-mono">{format!("player: {pid}")}</span>
                    })}
                </dt>
                <dd class="af-v2-fact-value mh-tube-engine-clients-col">
                    {if clients.is_empty() {
                        view! {
                            <span class="af-v2-hint">"No InnerTube client has been used since the server started."</span>
                        }
                        .into_any()
                    } else {
                        view! {
                            <div class="mh-tube-engine-clients" role="list" aria-label="InnerTube client health">
                                {clients.into_iter().map(|c| {
                                    let tone = tube_client_tone(&c);
                                    let detail = tube_client_detail(&c);
                                    view! {
                                        <span role="listitem" title=detail.clone() aria-label=detail>
                                            <Chip tone=tone xs=true class="mh-tube-engine-mono">{c.client}</Chip>
                                        </span>
                                    }
                                }).collect_view()}
                            </div>
                        }
                        .into_any()
                    }}
                    {(!diag_rows.is_empty()).then(|| view! {
                        <div class="mh-tube-engine-diag" role="region" aria-label="YouTube engine diagnostics">
                            {diag_rows.into_iter().map(|(cls, key, msg)| view! {
                                <div class=cls>
                                    <span class="mh-tube-engine-diag-key mh-tube-engine-mono">{key}</span>
                                    <span class="mh-tube-engine-diag-msg">{msg}</span>
                                </div>
                            }).collect_view()}
                        </div>
                    })}
                </dd>
            </div>
        </dl>
    }
    .into_any()
}

/// Extended payload from `GET /api/hub/admin/music/health`.
///
/// Tolerates both the base [`MusicAdminHealthResponse`] shape and the extended
/// fields returned by `server/src/music/admin.rs` (music client health rows,
/// metadata KV cache counters, and canary latency/client details).
#[derive(Clone, Debug, Default, PartialEq, serde::Deserialize)]
struct MusicAdminHealthPayload {
    #[serde(flatten)]
    base: MusicAdminHealthResponse,
    #[serde(default)]
    clients: Vec<TubeClientHealthEntry>,
    #[serde(default)]
    player_under_pressure: bool,
    #[serde(default)]
    kv_cache_entries: u64,
    #[serde(default)]
    kv_cache_bytes: u64,
    #[serde(default)]
    last_canary_latency_ms: Option<u64>,
    #[serde(default)]
    last_canary_client: Option<String>,
    #[serde(default)]
    last_canary_search_ok: Option<bool>,
    #[serde(default)]
    last_canary_audio_ok: Option<bool>,
}

/// Status chip `(label, tone)` for the Music engine.
fn music_engine_status(health: &MusicAdminHealthPayload) -> (&'static str, &'static str) {
    if !health.base.enabled {
        ("Disabled", "neutral")
    } else if health.base.demo_mode {
        ("Demo", "accent")
    } else {
        ("Enabled", "ok")
    }
}

/// Optional disk song-cache status `(label, tone)`.
fn music_song_cache_status(health: &MusicAdminHealthPayload) -> (&'static str, &'static str) {
    if health.base.song_cache_enabled {
        ("On", "ok")
    } else {
        ("Off", "neutral")
    }
}

/// Formats byte counts for Music cache tiles and toast messages.
fn format_cache_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes < 1024 {
        format!("{bytes} B")
    } else if (bytes as f64) < MB {
        format!("{:.1} KB", bytes as f64 / KB)
    } else if (bytes as f64) < GB {
        format!("{:.1} MB", bytes as f64 / MB)
    } else {
        format!("{:.2} GB", bytes as f64 / GB)
    }
}

/// Resolves the two Music InnerTube clients (`web_remix`, `android_music`),
/// falling back to the YouTube health snapshot when the Music endpoint returns
/// only the minimal base contract.
fn music_engine_clients(
    health: &MusicAdminHealthPayload,
    fallback_tube: Option<&TubeAdminHealthResponse>,
) -> Vec<TubeClientHealthEntry> {
    if !health.clients.is_empty() {
        return health.clients.clone();
    }
    let Some(tube) = fallback_tube else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(2);
    for key in ["web_remix", "android_music"] {
        if let Some(entry) = tube.clients.iter().find(|c| c.client == key) {
            out.push(entry.clone());
        }
    }
    out
}

/// Flattens Music Engine diagnostics (canary error, player pressure, and
/// cooling-down Music clients) into uniform `(tone_class, key, message)` rows.
fn music_engine_diag_rows(
    h: &MusicAdminHealthPayload,
    clients: &[TubeClientHealthEntry],
) -> Vec<(&'static str, String, String)> {
    let mut rows = Vec::new();
    if h.base.last_canary_ok == Some(false) {
        if let Some(err) = h
            .base
            .last_canary_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            rows.push((
                "mh-tube-engine-diag-row mh-tube-engine-diag-row--bad",
                "canary".to_string(),
                err.to_string(),
            ));
        }
    }
    if h.player_under_pressure {
        rows.push((
            "mh-tube-engine-diag-row mh-tube-engine-diag-row--warn",
            "player".to_string(),
            "Audio player clients cooling down — cached songs still play".to_string(),
        ));
    }
    for c in clients {
        let err = c
            .last_error
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        if c.healthy && err.is_none() {
            continue;
        }
        let row_cls = if c.backoff_until.is_some() {
            "mh-tube-engine-diag-row mh-tube-engine-diag-row--warn"
        } else {
            "mh-tube-engine-diag-row mh-tube-engine-diag-row--bad"
        };
        let mut meta = Vec::new();
        if c.trips > 0 {
            meta.push(format!("trip #{}", c.trips));
        } else if c.consecutive_failures > 0 {
            meta.push(format!("{} failed", c.consecutive_failures));
        }
        if let Some(until) = c.backoff_until.as_deref().filter(|u| !u.is_empty()) {
            meta.push(format!("until {until}"));
        }
        let msg = err.unwrap_or("cooling down");
        let summary = if meta.is_empty() {
            msg.to_string()
        } else {
            format!("{msg} ({})", meta.join(" · "))
        };
        rows.push((row_cls, c.client.clone(), summary));
    }
    rows
}

fn render_music_engine_facts(
    h: MusicAdminHealthPayload,
    fallback_tube: Option<TubeAdminHealthResponse>,
) -> AnyView {
    let (status_label, status_tone) = music_engine_status(&h);
    let (cache_label, cache_tone) = music_song_cache_status(&h);
    let (canary_label, canary_tone) = tube_canary_status(h.base.last_canary_ok);
    let canary_when = h
        .base
        .last_canary_at
        .as_deref()
        .filter(|at| !at.is_empty())
        .map(fmt_relative_time);
    let canary_meta = match (
        h.base.last_canary_ok,
        h.last_canary_client.as_deref(),
        h.last_canary_latency_ms,
    ) {
        (Some(true), Some(cl), Some(ms)) => Some(format!("{cl} · {ms} ms")),
        (Some(true), None, Some(ms)) => Some(format!("{ms} ms")),
        _ => None,
    };
    let song_cache_usage = if h.base.song_cache_enabled {
        format!(
            "{} / {} MB",
            format_cache_bytes(h.base.song_cache_used_bytes),
            h.base.song_cache_max_mb
        )
    } else {
        "MUSIC_SONG_CACHE=false".to_string()
    };
    let kv_summary = format!(
        "{} entr{} · {}",
        h.kv_cache_entries,
        if h.kv_cache_entries == 1 { "y" } else { "ies" },
        format_cache_bytes(h.kv_cache_bytes)
    );
    let demo_hint = h.base.enabled && h.base.demo_mode;
    let clients = music_engine_clients(&h, fallback_tube.as_ref());
    let diag_rows = music_engine_diag_rows(&h, &clients);
    let canary_checks = match (h.last_canary_search_ok, h.last_canary_audio_ok) {
        (Some(s), Some(a)) => Some(format!(
            "search: {} · audio: {}",
            if s { "ok" } else { "fail" },
            if a { "ok" } else { "fail" }
        )),
        _ => None,
    };

    view! {
        <dl class="af-v2-facts mh-ops-facts mh-tube-engine-facts">
            <div class="af-v2-fact">
                <dt class="af-v2-fact-label">"Music subsystem"</dt>
                <dd class="af-v2-fact-value">
                    <Chip tone=status_tone xs=true>{status_label}</Chip>
                    {demo_hint.then(|| view! {
                        <span class="mh-muted">"Demo catalog"</span>
                    })}
                </dd>
            </div>
            <div class="af-v2-fact">
                <dt class="af-v2-fact-label">"Disk song cache"</dt>
                <dd class="af-v2-fact-value">
                    <Chip tone=cache_tone xs=true>{cache_label}</Chip>
                    <span class="mh-muted mh-tube-engine-mono">{song_cache_usage}</span>
                </dd>
            </div>
            <div class="af-v2-fact">
                <dt class="af-v2-fact-label">"Metadata KV cache"</dt>
                <dd class="af-v2-fact-value">
                    <span class="mh-tube-engine-mono">{kv_summary}</span>
                </dd>
            </div>
            <div class="af-v2-fact">
                <dt class="af-v2-fact-label">"Last music canary"</dt>
                <dd class="af-v2-fact-value">
                    {if canary_tone == "neutral" {
                        view! { <span class="af-v2-hint">{canary_label}</span> }.into_any()
                    } else {
                        view! { <Chip tone=canary_tone xs=true>{canary_label}</Chip> }.into_any()
                    }}
                    {canary_when.map(|when| view! { <span class="mh-muted">{when}</span> })}
                    {canary_meta.map(|meta| view! { <span class="mh-muted mh-tube-engine-mono">{format!("· {meta}")}</span> })}
                </dd>
            </div>
            <div class="af-v2-fact mh-tube-engine-facts-wide">
                <dt class="af-v2-fact-label">
                    <span>"Music InnerTube clients"</span>
                    {canary_checks.map(|checks| view! {
                        <span class="mh-tube-engine-meta mh-tube-engine-mono">{checks}</span>
                    })}
                </dt>
                <dd class="af-v2-fact-value mh-tube-engine-clients-col">
                    {if clients.is_empty() {
                        view! {
                            <span class="af-v2-hint">"No Music InnerTube client status reported yet."</span>
                        }
                        .into_any()
                    } else {
                        view! {
                            <div class="mh-tube-engine-clients" role="list" aria-label="Music InnerTube client health">
                                {clients.into_iter().map(|c| {
                                    let tone = tube_client_tone(&c);
                                    let detail = tube_client_detail(&c);
                                    view! {
                                        <span role="listitem" title=detail.clone() aria-label=detail>
                                            <Chip tone=tone xs=true class="mh-tube-engine-mono">{c.client}</Chip>
                                        </span>
                                    }
                                }).collect_view()}
                            </div>
                        }
                        .into_any()
                    }}
                    {(!diag_rows.is_empty()).then(|| view! {
                        <div class="mh-tube-engine-diag" role="region" aria-label="Music engine diagnostics">
                            {diag_rows.into_iter().map(|(cls, key, msg)| view! {
                                <div class=cls>
                                    <span class="mh-tube-engine-diag-key mh-tube-engine-mono">{key}</span>
                                    <span class="mh-tube-engine-diag-msg">{msg}</span>
                                </div>
                            }).collect_view()}
                        </div>
                    })}
                </dd>
            </div>
        </dl>
    }
    .into_any()
}

fn tube_access_toast(name: &str, enabled: bool) -> String {
    if enabled {
        format!("YouTube turned on for {name}.")
    } else {
        format!("YouTube turned off for {name}.")
    }
}

/// `GET /api/hub/admin/tube/users`: a bare list or `{ "users": [...] }`.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum TubeUsersPayload {
    List(Vec<TubeAdminUserRow>),
    Wrapped { users: Vec<TubeAdminUserRow> },
}

impl TubeUsersPayload {
    fn into_rows(self) -> Vec<TubeAdminUserRow> {
        match self {
            Self::List(rows) | Self::Wrapped { users: rows } => rows,
        }
    }
}

fn is_document_hidden() -> bool {
    web_sys::window()
        .and_then(|w| w.document())
        .is_some_and(|d| d.hidden())
}

#[component]
pub fn AdminOpsDrawer(
    open: RwSignal<bool>,
    #[prop(optional)] initial_tab: Option<RwSignal<Option<OpsTab>>>,
) -> impl IntoView {
    let ctx = crate::app();
    let active_tab = RwSignal::new(OpsTab::Pulse);

    if let Some(target_sig) = initial_tab {
        Effect::new(move |_| {
            if open.get() {
                if let Some(tab) = target_sig.get() {
                    active_tab.set(tab);
                    target_sig.set(None);
                }
            }
        });
    }
    let backdrop_pressed = StoredValue::new(false);
    let opener_el = StoredValue::new_local(None::<web_sys::HtmlElement>);
    let opener_id = StoredValue::new(String::new());

    // Live Pulse state
    let pulse_data = RwSignal::new(None::<AdminLivePulseResponse>);
    let pulse_loading = RwSignal::new(false);
    let pulse_error = RwSignal::new(None::<String>);
    let pulse_gen = RwSignal::new(0u64);
    let pulse_canceler = StoredValue::new_local(RequestCanceler::new());
    let pulse_loaded = Memo::new(move |_| pulse_data.with(Option::is_some));
    let pulse_empty_state = Memo::new(move |_| {
        pulse_data.with(|p| match p {
            Some(d) if d.streams.is_empty() => Some(d.jellyfin_reachable),
            _ => None,
        })
    });
    let pulse_stream_ids = Memo::new(move |_| {
        pulse_data.with(|p| {
            p.as_ref()
                .map(|d| {
                    d.streams
                        .iter()
                        .map(|s| s.session_id.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    });
    let pulse_native_handle_ids = Memo::new(move |_| {
        pulse_data.with(|p| {
            p.as_ref()
                .map(|d| {
                    d.native_player
                        .handles
                        .iter()
                        .map(|h| h.handle_id.clone())
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default()
        })
    });
    let confirm_stop_handle = RwSignal::new(None::<String>);
    let stopping_handle_id = RwSignal::new(None::<String>);
    let pulse_action_error = RwSignal::new(None::<String>);
    let pulse_action_status = RwSignal::new(None::<String>);

    // Usage Insights state
    let insights_days = RwSignal::new(30i64);
    let insights_data = RwSignal::new(None::<UsageInsightsResponse>);
    let insights_loading = RwSignal::new(false);
    let insights_error = RwSignal::new(None::<String>);
    let insights_canceler = StoredValue::new_local(RequestCanceler::new());

    on_cleanup(move || {
        let _ = pulse_canceler.try_with_value(RequestCanceler::abort);
        let _ = insights_canceler.try_with_value(RequestCanceler::abort);
    });

    // Channels management state
    let admin_channels = RwSignal::new(Vec::<ChannelSummary>::new());
    let chan_max_active = RwSignal::new(MAX_ACTIVE_CHANNELS);
    let chan_loading = RwSignal::new(false);
    let chan_saving = RwSignal::new(false);
    let chan_error = RwSignal::new(None::<String>);
    let new_chan_name = RwSignal::new(String::new());
    let new_chan_desc = RwSignal::new(String::new());
    let new_chan_icon = RwSignal::new("hash".to_string());
    let confirm_archive = RwSignal::new(None::<(String, bool)>);
    let dismiss_subconfirm = RwSignal::new(None::<Callback<()>>);

    // Edit Channel modal dialog state
    let edit_chan_slug = RwSignal::new(None::<String>);
    let edit_chan_name = RwSignal::new(String::new());
    let edit_chan_desc = RwSignal::new(String::new());
    let edit_chan_icon = RwSignal::new("hash".to_string());
    let edit_chan_error = RwSignal::new(None::<String>);
    let edit_chan_saving = RwSignal::new(false);
    let edit_backdrop_pressed = StoredValue::new(false);
    let edit_return_focus_id = StoredValue::new(String::new());

    // Moderation & Audit state
    let users_list = RwSignal::new(Vec::<UserSummary>::new());
    let mutes_list = RwSignal::new(Vec::<UserMute>::new());
    let bans_list = RwSignal::new(Vec::<UserBan>::new());
    let reports_status = RwSignal::new(ReportStatus::Open);
    let reports_list = RwSignal::new(Vec::<AdminMessageReport>::new());
    let resolving_report_id = RwSignal::new(None::<String>);
    let report_suspend_id = RwSignal::new(None::<String>);
    let report_suspend_hours = RwSignal::new("24".to_string());
    let report_suspend_reason = RwSignal::new(String::new());
    let audit_list = RwSignal::new(Vec::<AdminAuditEntry>::new());
    let mod_loading = RwSignal::new(false);
    let mod_error = RwSignal::new(None::<String>);
    let mod_failed = RwSignal::new(Vec::<ModerationList>::new());
    let mute_user_id = RwSignal::new(String::new());
    let mute_minutes = RwSignal::new(60i64);
    let mute_reason = RwSignal::new(String::new());
    let mute_saving = RwSignal::new(false);
    let ban_user_id = RwSignal::new(String::new());
    let ban_hours = RwSignal::new("24".to_string());
    let ban_reason = RwSignal::new(String::new());
    let ban_saving = RwSignal::new(false);
    let confirm_purge = RwSignal::new(false);
    let purging_user = RwSignal::new(false);

    // Backups & Alerts state
    let backups_data = RwSignal::new(None::<BackupStatusResponse>);
    let ops_status = RwSignal::new(None::<OpsStatusResponse>);
    let ops_status_error = RwSignal::new(None::<String>);
    let ops_loading = RwSignal::new(false);
    let ops_error = RwSignal::new(None::<String>);
    let backup_running = RwSignal::new(false);
    let alert_testing = RwSignal::new(false);
    let alert_test_result = RwSignal::new(None::<AlertTestResponse>);

    // YouTube engine health (Pulse) & per-member YouTube access (Moderation)
    let tube_health = RwSignal::new(None::<TubeAdminHealthResponse>);
    let tube_health_error = RwSignal::new(None::<String>);
    // A server without the YouTube engine answers 404: the panel stays hidden.
    let tube_health_missing = RwSignal::new(false);
    // A memo: a refresh that changes nothing must not rebuild the panel and its account form.
    let tube_health_shown = Memo::new(move |_| !tube_health_missing.get());
    let tube_health_loaded = Memo::new(move |_| tube_health.with(Option::is_some));
    let tube_canary_running = RwSignal::new(false);
    let tube_reset_running = RwSignal::new(false);
    let tube_users = RwSignal::new(None::<Vec<TubeAdminUserRow>>);
    let tube_users_error = RwSignal::new(None::<String>);
    let tube_users_loading = RwSignal::new(false);
    let tube_toggling_user = RwSignal::new(None::<String>);

    // Music engine health & cache administration (Pulse)
    let music_health = RwSignal::new(None::<MusicAdminHealthPayload>);
    let music_health_error = RwSignal::new(None::<String>);
    // A server without the Music admin routes answers 404: the panel stays hidden.
    let music_health_missing = RwSignal::new(false);
    let music_health_loaded = Memo::new(move |_| music_health.with(Option::is_some));
    let music_canary_running = RwSignal::new(false);
    let music_purge_running = RwSignal::new(false);

    let load_music_health = move |silent: bool| {
        if !silent {
            let _ = music_health_error.try_set(None);
        }
        spawn_local(async move {
            match api_get::<MusicAdminHealthPayload>("/api/hub/admin/music/health").await {
                Ok(health) => {
                    let _ = music_health_missing.try_set(false);
                    let _ = music_health_error.try_set(None);
                    let _ = music_health.try_set(Some(health));
                }
                Err(err) if err.status == 404 => {
                    let _ = music_health_missing.try_set(true);
                }
                Err(err) => {
                    if !silent {
                        let _ = music_health_error.try_set(Some(err.message));
                    }
                }
            }
        });
    };

    let load_tube_health = move |silent: bool| {
        if !silent {
            let _ = tube_health_error.try_set(None);
        }
        spawn_local(async move {
            match api_get::<TubeAdminHealthResponse>("/api/hub/admin/tube/health").await {
                Ok(health) => {
                    let _ = tube_health_missing.try_set(false);
                    let _ = tube_health_error.try_set(None);
                    let _ = tube_health.try_set(Some(health));
                }
                Err(err) if err.status == 404 => {
                    let _ = tube_health_missing.try_set(true);
                }
                Err(err) => {
                    if !silent {
                        let _ = tube_health_error.try_set(Some(err.message));
                    }
                }
            }
        });
    };

    let run_tube_canary = move || {
        if tube_canary_running.get_untracked() {
            return;
        }
        tube_canary_running.set(true);
        spawn_local(async move {
            let res = api_post_empty::<serde_json::Value>("/api/hub/admin/tube/canary").await;
            let _ = tube_canary_running.try_set(false);
            let outcome = match res {
                Ok(body) => {
                    let health =
                        serde_json::from_value::<TubeAdminHealthResponse>(body.clone()).ok();
                    let outcome = tube_canary_outcome(&body)
                        .or_else(|| health.as_ref().and_then(|h| h.last_canary_ok));
                    let detail_err = tube_canary_error(&body)
                        .or_else(|| health.as_ref().and_then(|h| h.last_canary_error.clone()));
                    match health {
                        Some(h) => {
                            let _ = tube_health.try_set(Some(h));
                        }
                        None => load_tube_health(true),
                    }
                    Ok((outcome, detail_err))
                }
                // An empty body still means the canary ran.
                Err(err) if err.code == "decode_error" => {
                    load_tube_health(true);
                    Ok((None, None))
                }
                Err(err) => Err(err.message),
            };
            match outcome {
                Ok((Some(true), _)) => ctx.show_toast("ok", "YouTube live canary passed."),
                Ok((Some(false), Some(reason))) => {
                    ctx.show_toast("bad", format!("YouTube live canary failed: {reason}"))
                }
                Ok((Some(false), None)) => ctx.show_toast(
                    "bad",
                    "YouTube live canary failed. Check client health in the YouTube Engine panel.",
                ),
                Ok((None, _)) => ctx.show_toast("ok", "YouTube live canary finished."),
                Err(message) => ctx.show_toast("bad", message),
            }
        });
    };

    let reset_tube_cooldowns = move || {
        if tube_reset_running.get_untracked() {
            return;
        }
        tube_reset_running.set(true);
        spawn_local(async move {
            let res = api_post_empty::<TubeAdminHealthResponse>("/api/hub/admin/tube/reset").await;
            let _ = tube_reset_running.try_set(false);
            match res {
                Ok(health) => {
                    let _ = tube_health.try_set(Some(health));
                    load_music_health(true);
                    ctx.show_toast("ok", "YouTube client and RSS cooldowns cleared.");
                }
                Err(err) if err.code == "decode_error" => {
                    load_tube_health(true);
                    load_music_health(true);
                    ctx.show_toast("ok", "YouTube cooldowns cleared.");
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let run_music_canary = move || {
        if music_canary_running.get_untracked() {
            return;
        }
        music_canary_running.set(true);
        spawn_local(async move {
            let res =
                api_post_empty::<MusicAdminCanaryResponse>("/api/hub/admin/music/canary").await;
            let _ = music_canary_running.try_set(false);
            match res {
                Ok(report) => {
                    load_music_health(true);
                    load_tube_health(true);
                    if report.ok {
                        let msg = match report
                            .detail
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            Some(detail) => format!(
                                "Music canary passed ({} ms · {detail}).",
                                report.latency_ms
                            ),
                            None => format!("Music canary passed ({} ms).", report.latency_ms),
                        };
                        ctx.show_toast("ok", msg);
                    } else {
                        let reason = report
                            .detail
                            .as_deref()
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("Check client health in the Music Engine panel.");
                        ctx.show_toast("bad", format!("Music canary failed: {reason}"));
                    }
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let purge_music_cache = move || {
        if music_purge_running.get_untracked() {
            return;
        }
        music_purge_running.set(true);
        spawn_local(async move {
            let res =
                api_post_empty::<MusicAdminCachePurgeResponse>("/api/hub/admin/music/cache/purge")
                    .await;
            let _ = music_purge_running.try_set(false);
            match res {
                Ok(purged) => {
                    load_music_health(true);
                    let msg = if purged.removed_entries == 0 {
                        "Music caches are already empty.".to_string()
                    } else {
                        format!(
                            "Purged {} cached Music entr{} ({} freed).",
                            purged.removed_entries,
                            if purged.removed_entries == 1 {
                                "y"
                            } else {
                                "ies"
                            },
                            format_cache_bytes(purged.freed_bytes),
                        )
                    };
                    ctx.show_toast("ok", msg);
                }
                Err(err) => ctx.show_toast("bad", err.message),
            }
        });
    };

    let load_tube_users = move || {
        let _ = tube_users_loading.try_set(true);
        spawn_local(async move {
            let res = api_get::<TubeUsersPayload>("/api/hub/admin/tube/users").await;
            let _ = tube_users_loading.try_set(false);
            match res {
                Ok(payload) => {
                    let _ = tube_users_error.try_set(None);
                    let _ = tube_users.try_set(Some(payload.into_rows()));
                }
                Err(err) if err.status == 404 => {
                    let _ = tube_users_error.try_set(None);
                    let _ = tube_users.try_set(None);
                }
                Err(err) => {
                    let _ = tube_users_error.try_set(Some(err.message));
                }
            }
        });
    };

    let toggle_tube_access = move |user_id: String, name: String, enable: bool| {
        if tube_toggling_user.get_untracked().is_some() {
            return;
        }
        tube_toggling_user.set(Some(user_id.clone()));
        spawn_local(async move {
            let url = format!(
                "/api/hub/admin/tube/users/{}",
                encode_uri_component(&user_id)
            );
            let req = TubeAccessUpdateRequest { enabled: enable };
            let res = api_patch::<TubeAccessUpdateRequest, serde_json::Value>(&url, &req).await;
            let _ = tube_toggling_user.try_set(None);
            let saved = match res {
                Ok(body) => serde_json::from_value::<TubeAdminUserRow>(body)
                    .map(|row| row.tube_enabled)
                    .unwrap_or(enable),
                Err(err) if err.code == "decode_error" => enable,
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                    return;
                }
            };
            let _ = tube_users.try_update(|rows| {
                if let Some(rows) = rows.as_mut() {
                    for row in rows.iter_mut().filter(|r| r.user_id == user_id) {
                        row.tube_enabled = saved;
                    }
                }
            });
            ctx.show_toast("ok", tube_access_toast(&name, saved));
        });
    };

    let load_pulse = move |silent: bool| {
        let Some(canceler) = pulse_canceler.try_get_value() else {
            return;
        };
        if !silent {
            let _ = pulse_loading.try_set(true);
        }
        let _ = pulse_error.try_set(None);
        spawn_local(async move {
            let Some(res) =
                get_json_cancellable::<AdminLivePulseResponse>("/api/hub/admin/pulse", &canceler)
                    .await
            else {
                return;
            };
            let _ = pulse_loading.try_set(false);
            match res {
                Ok(data) => {
                    let _ = pulse_data.try_set(Some(data));
                }
                Err(err) => {
                    if !silent {
                        let _ = pulse_error.try_set(Some(err.message));
                    }
                }
            }
        });
    };

    let load_insights = move |days: i64| {
        let Some(canceler) = insights_canceler.try_get_value() else {
            return;
        };
        let _ = insights_loading.try_set(true);
        let _ = insights_error.try_set(None);
        spawn_local(async move {
            let url = format!("/api/hub/admin/insights?days={days}");
            let Some(res) = get_json_cancellable::<UsageInsightsResponse>(&url, &canceler).await
            else {
                return;
            };
            let _ = insights_loading.try_set(false);
            match res {
                Ok(data) => {
                    let _ = insights_data.try_set(Some(data));
                }
                Err(err) => {
                    let _ = insights_error.try_set(Some(err.message));
                }
            }
        });
    };

    let load_channels = move || {
        chan_loading.try_set(true);
        chan_error.try_set(None);
        spawn_local(async move {
            let res = api_get::<AdminChannelsResponse>("/api/hub/admin/channels").await;
            let _ = chan_loading.try_set(false);
            match res {
                Ok(data) => {
                    chan_max_active.try_set(data.max_active);
                    admin_channels.try_set(data.channels);
                }
                Err(err) => {
                    chan_error.try_set(Some(err.message));
                }
            }
        });
    };

    let load_moderation = move || {
        mod_loading.try_set(true);
        mod_error.try_set(None);
        let status_param = reports_status.get_untracked().as_str();
        let reports_url = format!("/api/hub/admin/reports?status={status_param}&limit=50");
        spawn_local(async move {
            let (u_res, m_res, b_res, r_res, a_res) = futures::join!(
                api_get::<Vec<UserSummary>>("/api/hub/admin/users"),
                api_get::<Vec<UserMute>>("/api/hub/admin/mutes"),
                api_get::<Vec<UserBan>>("/api/hub/admin/bans"),
                api_get::<AdminReportsResponse>(&reports_url),
                api_get::<Vec<AdminAuditEntry>>("/api/hub/admin/audit?limit=40"),
            );
            let _ = mod_loading.try_set(false);
            let failed: Vec<(ModerationList, String)> = [
                (ModerationList::Members, u_res.as_ref().err()),
                (ModerationList::Reports, r_res.as_ref().err()),
                (ModerationList::Suspensions, b_res.as_ref().err()),
                (ModerationList::Timeouts, m_res.as_ref().err()),
                (ModerationList::Audit, a_res.as_ref().err()),
            ]
            .into_iter()
            .filter_map(|(list, err)| Some((list, err?.message.clone())))
            .collect();
            if let Some(message) = moderation_load_error(&failed) {
                mod_error.try_set(Some(message));
            }
            mod_failed.try_set(failed.into_iter().map(|(list, _)| list).collect());
            if let Ok(list) = u_res {
                let first_target = list
                    .iter()
                    .find(|u| !u.is_admin && u.id != "system-mchub-bot")
                    .map(|u| u.id.clone())
                    .unwrap_or_default();
                if mute_user_id
                    .try_get_untracked()
                    .is_some_and(|v| v.is_empty())
                    && !first_target.is_empty()
                {
                    mute_user_id.try_set(first_target.clone());
                }
                if ban_user_id
                    .try_get_untracked()
                    .is_some_and(|v| v.is_empty())
                    && !first_target.is_empty()
                {
                    ban_user_id.try_set(first_target);
                }
                users_list.try_set(list);
            }
            if let Ok(mutes) = m_res {
                mutes_list.try_set(mutes);
            }
            if let Ok(bans) = b_res {
                bans_list.try_set(bans);
            }
            if let Ok(rep) = r_res {
                let _ = ctx.open_reports_count.try_set(rep.open_count);
                reports_list.try_set(rep.reports);
            }
            if let Ok(audit) = a_res {
                audit_list.try_set(audit);
            }
        });
    };

    // Keep open Moderation queue synchronized live when new reports arrive or resolve.
    Effect::new(move |_| {
        let should_reload = ctx.ws_event.with(|ev| {
            matches!(
                ev,
                Some((_, WsServerEvent::ModerationReportsUpdated { .. }))
            )
        });
        if should_reload && open.get_untracked() && active_tab.get_untracked() == OpsTab::Moderation
        {
            load_moderation();
        }
    });

    let apply_ops_status = move |res: Result<OpsStatusResponse, ApiErr>| match res {
        Ok(status) => {
            ops_status_error.try_set(None);
            ops_status.try_set(Some(status));
        }
        Err(err) => {
            ops_status_error.try_set(Some(err.message));
        }
    };

    let load_backups_and_ops = move || {
        ops_loading.try_set(true);
        ops_error.try_set(None);
        ops_status_error.try_set(None);
        spawn_local(async move {
            let (b_res, o_res) = futures::join!(
                api_get::<BackupStatusResponse>("/api/hub/admin/backups"),
                api_get::<OpsStatusResponse>("/api/hub/admin/ops-status"),
            );
            let _ = ops_loading.try_set(false);
            match b_res {
                Ok(b) => {
                    backups_data.try_set(Some(b));
                }
                Err(err) => {
                    ops_error.try_set(Some(err.message));
                }
            }
            apply_ops_status(o_res);
        });
    };

    // Fetch active tab & run 10s Live Pulse polling only while open on Pulse tab.
    Effect::new(move |_| {
        let is_open = open.get();
        let tab = active_tab.get();
        if tab != OpsTab::Updates {
            dismiss_subconfirm.set(None);
        }
        if tab != OpsTab::Pulse {
            confirm_stop_handle.set(None);
            pulse_action_error.set(None);
        }
        let gen = pulse_gen.get_untracked().wrapping_add(1);
        pulse_gen.set(gen);

        if !is_open || tab != OpsTab::Pulse {
            let _ = pulse_canceler.try_with_value(RequestCanceler::abort);
            let _ = pulse_loading.try_set(false);
        }
        if !is_open || tab != OpsTab::Insights {
            let _ = insights_canceler.try_with_value(RequestCanceler::abort);
            let _ = insights_loading.try_set(false);
        }

        if !is_open {
            return;
        }
        match tab {
            OpsTab::Pulse => {
                load_pulse(false);
                load_tube_health(false);
                load_music_health(false);
                spawn_local(async move {
                    let mut tick = 0u32;
                    loop {
                        TimeoutFuture::new(10_000).await;
                        if pulse_gen.try_get_untracked() != Some(gen)
                            || !open.try_get_untracked().unwrap_or(false)
                            || active_tab.try_get_untracked() != Some(OpsTab::Pulse)
                        {
                            break;
                        }
                        if is_document_hidden() {
                            continue;
                        }
                        load_pulse(true);
                        // YouTube and Music engine health change slowly: refresh every 30s.
                        tick = tick.wrapping_add(1);
                        if tick.is_multiple_of(3) {
                            if !tube_health_missing.get_untracked() {
                                load_tube_health(true);
                            }
                            if !music_health_missing.get_untracked() {
                                load_music_health(true);
                            }
                        }
                    }
                });
            }
            OpsTab::Insights => {
                load_insights(insights_days.get_untracked());
            }
            OpsTab::Channels => {
                load_channels();
            }
            OpsTab::Moderation => {
                load_moderation();
                load_tube_users();
            }
            OpsTab::Backups => {
                load_backups_and_ops();
            }
            OpsTab::Updates => {}
        }
    });

    // Manage dialog focus on open/close: move focus into drawer and restore to opener.
    Effect::new(move |prev: Option<bool>| {
        let is_open = open.get();
        if is_open && prev != Some(true) {
            if let Some(active) = web_sys::window()
                .and_then(|w| w.document())
                .and_then(|d| d.active_element())
            {
                let inside_drawer = active
                    .closest(&format!("#{OPS_DRAWER_ID}"))
                    .ok()
                    .flatten()
                    .is_some();
                if !inside_drawer {
                    opener_id.set_value(active.id());
                    opener_el.set_value(active.dyn_into::<web_sys::HtmlElement>().ok());
                }
            }
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if open.try_get_untracked().unwrap_or(false) {
                    focus_by_id(OPS_CLOSE_ID);
                }
            });
        } else if !is_open && prev == Some(true) {
            let saved_el = opener_el.try_get_value().flatten();
            let saved_id = opener_id.try_get_value().unwrap_or_default();
            opener_el.try_set_value(None);
            opener_id.try_set_value(String::new());
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if let Some(el) = saved_el {
                    if el.is_connected() && el.get_bounding_client_rect().width() > 0.0 {
                        let _ = el.focus();
                        return;
                    }
                }
                if !saved_id.is_empty() {
                    focus_by_id(&saved_id);
                } else {
                    focus_by_id("header-admin-ops-btn");
                }
            });
        }
        is_open
    });

    // Refresh Channels list if another admin updates channels while the tab is open.
    let initial_chan_ws_seq = ctx.ws_event.get_untracked().map(|(s, _)| s).unwrap_or(0);
    let last_chan_ws_seq = RwSignal::new(initial_chan_ws_seq);
    Effect::new(move |_| {
        let Some((seq, ev)) = ctx.ws_event.get() else {
            return;
        };
        if seq <= last_chan_ws_seq.get_untracked() {
            return;
        }
        last_chan_ws_seq.set(seq);
        if matches!(ev, WsServerEvent::ChannelsUpdated { .. })
            && open.get_untracked()
            && active_tab.get_untracked() == OpsTab::Channels
        {
            load_channels();
        }
    });

    // Close nested edit/confirm states whenever the drawer closes.
    Effect::new(move |_| {
        if !open.get() {
            edit_chan_slug.set(None);
            confirm_archive.set(None);
            confirm_stop_handle.set(None);
            dismiss_subconfirm.set(None);
        }
    });

    // Clear stale stop-handle confirmation if the target handle ends naturally during a Live Pulse refresh.
    Effect::new(move |_| {
        let ids = pulse_native_handle_ids.get();
        let in_flight = stopping_handle_id.get_untracked().is_some();
        let stale = confirm_stop_handle
            .with_untracked(|cur| should_clear_stale_stop_confirm(cur.as_deref(), &ids, in_flight));
        if stale {
            confirm_stop_handle.set(None);
        }
    });

    // Manage focus for the nested Edit Channel dialog: focus first input on open, restore to Edit button on close.
    Effect::new(move |prev: Option<Option<String>>| {
        let cur = edit_chan_slug.get();
        if cur.is_some() && prev.as_ref().is_none_or(Option::is_none) {
            spawn_local(async move {
                TimeoutFuture::new(0).await;
                if edit_chan_slug.try_get_untracked().flatten().is_some() {
                    focus_by_id(EDIT_CHAN_NAME_ID);
                }
            });
        } else if cur.is_none() && prev.as_ref().is_some_and(Option::is_some) {
            let target_id = edit_return_focus_id.try_get_value().unwrap_or_default();
            edit_return_focus_id.try_set_value(String::new());
            if !target_id.is_empty() && open.get_untracked() {
                spawn_local(async move {
                    TimeoutFuture::new(0).await;
                    if open.try_get_untracked().unwrap_or(false) {
                        focus_by_id(&target_id);
                    }
                });
            }
        }
        cur
    });

    // Global Escape close & modal focus trap while Ops drawer is open (non-passive so preventDefault is legal).
    if let Some(doc) = web_sys::window().and_then(|w| w.document()) {
        let listener = EventListener::new_with_options(
            &doc,
            "keydown",
            EventListenerOptions::enable_prevent_default(),
            move |ev| {
                let Some(ke) = ev.dyn_ref::<web_sys::KeyboardEvent>() else {
                    return;
                };
                if !open.try_get_untracked().unwrap_or(false) {
                    return;
                }
                let edit_open = edit_chan_slug.try_get_untracked().flatten().is_some();
                if ke.key() == "Escape" {
                    ke.prevent_default();
                    let stop_escape = pulse_native_handle_ids
                        .try_with_untracked(|ids| {
                            let confirm_id = confirm_stop_handle.try_get_untracked().flatten();
                            let in_flight =
                                stopping_handle_id.try_get_untracked().flatten().is_some();
                            decide_stop_confirm_escape(confirm_id.as_deref(), ids, in_flight)
                        })
                        .unwrap_or(StopConfirmEscapeAction::FallThrough);
                    if edit_open {
                        edit_chan_slug.try_set(None);
                    } else if confirm_archive.try_get_untracked().flatten().is_some() {
                        confirm_archive.try_set(None);
                    } else if stop_escape == StopConfirmEscapeAction::Dismiss {
                        confirm_stop_handle.try_set(None);
                    } else if stop_escape == StopConfirmEscapeAction::WaitInFlight {
                        // Keep busy confirmation bar mounted while stop request completes.
                    } else if let Some(cb) = dismiss_subconfirm.try_get_untracked().flatten() {
                        let _ = cb.try_run(());
                    } else {
                        open.try_set(false);
                    }
                } else if ke.key() == "Tab" {
                    if edit_open {
                        crate::dialog::trap_tab_in_id(ke, EDIT_CHAN_DIALOG_ID);
                    } else {
                        crate::dialog::trap_tab_in_id(ke, OPS_DRAWER_ID);
                    }
                }
            },
        );
        let listener_holder = StoredValue::new_local(Some(listener));
        let visibility_listener = EventListener::new(&doc, "visibilitychange", move |_| {
            if !is_document_hidden()
                && open.try_get_untracked().unwrap_or(false)
                && active_tab.try_get_untracked() == Some(OpsTab::Pulse)
            {
                let silent = pulse_data
                    .try_with_untracked(Option::is_some)
                    .unwrap_or(false);
                load_pulse(silent);
            }
        });
        let visibility_holder = StoredValue::new_local(Some(visibility_listener));
        on_cleanup(move || {
            listener_holder.set_value(None);
            visibility_holder.set_value(None);
        });
    }

    let create_channel = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if chan_saving.get_untracked() {
            return;
        }
        let name = new_chan_name.get_untracked().trim().to_string();
        let description = new_chan_desc.get_untracked().trim().to_string();
        let icon = new_chan_icon.get_untracked();
        if name.is_empty() {
            chan_error.set(Some("Enter a channel name.".to_string()));
            return;
        }
        chan_saving.set(true);
        chan_error.set(None);
        let req = CreateChannelRequest {
            name,
            description,
            icon,
        };
        spawn_local(async move {
            let res =
                api_post::<CreateChannelRequest, ChannelSummary>("/api/hub/admin/channels", &req)
                    .await;
            let _ = chan_saving.try_set(false);
            match res {
                Ok(created) => {
                    new_chan_name.try_set(String::new());
                    new_chan_desc.try_set(String::new());
                    new_chan_icon.try_set("hash".to_string());
                    ctx.show_toast("ok", format!("Created channel {}.", created.name));
                    load_channels();
                }
                Err(err) => {
                    chan_error.try_set(Some(err.message));
                }
            }
        });
    };

    let move_channel = move |slug: String, delta: isize| {
        if chan_saving.get_untracked() {
            return;
        }
        let mut active_slugs: Vec<String> = admin_channels
            .get_untracked()
            .into_iter()
            .filter(|c| !c.is_archived())
            .map(|c| c.slug)
            .collect();
        let Some(pos) = active_slugs.iter().position(|s| s == &slug) else {
            return;
        };
        let target = pos as isize + delta;
        if target < 0 || (target as usize) >= active_slugs.len() {
            return;
        }
        active_slugs.swap(pos, target as usize);
        chan_saving.set(true);
        chan_error.set(None);
        let req = ReorderChannelsRequest {
            slugs: active_slugs,
        };
        spawn_local(async move {
            let res = api_post::<ReorderChannelsRequest, AdminChannelsResponse>(
                "/api/hub/admin/channels/reorder",
                &req,
            )
            .await;
            let _ = chan_saving.try_set(false);
            match res {
                Ok(data) => {
                    chan_max_active.try_set(data.max_active);
                    admin_channels.try_set(data.channels);
                }
                Err(err) => {
                    chan_error.try_set(Some(err.message));
                }
            }
        });
    };

    let open_edit_channel = move |ch: ChannelSummary| {
        edit_return_focus_id.set_value(format!("admin-chan-edit-btn-{}", ch.slug));
        edit_chan_name.set(ch.name);
        edit_chan_desc.set(ch.description);
        edit_chan_icon.set(ch.icon);
        edit_chan_error.set(None);
        edit_chan_slug.set(Some(ch.slug));
    };

    let save_channel_edit = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if edit_chan_saving.get_untracked() {
            return;
        }
        let Some(slug) = edit_chan_slug.get_untracked() else {
            return;
        };
        let name = edit_chan_name.get_untracked().trim().to_string();
        if name.is_empty() {
            edit_chan_error.set(Some("Channel name cannot be empty.".to_string()));
            return;
        }
        let description = edit_chan_desc.get_untracked().trim().to_string();
        let icon = edit_chan_icon.get_untracked();
        edit_chan_saving.set(true);
        edit_chan_error.set(None);
        let req = UpdateChannelRequest {
            name: Some(name),
            description: Some(description),
            icon: Some(icon),
            archived: None,
        };
        spawn_local(async move {
            let url = format!("/api/hub/admin/channels/{}", encode_uri_component(&slug));
            let res = api_patch::<UpdateChannelRequest, ChannelSummary>(&url, &req).await;
            let _ = edit_chan_saving.try_set(false);
            match res {
                Ok(updated) => {
                    edit_chan_slug.try_set(None);
                    ctx.show_toast("ok", format!("Updated {}.", updated.name));
                    load_channels();
                }
                Err(err) => {
                    edit_chan_error.try_set(Some(err.message));
                }
            }
        });
    };

    let set_channel_archived = move |slug: String, archived: bool| {
        if chan_saving.get_untracked() {
            return;
        }
        chan_saving.set(true);
        chan_error.set(None);
        confirm_archive.set(None);
        let req = UpdateChannelRequest {
            archived: Some(archived),
            ..Default::default()
        };
        spawn_local(async move {
            let url = format!("/api/hub/admin/channels/{}", encode_uri_component(&slug));
            let res = api_patch::<UpdateChannelRequest, ChannelSummary>(&url, &req).await;
            let _ = chan_saving.try_set(false);
            match res {
                Ok(updated) => {
                    let msg = if archived {
                        format!("Archived {}.", updated.name)
                    } else {
                        format!("Restored {}.", updated.name)
                    };
                    ctx.show_toast("ok", msg);
                    load_channels();
                }
                Err(err) => {
                    chan_error.try_set(Some(err.message));
                }
            }
        });
    };

    let apply_mute = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        if mute_saving.get_untracked() {
            return;
        }
        let target_uid = mute_user_id.get_untracked();
        if target_uid.trim().is_empty() {
            mod_error.set(Some("Select a user to timeout.".to_string()));
            return;
        }
        let reason_raw = mute_reason.get_untracked().trim().to_string();
        let req = CreateMuteRequest {
            user_id: target_uid,
            duration_minutes: mute_minutes.get_untracked(),
            reason: (!reason_raw.is_empty()).then_some(reason_raw),
        };
        mute_saving.set(true);
        mod_error.set(None);
        spawn_local(async move {
            let res = api_post::<CreateMuteRequest, UserMute>("/api/hub/admin/mutes", &req).await;
            let _ = mute_saving.try_set(false);
            match res {
                Ok(created) => {
                    mute_reason.try_set(String::new());
                    ctx.show_toast(
                        "ok",
                        format!("Timed out {} in Chat", created.user.display_name),
                    );
                    load_moderation();
                }
                Err(err) => {
                    mod_error.try_set(Some(err.message));
                }
            }
        });
    };

    let remove_mute = move |uid: String| {
        spawn_local(async move {
            let url = format!("/api/hub/admin/mutes/{}", encode_uri_component(&uid));
            match api_delete::<serde_json::Value>(&url).await {
                Ok(_) => {
                    ctx.show_toast("ok", "Chat timeout removed");
                    load_moderation();
                }
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                }
            }
        });
    };

    let resolve_report = move |report_id: String,
                               action: ReportResolveAction,
                               mute_hours: Option<i64>| {
        if resolving_report_id.get_untracked().is_some() {
            return;
        }
        resolving_report_id.set(Some(report_id.clone()));
        mod_error.set(None);
        spawn_local(async move {
            let url = format!(
                "/api/hub/admin/reports/{}/resolve",
                encode_uri_component(&report_id)
            );
            let req = ResolveMessageReportRequest { action, mute_hours };
            let res =
                api_post::<ResolveMessageReportRequest, ResolveMessageReportResponse>(&url, &req)
                    .await;
            let _ = resolving_report_id.try_set(None);
            match res {
                Ok(done) => {
                    let _ = ctx.open_reports_count.try_set(done.open_count);
                    let _ = report_suspend_id.try_set(None);
                    let toast_msg = match action {
                        ReportResolveAction::Dismiss => "Report dismissed.",
                        ReportResolveAction::DeleteMessage => {
                            "Message deleted and report resolved."
                        }
                        ReportResolveAction::MuteAuthor => "Author timed out and report resolved.",
                    };
                    ctx.show_toast("ok", toast_msg);
                    load_moderation();
                }
                Err(err) => {
                    mod_error.try_set(Some(err.message));
                }
            }
        });
    };

    let submit_ban_for =
        move |target_uid: String, hours_raw: String, reason_raw: String, clear_main_form: bool| {
            if ban_saving.get_untracked() {
                return;
            }
            if target_uid.trim().is_empty() {
                mod_error.set(Some("Select a member to suspend.".to_string()));
                return;
            }
            let clean_reason = reason_raw.trim().to_string();
            if clean_reason.is_empty() {
                mod_error.set(Some(
                    "Enter a reason for suspending this account.".to_string(),
                ));
                return;
            }
            let hours = if hours_raw.trim().is_empty() {
                None
            } else {
                hours_raw.trim().parse::<i64>().ok()
            };
            let req = CreateBanRequest {
                user_id: target_uid,
                reason: clean_reason,
                hours,
            };
            ban_saving.set(true);
            mod_error.set(None);
            spawn_local(async move {
                let res = api_post::<CreateBanRequest, UserBan>("/api/hub/admin/bans", &req).await;
                let _ = ban_saving.try_set(false);
                match res {
                    Ok(created) => {
                        if clear_main_form {
                            let _ = ban_reason.try_set(String::new());
                        }
                        let _ = report_suspend_id.try_set(None);
                        let _ = report_suspend_reason.try_set(String::new());
                        ctx.show_toast(
                            "ok",
                            format!(
                                "Suspended {}",
                                clean_display_name(&created.user.display_name)
                            ),
                        );
                        load_moderation();
                    }
                    Err(err) => {
                        mod_error.try_set(Some(err.message));
                    }
                }
            });
        };

    let apply_ban = move |ev: leptos::ev::SubmitEvent| {
        ev.prevent_default();
        submit_ban_for(
            ban_user_id.get_untracked(),
            ban_hours.get_untracked(),
            ban_reason.get_untracked(),
            true,
        );
    };

    let remove_ban = move |uid: String| {
        spawn_local(async move {
            let url = format!("/api/hub/admin/bans/{}", encode_uri_component(&uid));
            match api_delete::<serde_json::Value>(&url).await {
                Ok(_) => {
                    ctx.show_toast("ok", "Account suspension lifted.");
                    load_moderation();
                }
                Err(err) => {
                    ctx.show_toast("bad", err.message);
                }
            }
        });
    };

    let purge_selected_user_messages = move |_| {
        if purging_user.get_untracked() {
            return;
        }
        let target_uid = ban_user_id.get_untracked();
        if target_uid.trim().is_empty() {
            mod_error.set(Some("Select a member first.".to_string()));
            return;
        }
        purging_user.set(true);
        mod_error.set(None);
        spawn_local(async move {
            let url = format!(
                "/api/hub/admin/users/{}/purge-messages",
                encode_uri_component(&target_uid)
            );
            let res = api_post_empty::<PurgeUserMessagesResponse>(&url).await;
            let _ = purging_user.try_set(false);
            let _ = confirm_purge.try_set(false);
            match res {
                Ok(done) => {
                    let msg = match done.deleted_count {
                        0 => "No chat messages found to delete for that member.".to_string(),
                        1 => "Deleted 1 chat message.".to_string(),
                        n => format!("Deleted {n} chat messages."),
                    };
                    ctx.show_toast("ok", msg);
                    load_moderation();
                }
                Err(err) => {
                    mod_error.try_set(Some(err.message));
                }
            }
        });
    };

    let stop_native_handle = move |handle_id: String| {
        if stopping_handle_id.get_untracked().is_some() {
            return;
        }
        stopping_handle_id.set(Some(handle_id.clone()));
        pulse_action_error.set(None);
        spawn_local(async move {
            let url = stop_native_handle_url(&handle_id);
            let res = api_post_empty::<StopNativePlayerHandleResponse>(&url).await;
            let _ = stopping_handle_id.try_set(None);
            let _ = confirm_stop_handle.try_set(None);
            match res {
                Ok(done) => {
                    let msg = format!("Stopped native stream for {}.", done.media_title);
                    let _ = pulse_action_status.try_set(Some(msg.clone()));
                    ctx.show_toast("ok", msg);
                    load_pulse(true);
                }
                Err(err) => {
                    let _ = pulse_action_error.try_set(Some(err.message));
                }
            }
        });
    };

    let run_backup_now = move |_| {
        if backup_running.get_untracked() {
            return;
        }
        backup_running.set(true);
        ops_error.set(None);
        spawn_local(async move {
            let res = api_post_empty::<BackupFileInfo>("/api/hub/admin/backups/run").await;
            let _ = backup_running.try_set(false);
            match res {
                Ok(info) => {
                    let s3_enabled = backups_data
                        .try_with_untracked(|b| b.as_ref().is_some_and(|st| st.s3.enabled))
                        .unwrap_or(false);
                    ctx.show_toast("ok", format!("Saved {}", info.filename));
                    load_backups_and_ops();
                    if s3_enabled {
                        spawn_local(async move {
                            TimeoutFuture::new(1_500).await;
                            if open.try_get_untracked().unwrap_or(false)
                                && active_tab.try_get_untracked() == Some(OpsTab::Backups)
                            {
                                load_backups_and_ops();
                            }
                        });
                    }
                }
                Err(err) => {
                    ops_error.try_set(Some(err.message));
                }
            }
        });
    };

    let run_test_alert = move |_| {
        if alert_testing.get_untracked() {
            return;
        }
        alert_testing.set(true);
        alert_test_result.set(None);
        spawn_local(async move {
            let res = api_post_empty::<AlertTestResponse>("/api/hub/admin/alerts/test").await;
            let _ = alert_testing.try_set(false);
            match res {
                Ok(r) => {
                    alert_test_result.try_set(Some(r));
                    apply_ops_status(
                        api_get::<OpsStatusResponse>("/api/hub/admin/ops-status").await,
                    );
                }
                Err(err) => {
                    ops_error.try_set(Some(err.message));
                }
            }
        });
    };

    view! {
        <Show when=move || open.get()>
            <div
                class="mh-backdrop"
                on:pointerdown=move |ev| {
                    let on_bg = ev
                        .target()
                        .zip(ev.current_target())
                        .is_some_and(|(a, b)| a == b);
                    backdrop_pressed.set_value(on_bg);
                }
                on:click=move |ev| {
                    let on_bg = ev
                        .target()
                        .zip(ev.current_target())
                        .is_some_and(|(a, b)| a == b);
                    let pressed = backdrop_pressed.get_value();
                    backdrop_pressed.set_value(false);
                    if on_bg && pressed {
                        open.set(false);
                    }
                }
            >
                <div
                    id="admin-ops-drawer"
                    class="mh-drawer mh-ops-drawer"
                    role="dialog"
                    aria-modal="true"
                    aria-labelledby="admin-ops-title"
                    tabindex="-1"
                >
                    <div class="mh-dialog-head">
                        <div class="mh-dialog-head-copy">
                            <h2 id="admin-ops-title" class="mh-dialog-title">
                                "Admin Operations"
                            </h2>
                            <p class="mh-dialog-sub">
                                "Live streams, insights, channels, moderation, backups & updates."
                            </p>
                        </div>
                        <button
                            id="admin-ops-close"
                            type="button"
                            class="af-v2-icon-btn"
                            data-variant="ghost"
                            aria-label="Close Admin Operations"
                            on:click=move |_| open.set(false)
                        >
                            <Icon name=IconName::X class="af-icon" />
                        </button>
                    </div>

                    <div class="mh-ops-tabs" role="tablist" aria-label="Operations sections">
                        {OpsTab::ALL
                            .into_iter()
                            .map(|tab| {
                                view! {
                                    <button
                                        id=tab.tab_id()
                                        type="button"
                                        role="tab"
                                        aria-controls=tab.panel_id()
                                        tabindex=move || if active_tab.get() == tab { "0" } else { "-1" }
                                        class=move || {
                                            if active_tab.get() == tab {
                                                "mh-ops-tab mh-ops-tab--active"
                                            } else {
                                                "mh-ops-tab"
                                            }
                                        }
                                        aria-selected=move || (active_tab.get() == tab).to_string()
                                        on:click=move |_| active_tab.set(tab)
                                        on:keydown=move |ev: leptos::ev::KeyboardEvent| {
                                            let cur = tab.index();
                                            let next_tab = match ev.key().as_str() {
                                                "ArrowRight" => Some(OpsTab::ALL[(cur + 1) % OpsTab::ALL.len()]),
                                                "ArrowLeft" => Some(OpsTab::ALL[(cur + OpsTab::ALL.len() - 1) % OpsTab::ALL.len()]),
                                                "Home" => Some(OpsTab::ALL[0]),
                                                "End" => Some(OpsTab::ALL[OpsTab::ALL.len() - 1]),
                                                _ => None,
                                            };
                                            if let Some(target) = next_tab {
                                                ev.prevent_default();
                                                active_tab.set(target);
                                                focus_by_id(target.tab_id());
                                            }
                                        }
                                    >
                                        <Icon name=tab.icon() class="af-icon--sm" />
                                        <span>{tab.label()}</span>
                                        {(tab == OpsTab::Moderation).then(|| {
                                            view! {
                                                {move || {
                                                    let count = ctx.open_reports_count.get();
                                                    (count > 0).then(|| view! {
                                                        <span
                                                            class="mh-ops-tab-badge"
                                                            aria-label=format!("{count} open reports")
                                                        >
                                                            {if count > 99 { "99+".to_string() } else { count.to_string() }}
                                                        </span>
                                                    })
                                                }}
                                            }
                                        })}
                                        {(tab == OpsTab::Updates).then(|| {
                                            view! {
                                                {move || {
                                                    ctx.update_available_tag
                                                        .with(Option::is_some)
                                                        .then(|| {
                                                            view! {
                                                                <>
                                                                    <span
                                                                        class="mh-ops-update-dot"
                                                                        aria-hidden="true"
                                                                    ></span>
                                                                    <span class="af-sr-only">
                                                                        ", update available"
                                                                    </span>
                                                                </>
                                                            }
                                                        })
                                                }}
                                            }
                                        })}
                                    </button>
                                }
                            })
                            .collect_view()}
                    </div>

                    <div class="mh-dialog-body mh-ops-body">
                        {move || match active_tab.get() {
                            OpsTab::Pulse => view! {
                                <div
                                    id=OpsTab::Pulse.panel_id()
                                    class="mh-ops-panel"
                                    role="tabpanel"
                                    aria-labelledby=OpsTab::Pulse.tab_id()
                                    tabindex="0"
                                >
                                    <div class="mh-ops-bar">
                                        <span class="mh-ops-caption">
                                            {move || {
                                                pulse_data.with(|p| match p {
                                                    Some(data) if data.demo_mode => "Demo pulse · auto-refreshes every 10s".to_string(),
                                                    Some(data) => format!("Updated {} · auto-refreshes every 10s", fmt_relative_time(&data.fetched_at)),
                                                    None => "Checking active streams...".to_string(),
                                                })
                                            }}
                                        </span>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            disabled=move || pulse_loading.get()
                                            on:click=move |_| {
                                                load_pulse(false);
                                                load_tube_health(false);
                                                load_music_health(false);
                                            }
                                        >
                                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                            <span>"Refresh"</span>
                                        </button>
                                    </div>

                                    {move || pulse_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Could not load Live Pulse" body=err />
                                    })}

                                    {move || {
                                        if !pulse_loaded.get() {
                                            return view! {
                                                <div class="mh-ops-skeleton" aria-busy="true" aria-label="Loading active streams">
                                                    <div class="mh-ops-kpis">
                                                        {(0..4).map(|_| view! { <div class="af-v2-skeleton mh-skeleton--tile" /> }).collect_view()}
                                                    </div>
                                                    <div class="mh-pulse-list">
                                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                                    </div>
                                                </div>
                                            }
                                            .into_any();
                                        }
                                        let active_s = Signal::derive(move || {
                                            pulse_data.with(|p| {
                                                p.as_ref()
                                                    .map(|d| d.active_streams.to_string())
                                                    .unwrap_or_default()
                                            })
                                        });
                                        let direct_s = Signal::derive(move || {
                                            pulse_data.with(|p| {
                                                p.as_ref()
                                                    .map(|d| d.direct_play_count.to_string())
                                                    .unwrap_or_default()
                                            })
                                        });
                                        let trans_s = Signal::derive(move || {
                                            pulse_data.with(|p| {
                                                p.as_ref()
                                                    .map(|d| d.transcode_count.to_string())
                                                    .unwrap_or_default()
                                            })
                                        });
                                        let tuner_s = Signal::derive(move || {
                                            pulse_data.with(|p| {
                                                p.as_ref()
                                                    .map(|d| match (d.active_tuners, d.total_tuners) {
                                                        (Some(a), Some(t)) => format!("{a}/{t}"),
                                                        (Some(a), None) => format!("{a} live"),
                                                        _ => "Idle".to_string(),
                                                    })
                                                    .unwrap_or_default()
                                            })
                                        });
                                        let tuner_caption = Signal::derive(move || {
                                            pulse_data.with(|p| {
                                                p.as_ref()
                                                    .map(|d| match (d.active_tuners, d.total_tuners) {
                                                        (Some(_), Some(_)) => "Tuners in use".to_string(),
                                                        (Some(_), None) => "Active Live TV feeds".to_string(),
                                                        _ => "Live TV idle".to_string(),
                                                    })
                                                    .unwrap_or_default()
                                            })
                                        });
                                        // Free capacity reads ok, every tuner busy reads warn, and no
                                        // live feed at all stays the quiet idle grey.
                                        let tuner_tone = Signal::derive(move || {
                                            pulse_data.with(|p| {
                                                match p.as_ref().map(|d| (d.active_tuners, d.total_tuners)) {
                                                    Some((Some(a), Some(t))) if t > 0 && a >= t => "warn",
                                                    Some((Some(_), _)) => "ok",
                                                    _ => "idle",
                                                }
                                                .to_string()
                                            })
                                        });
                                        let transcode_tone = Signal::derive(move || {
                                            pulse_data.with(|p| {
                                                if p.as_ref().is_some_and(|d| d.transcode_count > 0) {
                                                    "warn".to_string()
                                                } else {
                                                    "ok".to_string()
                                                }
                                            })
                                        });
                                        let active_meta = Signal::derive(move || {
                                            pulse_data.with(|p| match p {
                                                Some(d) => {
                                                    // One short line like the other tiles; McHub web
                                                    // player handles have their own section below.
                                                    if d.paused_streams > 0 {
                                                        format!("{} paused", d.paused_streams)
                                                    } else {
                                                        "Playing now".to_string()
                                                    }
                                                }
                                                None => String::new(),
                                            })
                                        });
                                        let direct_meta = Signal::derive(move || {
                                            pulse_data.with(|p| {
                                                p.as_ref()
                                                    .map(|d| format!("{} direct stream", d.direct_stream_count))
                                                    .unwrap_or_default()
                                            })
                                        });
                                        let trans_meta = Signal::derive(move || {
                                            pulse_data.with(|p| match p {
                                                Some(d) if d.transcode_count > 0 => {
                                                    "Check server load".to_string()
                                                }
                                                Some(_) => "No active transcodes".to_string(),
                                                None => String::new(),
                                            })
                                        });

                                        view! {
                                            <div class="mh-ops-kpis">
                                                <KpiTile label="Active streams" value=active_s meta=active_meta tone="accent" dot=true />
                                                <KpiTile label="Direct Play" value=direct_s meta=direct_meta tone="ok" dot=true />
                                                <KpiTile label="Transcoding" value=trans_s meta=trans_meta tone=transcode_tone dot=true />
                                                <KpiTile label="Live TV tuners" value=tuner_s meta=tuner_caption tone=tuner_tone dot=true />
                                            </div>

                                            {move || match pulse_empty_state.get() {
                                                Some(reachable) => view! {
                                                    <EmptyState
                                                        icon=IconName::Activity
                                                        title=if reachable { "No active streams right now" } else { "Jellyfin not connected" }
                                                        hint=if reachable {
                                                            "Active Jellyfin sessions will appear here with Direct Play vs. transcode breakdown."
                                                        } else {
                                                            "Configure JELLYFIN_URL and JELLYFIN_API_KEY to inspect live streams."
                                                        }
                                                    />
                                                }
                                                .into_any(),
                                                None => view! {
                                                    <div class="mh-pulse-list">
                                                        <For
                                                            each=move || pulse_stream_ids.get()
                                                            key=String::clone
                                                            children=move |sid: String| {
                                                                let stream = Memo::new(move |_| {
                                                                    pulse_data.with(|p| {
                                                                        p.as_ref().and_then(|d| {
                                                                            d.streams
                                                                                .iter()
                                                                                .find(|s| s.session_id == sid)
                                                                                .cloned()
                                                                        })
                                                                    })
                                                                });
                                                                view! {
                                                                    <article class="mh-pulse-stream">
                                                                        <div class="mh-pulse-stream-top">
                                                                            <div class="mh-pulse-stream-title">
                                                                                <strong>
                                                                                    {move || {
                                                                                        stream.with(|opt| {
                                                                                            opt.as_ref()
                                                                                                .map(|s| s.media_title.clone())
                                                                                                .unwrap_or_default()
                                                                                        })
                                                                                    }}
                                                                                </strong>
                                                                                {move || {
                                                                                    stream.with(|opt| {
                                                                                        opt.as_ref().and_then(|s| {
                                                                                            s.media_detail.as_ref().map(|d| {
                                                                                                view! { <span class="mh-muted">{format!(" · {d}")}</span> }
                                                                                            })
                                                                                        })
                                                                                    })
                                                                                }}
                                                                            </div>
                                                                            <div class="mh-pulse-badges">
                                                                                {move || {
                                                                                    stream.with(|opt| {
                                                                                        opt.as_ref().map(|s| {
                                                                                            let method_tone = match s.play_method {
                                                                                                PlayMethodKind::DirectPlay => "ok",
                                                                                                PlayMethodKind::DirectStream => "accent",
                                                                                                PlayMethodKind::Transcode => "warn",
                                                                                                PlayMethodKind::Unknown => "neutral",
                                                                                            };
                                                                                            let method_label = s.play_method.label();
                                                                                            let is_live = s.is_live;
                                                                                            let is_paused = s.is_paused;
                                                                                            let subtitle_burn_in = s.subtitle_burn_in;
                                                                                            view! {
                                                                                                <>
                                                                                                    <Chip tone=method_tone xs=true>{method_label}</Chip>
                                                                                                    {is_live.then(|| view! { <Chip tone="neutral" xs=true>"Live TV"</Chip> })}
                                                                                                    {is_paused.then(|| view! { <Chip tone="neutral" xs=true>"Paused"</Chip> })}
                                                                                                    {subtitle_burn_in.then(|| view! { <Chip tone="bad" xs=true>"Sub burn-in"</Chip> })}
                                                                                                </>
                                                                                            }
                                                                                        })
                                                                                    })
                                                                                }}
                                                                            </div>
                                                                        </div>
                                                                        <div class="mh-pulse-stream-meta">
                                                                            <span>
                                                                                {move || {
                                                                                    stream.with(|opt| {
                                                                                        opt.as_ref()
                                                                                            .map(|s| s.username.clone())
                                                                                            .unwrap_or_default()
                                                                                    })
                                                                                }}
                                                                            </span>
                                                                            <span>
                                                                                {move || {
                                                                                    stream.with(|opt| {
                                                                                        opt.as_ref()
                                                                                            .map(|s| format!("{} ({})", s.client_name, s.device_name))
                                                                                            .unwrap_or_default()
                                                                                    })
                                                                                }}
                                                                            </span>
                                                                            {move || {
                                                                                stream.with(|opt| {
                                                                                    opt.as_ref().and_then(|s| {
                                                                                        match (s.video_codec.as_deref(), s.audio_codec.as_deref()) {
                                                                                            (Some(v), Some(a)) => Some(format!("{v} / {a}")),
                                                                                            (Some(v), None) => Some(v.to_string()),
                                                                                            (None, Some(a)) => Some(a.to_string()),
                                                                                            _ => None,
                                                                                        }
                                                                                        .map(|c| view! { <span>{c}</span> })
                                                                                    })
                                                                                })
                                                                            }}
                                                                            {move || {
                                                                                stream.with(|opt| {
                                                                                    opt.as_ref().and_then(|s| {
                                                                                        s.bitrate_kbps.map(|k| {
                                                                                            view! { <span>{format!("{:.1} Mbps", k as f64 / 1000.0)}</span> }
                                                                                        })
                                                                                    })
                                                                                })
                                                                            }}
                                                                            {move || {
                                                                                stream.with(|opt| {
                                                                                    opt.as_ref().and_then(|s| {
                                                                                        s.position_label
                                                                                            .as_ref()
                                                                                            .map(|pos| view! { <span>{pos.clone()}</span> })
                                                                                    })
                                                                                })
                                                                            }}
                                                                        </div>
                                                                        {move || {
                                                                            stream.with(|opt| {
                                                                                opt.as_ref().and_then(|s| {
                                                                                    (!s.transcode_reasons.is_empty()).then(|| {
                                                                                        let reasons: Vec<String> = s
                                                                                            .transcode_reasons
                                                                                            .iter()
                                                                                            .map(|r| humanize_transcode_reason(r))
                                                                                            .filter(|r| !r.is_empty())
                                                                                            .collect();
                                                                                        view! {
                                                                                            <div class="mh-pulse-reasons">
                                                                                                {reasons.join(" · ")}
                                                                                            </div>
                                                                                        }
                                                                                    })
                                                                                })
                                                                            })
                                                                        }}
                                                                    </article>
                                                                }
                                                            }
                                                        />
                                                    </div>
                                                }
                                                .into_any(),
                                            }}

                                            <section class="mh-ops-card mh-ops-card--native" aria-labelledby="ops-native-player-title">
                                                <div class="af-sr-only" role="status" aria-live="polite">
                                                    {move || pulse_action_status.get().unwrap_or_default()}
                                                </div>
                                                <div class="mh-ops-bar">
                                                    <div class="mh-pulse-native-head">
                                                        <h3 id="ops-native-player-title" class="mh-ops-card-title">
                                                            "McHub Native Player"
                                                        </h3>
                                                        {move || {
                                                            pulse_data.with(|p| {
                                                                p.as_ref().and_then(|d| {
                                                                    native_player_breakdown_text(&d.native_player).map(|txt| {
                                                                        view! { <span class="mh-ops-caption">{txt}</span> }
                                                                    })
                                                                })
                                                            })
                                                        }}
                                                    </div>
                                                    {move || {
                                                        let count = pulse_data.with(|p| {
                                                            p.as_ref()
                                                                .map(|d| d.native_player.active_handles)
                                                                .unwrap_or(0)
                                                        });
                                                        let tone = if count > 0 { "accent" } else { "neutral" };
                                                        let label = if count == 1 {
                                                            "1 handle".to_string()
                                                        } else {
                                                            format!("{count} handles")
                                                        };
                                                        view! { <Chip tone=tone xs=true>{label}</Chip> }
                                                    }}
                                                </div>

                                                {move || pulse_action_error.get().map(|err| view! {
                                                    <Callout tone="bad" title="Could not stop stream" body=err />
                                                })}

                                                {move || {
                                                    let handle_ids = pulse_native_handle_ids.get();
                                                    if handle_ids.is_empty() {
                                                        view! {
                                                            <p class="af-v2-hint">
                                                                "No active McHub web player handles. Streams played in /watch appear here with direct stop controls."
                                                            </p>
                                                        }
                                                        .into_any()
                                                    } else {
                                                        view! {
                                                            <div class="mh-ops-list">
                                                                <For
                                                                    each=move || pulse_native_handle_ids.get()
                                                                    key=String::clone
                                                                    children=move |hid: String| {
                                                                        let hid_lookup = hid.clone();
                                                                        let hid_btn = hid.clone();
                                                                        let hid_expanded = hid.clone();
                                                                        let hid_check = hid.clone();
                                                                        let hid_stop = hid.clone();
                                                                        let hid_busy = hid.clone();
                                                                        let handle = Memo::new(move |_| {
                                                                            pulse_data.with(|p| {
                                                                                p.as_ref().and_then(|d| {
                                                                                    d.native_player
                                                                                        .handles
                                                                                        .iter()
                                                                                        .find(|h| h.handle_id == hid_lookup)
                                                                                        .cloned()
                                                                                })
                                                                            })
                                                                        });
                                                                        view! {
                                                                            <article class="mh-pulse-native-row">
                                                                                <div class="mh-pulse-stream-top">
                                                                                    <div class="mh-pulse-stream-title">
                                                                                        <strong>
                                                                                            {move || {
                                                                                                handle.with(|opt| {
                                                                                                    opt.as_ref()
                                                                                                        .map(|h| h.media_title.clone())
                                                                                                        .unwrap_or_default()
                                                                                                })
                                                                                            }}
                                                                                        </strong>
                                                                                        {move || {
                                                                                            handle.with(|opt| {
                                                                                                opt.as_ref().and_then(|h| {
                                                                                                    h.media_detail.as_ref().map(|d| {
                                                                                                        view! { <span class="mh-muted">{format!(" · {d}")}</span> }
                                                                                                    })
                                                                                                })
                                                                                            })
                                                                                        }}
                                                                                    </div>
                                                                                    <div class="mh-pulse-badges">
                                                                                        {move || {
                                                                                            handle.with(|opt| {
                                                                                                opt.as_ref().map(|h| {
                                                                                                    let method_tone = match h.play_method {
                                                                                                        PlayMethodKind::DirectPlay => "ok",
                                                                                                        PlayMethodKind::DirectStream => "accent",
                                                                                                        PlayMethodKind::Transcode => "warn",
                                                                                                        PlayMethodKind::Unknown => "neutral",
                                                                                                    };
                                                                                                    let method_label = h.play_method.label();
                                                                                                    let is_live = h.is_live;
                                                                                                    let is_paused = h.is_paused;
                                                                                                    let subtitle_burn_in = h.subtitle_burn_in;
                                                                                                    let is_demo = h.is_demo;
                                                                                                    view! {
                                                                                                        <>
                                                                                                            <Chip tone=method_tone xs=true>{method_label}</Chip>
                                                                                                            {is_live.then(|| view! { <Chip tone="neutral" xs=true>"Live TV"</Chip> })}
                                                                                                            {is_paused.then(|| view! { <Chip tone="neutral" xs=true>"Paused"</Chip> })}
                                                                                                            {subtitle_burn_in.then(|| view! { <Chip tone="bad" xs=true>"Sub burn-in"</Chip> })}
                                                                                                            {is_demo.then(|| view! { <Chip tone="neutral" xs=true>"Demo"</Chip> })}
                                                                                                        </>
                                                                                                    }
                                                                                                })
                                                                                            })
                                                                                        }}
                                                                                    </div>
                                                                                </div>
                                                                                <div class="mh-pulse-native-foot">
                                                                                    <div class="mh-pulse-stream-meta">
                                                                                        <span>
                                                                                            {move || {
                                                                                                handle.with(|opt| {
                                                                                                    opt.as_ref()
                                                                                                        .map(|h| clean_display_name(&h.username))
                                                                                                        .unwrap_or_default()
                                                                                                })
                                                                                            }}
                                                                                        </span>
                                                                                        <span>
                                                                                            {move || {
                                                                                                handle.with(|opt| {
                                                                                                    opt.as_ref()
                                                                                                        .map(|h| format!("McHub Web ({})", h.browser))
                                                                                                        .unwrap_or_default()
                                                                                                })
                                                                                            }}
                                                                                        </span>
                                                                                        {move || {
                                                                                            handle.with(|opt| {
                                                                                                opt.as_ref().and_then(|h| {
                                                                                                    match (h.video_codec.as_deref(), h.audio_codec.as_deref()) {
                                                                                                        (Some(v), Some(a)) => Some(format!("{v} / {a}")),
                                                                                                        (Some(v), None) => Some(v.to_string()),
                                                                                                        (None, Some(a)) => Some(a.to_string()),
                                                                                                        _ => None,
                                                                                                    }
                                                                                                    .map(|c| view! { <span>{c}</span> })
                                                                                                })
                                                                                            })
                                                                                        }}
                                                                                        {move || {
                                                                                            handle.with(|opt| {
                                                                                                opt.as_ref().and_then(|h| {
                                                                                                    h.bitrate_kbps.map(|k| {
                                                                                                        view! { <span>{format!("{:.1} Mbps", k as f64 / 1000.0)}</span> }
                                                                                                    })
                                                                                                })
                                                                                            })
                                                                                        }}
                                                                                        {move || {
                                                                                            handle.with(|opt| {
                                                                                                opt.as_ref().and_then(|h| {
                                                                                                    h.position_label
                                                                                                        .as_ref()
                                                                                                        .map(|pos| view! { <span>{pos.clone()}</span> })
                                                                                                })
                                                                                            })
                                                                                        }}
                                                                                        <span>
                                                                                            {move || {
                                                                                                handle.with(|opt| {
                                                                                                    opt.as_ref()
                                                                                                        .map(|h| format!(
                                                                                                            "Active {} · idle {}",
                                                                                                            format_compact_duration(h.age_secs),
                                                                                                            format_compact_duration(h.idle_secs)
                                                                                                        ))
                                                                                                        .unwrap_or_default()
                                                                                                })
                                                                                            }}
                                                                                        </span>
                                                                                    </div>
                                                                                    <button
                                                                                        type="button"
                                                                                        class="af-v2-btn af-v2-btn--sm mh-pulse-stop-btn"
                                                                                        data-variant="ghost"
                                                                                        data-tone="bad"
                                                                                        aria-expanded=move || {
                                                                                            (confirm_stop_handle.get().as_deref()
                                                                                                == Some(hid_expanded.as_str()))
                                                                                                .to_string()
                                                                                        }
                                                                                        aria-label=move || {
                                                                                            handle.with(|opt| match opt {
                                                                                                Some(h) => format!(
                                                                                                    "Stop stream for {} watching {}",
                                                                                                    clean_display_name(&h.username),
                                                                                                    h.media_title
                                                                                                ),
                                                                                                None => "Stop native stream".to_string(),
                                                                                            })
                                                                                        }
                                                                                        disabled=move || stopping_handle_id.get().is_some()
                                                                                        on:click=move |_| confirm_stop_handle.set(Some(hid_btn.clone()))
                                                                                    >
                                                                                        <Icon name=IconName::X class="af-icon--sm" />
                                                                                        <span>"Stop"</span>
                                                                                    </button>
                                                                                </div>
                                                                                {move || {
                                                                                    let matching = confirm_stop_handle
                                                                                        .get()
                                                                                        .is_some_and(|id| id == hid_check);
                                                                                    matching.then(|| {
                                                                                        let hid_go = hid_stop.clone();
                                                                                        let hid_is_busy = hid_busy.clone();
                                                                                        view! {
                                                                                            <div class="mh-admin-chan-confirm" role="alert">
                                                                                                <span class="mh-admin-chan-confirm-copy">
                                                                                                    "Stop this McHub native stream handle? Active playback will end immediately and Jellyfin will be notified."
                                                                                                </span>
                                                                                                <div class="mh-admin-chan-confirm-btns">
                                                                                                    <button
                                                                                                        type="button"
                                                                                                        class="af-v2-btn af-v2-btn--sm"
                                                                                                        data-variant="ghost"
                                                                                                        disabled=move || stopping_handle_id.get().is_some()
                                                                                                        on:click=move |_| confirm_stop_handle.set(None)
                                                                                                    >
                                                                                                        "Cancel"
                                                                                                    </button>
                                                                                                    <button
                                                                                                        type="button"
                                                                                                        class="af-v2-btn af-v2-btn--sm"
                                                                                                        data-tone="bad"
                                                                                                        disabled=move || stopping_handle_id.get().is_some()
                                                                                                        on:click=move |_| stop_native_handle(hid_go.clone())
                                                                                                    >
                                                                                                        {move || {
                                                                                                            if stopping_handle_id.get().as_deref() == Some(hid_is_busy.as_str()) {
                                                                                                                "Stopping..."
                                                                                                            } else {
                                                                                                                "Stop stream"
                                                                                                            }
                                                                                                        }}
                                                                                                    </button>
                                                                                                </div>
                                                                                            </div>
                                                                                        }
                                                                                    })
                                                                                }}
                                                                            </article>
                                                                        }
                                                                    }
                                                                />
                                                            </div>
                                                        }
                                                        .into_any()
                                                    }
                                                }}
                                            </section>
                                        }
                                        .into_any()
                                    }}

                                    {move || {
                                        tube_health_shown.get().then(|| {
                                            let stat = move |f: fn(&TubeAdminHealthResponse) -> String| {
                                                Signal::derive(move || {
                                                    tube_health.with(|h| h.as_ref().map(f).unwrap_or_default())
                                                })
                                            };
                                            let streams_s = stat(|h| h.active_streams.to_string());
                                            let players_s = stat(|h| h.cached_players.to_string());
                                            let channels_s = stat(|h| h.cached_channels.to_string());
                                            let videos_s = stat(|h| h.cached_videos.to_string());
                                            let streams_meta = stat(|h| {
                                                if h.active_streams > 0 {
                                                    "Proxied right now".to_string()
                                                } else {
                                                    "Idle".to_string()
                                                }
                                            });
                                            let streams_tone = stat(|h| {
                                                if h.active_streams > 0 { "accent" } else { "idle" }.to_string()
                                            });
                                            view! {
                                                <section class="mh-ops-card mh-tube-engine" aria-labelledby="ops-tube-engine-title">
                                                    <div class="mh-ops-bar">
                                                        <div class="mh-pulse-native-head">
                                                            <h3 id="ops-tube-engine-title" class="mh-ops-card-title">
                                                                "YouTube Engine"
                                                            </h3>
                                                            {move || {
                                                                tube_health.with(|h| {
                                                                    h.as_ref().map(|h| {
                                                                        let (label, tone) = tube_engine_status(h);
                                                                        view! { <Chip tone=tone xs=true>{label}</Chip> }
                                                                    })
                                                                })
                                                            }}
                                                        </div>
                                                        <div class="mh-tube-engine-actions">
                                                            {move || {
                                                                let show_reset = tube_health.with(|h| {
                                                                    h.as_ref().is_some_and(|h| h.enabled && tube_has_open_breakers(h))
                                                                });
                                                                show_reset.then(|| view! {
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn af-v2-btn--sm"
                                                                        aria-busy=move || tube_reset_running.get().to_string()
                                                                        disabled=move || tube_reset_running.get() || tube_canary_running.get()
                                                                        on:click=move |_| reset_tube_cooldowns()
                                                                    >
                                                                        <Icon name=IconName::RotateCcw class="af-icon--sm" />
                                                                        <span>
                                                                            {move || {
                                                                                if tube_reset_running.get() {
                                                                                    "Resetting…"
                                                                                } else {
                                                                                    "Reset cooldowns"
                                                                                }
                                                                            }}
                                                                        </span>
                                                                    </button>
                                                                })
                                                            }}
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                aria-busy=move || tube_canary_running.get().to_string()
                                                                disabled=move || {
                                                                    tube_canary_running.get()
                                                                        || tube_reset_running.get()
                                                                        || !tube_health.with(|h| h.as_ref().is_some_and(|h| h.enabled))
                                                                }
                                                                on:click=move |_| run_tube_canary()
                                                            >
                                                                <Icon name=IconName::Activity class="af-icon--sm" />
                                                                <span>
                                                                    {move || {
                                                                        if tube_canary_running.get() {
                                                                            "Running canary…"
                                                                        } else {
                                                                            "Run live canary"
                                                                        }
                                                                    }}
                                                                </span>
                                                            </button>
                                                        </div>
                                                    </div>

                                                    {move || tube_health_error.get().map(|err| view! {
                                                        <Callout tone="bad" title="Could not load YouTube engine health" body=err />
                                                    })}

                                                    <AdminTubeAccount health=tube_health />

                                                    {move || {
                                                        if !tube_health_loaded.get() {
                                                            return view! {
                                                                <div class="mh-ops-kpis" aria-busy="true" aria-label="Loading YouTube engine health">
                                                                    {(0..4).map(|_| view! { <div class="af-v2-skeleton mh-skeleton--tile" /> }).collect_view()}
                                                                </div>
                                                            }
                                                            .into_any();
                                                        }
                                                        view! {
                                                            <div class="mh-ops-kpis">
                                                                <KpiTile label="Active streams" value=streams_s meta=streams_meta tone=streams_tone dot=true />
                                                                <KpiTile label="Cached players" value=players_s meta="Cached streams" />
                                                                <KpiTile label="Cached channels" value=channels_s meta="Channel feeds" />
                                                                <KpiTile label="Cached videos" value=videos_s meta="Video metadata" />
                                                            </div>

                                                            {move || tube_health.get().map(render_tube_engine_facts)}
                                                        }
                                                        .into_any()
                                                    }}
                                                </section>
                                            }
                                        })
                                    }}

                                    {move || {
                                        (!music_health_missing.get()).then(|| {
                                            let mstat = move |f: fn(&MusicAdminHealthPayload) -> String| {
                                                Signal::derive(move || {
                                                    music_health.with(|h| h.as_ref().map(f).unwrap_or_default())
                                                })
                                            };
                                            let state_val = mstat(|h| music_engine_status(h).0.to_string());
                                            let state_tone = mstat(|h| {
                                                match music_engine_status(h).1 {
                                                    "ok" => "ok",
                                                    "accent" => "accent",
                                                    _ => "idle",
                                                }
                                                .to_string()
                                            });
                                            let state_meta = mstat(|h| {
                                                if !h.base.enabled {
                                                    "MUSIC_ENABLED=false".to_string()
                                                } else if h.base.demo_mode {
                                                    "Demo audio mode".to_string()
                                                } else if h.player_under_pressure {
                                                    "Player cooling down".to_string()
                                                } else {
                                                    "Live YouTube Music".to_string()
                                                }
                                            });
                                            let songs_val = mstat(|h| {
                                                if h.base.song_cache_enabled {
                                                    h.base.song_cache_entries.to_string()
                                                } else {
                                                    "Off".to_string()
                                                }
                                            });
                                            let songs_meta = mstat(|h| {
                                                if h.base.song_cache_enabled {
                                                    format!(
                                                        "{} / {} MB",
                                                        format_cache_bytes(h.base.song_cache_used_bytes),
                                                        h.base.song_cache_max_mb
                                                    )
                                                } else {
                                                    "Optional disk cache".to_string()
                                                }
                                            });
                                            let songs_tone = mstat(|h| {
                                                if h.base.song_cache_enabled {
                                                    if h.base.song_cache_entries > 0 { "ok" } else { "accent" }
                                                } else {
                                                    "idle"
                                                }
                                                .to_string()
                                            });
                                            let kv_val = mstat(|h| h.kv_cache_entries.to_string());
                                            let kv_meta = mstat(|h| {
                                                format!("{} cached", format_cache_bytes(h.kv_cache_bytes))
                                            });
                                            let canary_val = mstat(|h| {
                                                match h.base.last_canary_ok {
                                                    Some(true) => "Passed",
                                                    Some(false) => "Failed",
                                                    None => "Never",
                                                }
                                                .to_string()
                                            });
                                            let canary_tone = mstat(|h| {
                                                match h.base.last_canary_ok {
                                                    Some(true) => "ok",
                                                    Some(false) => "bad",
                                                    None => "idle",
                                                }
                                                .to_string()
                                            });
                                            let canary_meta = mstat(|h| {
                                                match (
                                                    h.base.last_canary_at.as_deref().filter(|s| !s.is_empty()),
                                                    h.last_canary_latency_ms,
                                                ) {
                                                    (Some(at), Some(ms)) => {
                                                        format!("{} · {ms} ms", fmt_relative_time(at))
                                                    }
                                                    (Some(at), None) => fmt_relative_time(at),
                                                    _ => "Not run yet".to_string(),
                                                }
                                            });
                                            view! {
                                                <section class="mh-ops-card mh-tube-engine" aria-labelledby="ops-music-engine-title">
                                                    <div class="mh-ops-bar">
                                                        <div class="mh-pulse-native-head">
                                                            <h3 id="ops-music-engine-title" class="mh-ops-card-title">
                                                                "Music Engine"
                                                            </h3>
                                                            {move || {
                                                                music_health.with(|h| {
                                                                    h.as_ref().map(|h| {
                                                                        let (label, tone) = music_engine_status(h);
                                                                        view! { <Chip tone=tone xs=true>{label}</Chip> }
                                                                    })
                                                                })
                                                            }}
                                                        </div>
                                                        <div class="mh-tube-engine-actions">
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                aria-busy=move || music_purge_running.get().to_string()
                                                                disabled=move || {
                                                                    music_purge_running.get()
                                                                        || music_canary_running.get()
                                                                        || !music_health_loaded.get()
                                                                }
                                                                on:click=move |_| purge_music_cache()
                                                            >
                                                                <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                                <span>
                                                                    {move || {
                                                                        if music_purge_running.get() {
                                                                            "Purging…"
                                                                        } else {
                                                                            "Purge cache"
                                                                        }
                                                                    }}
                                                                </span>
                                                            </button>
                                                            <button
                                                                type="button"
                                                                class="af-v2-btn af-v2-btn--sm"
                                                                aria-busy=move || music_canary_running.get().to_string()
                                                                disabled=move || {
                                                                    music_canary_running.get()
                                                                        || music_purge_running.get()
                                                                        || !music_health.with(|h| h.as_ref().is_some_and(|h| h.base.enabled))
                                                                }
                                                                on:click=move |_| run_music_canary()
                                                            >
                                                                <Icon name=IconName::Activity class="af-icon--sm" />
                                                                <span>
                                                                    {move || {
                                                                        if music_canary_running.get() {
                                                                            "Running canary…"
                                                                        } else {
                                                                            "Run music canary"
                                                                        }
                                                                    }}
                                                                </span>
                                                            </button>
                                                        </div>
                                                    </div>

                                                    {move || music_health_error.get().map(|err| view! {
                                                        <Callout tone="bad" title="Could not load Music engine health" body=err />
                                                    })}

                                                    {move || {
                                                        if !music_health_loaded.get() {
                                                            return view! {
                                                                <div class="mh-ops-kpis" aria-busy="true" aria-label="Loading Music engine health">
                                                                    {(0..4).map(|_| view! { <div class="af-v2-skeleton mh-skeleton--tile" /> }).collect_view()}
                                                                </div>
                                                            }
                                                            .into_any();
                                                        }
                                                        view! {
                                                            <div class="mh-ops-kpis">
                                                                <KpiTile label="Music state" value=state_val meta=state_meta tone=state_tone dot=true />
                                                                <KpiTile label="Song cache" value=songs_val meta=songs_meta tone=songs_tone dot=true />
                                                                <KpiTile label="Metadata cache" value=kv_val meta=kv_meta />
                                                                <KpiTile label="Last canary" value=canary_val meta=canary_meta tone=canary_tone dot=true />
                                                            </div>

                                                            {move || {
                                                                music_health
                                                                    .get()
                                                                    .map(|h| render_music_engine_facts(h, tube_health.get()))
                                                            }}
                                                        }
                                                        .into_any()
                                                    }}
                                                </section>
                                            }
                                        })
                                    }}
                                </div>
                            }.into_any(),

                            OpsTab::Insights => view! {
                                <div
                                    id=OpsTab::Insights.panel_id()
                                    class="mh-ops-panel"
                                    role="tabpanel"
                                    aria-labelledby=OpsTab::Insights.tab_id()
                                    tabindex="0"
                                >
                                    <div class="mh-ops-bar">
                                        <span class="mh-ops-caption">"Platform & symptom hotspots"</span>
                                        <div class="af-v2-seg" role="group" aria-label="Insights window">
                                            {[7i64, 30, 90].into_iter().map(|days| {
                                                view! {
                                                    <button
                                                        type="button"
                                                        class=move || if insights_days.get() == days { "af-v2-seg-btn af-v2-seg-btn--active" } else { "af-v2-seg-btn" }
                                                        aria-pressed=move || (insights_days.get() == days).to_string()
                                                        on:click=move |_| {
                                                            insights_days.set(days);
                                                            load_insights(days);
                                                        }
                                                    >
                                                        {format!("{days}d")}
                                                    </button>
                                                }
                                            }).collect_view()}
                                        </div>
                                    </div>

                                    {move || insights_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Failed to load usage insights" body=err />
                                    })}

                                    {move || {
                                        let Some(ins) = insights_data.get() else {
                                            return if insights_loading.get() {
                                                view! {
                                                    <div class="mh-ops-skeleton" aria-busy="true" aria-label="Loading report breakdown">
                                                        <div class="mh-ops-kpis">
                                                            {(0..4).map(|_| view! { <div class="af-v2-skeleton mh-skeleton--tile" /> }).collect_view()}
                                                        </div>
                                                        <div class="mh-pulse-list">
                                                            <div class="af-v2-skeleton mh-skeleton--row" />
                                                            <div class="af-v2-skeleton mh-skeleton--row" />
                                                        </div>
                                                    </div>
                                                }
                                                .into_any()
                                            } else {
                                                view! { <div class="af-v2-empty"><p class="af-v2-empty-hint">"Select a window above."</p></div> }.into_any()
                                            };
                                        };
                                        view! {
                                            <>
                                                <dl class="af-v2-facts mh-ops-facts">
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Reports"</dt>
                                                        <dd class="af-v2-fact-value">{ins.total_tickets.to_string()}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Open / active"</dt>
                                                        <dd class="af-v2-fact-value">{ins.open_tickets.to_string()}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Outages"</dt>
                                                        <dd class="af-v2-fact-value">{ins.outage_tickets.to_string()}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Avg resolve"</dt>
                                                        <dd class="af-v2-fact-value">
                                                            {ins.avg_resolution_hours.map(|h| format!("{h:.1}h")).unwrap_or_else(|| "—".to_string())}
                                                        </dd>
                                                    </div>
                                                </dl>

                                                <section class="mh-ops-card">
                                                    <h3 class="mh-ops-card-title">"Reports by device"</h3>
                                                    {if ins.by_platform.is_empty() {
                                                        view! { <p class="af-v2-hint">"No reports in this window yet."</p> }.into_any()
                                                    } else {
                                                        view! {
                                                            <div class="mh-insight-bars">
                                                                {ins.by_platform.into_iter().map(|row| {
                                                                    let pct = row.share_pct.clamp(0, 100);
                                                                    let slug = row.platform.as_str().to_string();
                                                                    let count_word = if row.ticket_count == 1 { "report" } else { "reports" };
                                                                    view! {
                                                                        <button
                                                                            type="button"
                                                                            class="mh-insight-row"
                                                                            title="Filter Help & Fixes by this device"
                                                                            on:click=move |_| {
                                                                                open.set(false);
                                                                                ctx.navigate(&format!("/issues?platform={slug}"));
                                                                            }
                                                                        >
                                                                            <div class="mh-insight-row-top">
                                                                                <span class="mh-insight-label">{row.platform.label()}</span>
                                                                                <span class="mh-insight-meta">
                                                                                    {format!("{} {count_word} ({pct}%)", row.ticket_count)}
                                                                                    {(row.open_count > 0).then(|| format!(" · {} open", row.open_count))}
                                                                                </span>
                                                                            </div>
                                                                            <div class="mh-insight-track" aria-hidden="true">
                                                                                <span class="mh-insight-fill" style:width=format!("{}%", pct.max(4)) />
                                                                            </div>
                                                                            {row.top_symptom.map(|sym| view! {
                                                                                <span class="mh-insight-sub">{format!("Top symptom: {sym}")}</span>
                                                                            })}
                                                                        </button>
                                                                    }
                                                                }).collect_view()}
                                                            </div>
                                                        }.into_any()
                                                    }}
                                                </section>

                                                <div class="mh-ops-two-col">
                                                    <section class="mh-ops-card">
                                                        <h3 class="mh-ops-card-title">"Top symptoms"</h3>
                                                        {if ins.by_symptom.is_empty() {
                                                            view! { <p class="af-v2-hint">"None yet."</p> }.into_any()
                                                        } else {
                                                            view! {
                                                                <ul class="mh-ops-kv-list">
                                                                    {ins.by_symptom.into_iter().map(|r| view! {
                                                                        <li><span>{r.label}</span><strong>{r.count.to_string()}</strong></li>
                                                                    }).collect_view()}
                                                                </ul>
                                                            }.into_any()
                                                        }}
                                                    </section>
                                                    <section class="mh-ops-card">
                                                        <h3 class="mh-ops-card-title">"Most reported titles"</h3>
                                                        {if ins.top_media_titles.is_empty() {
                                                            view! { <p class="af-v2-hint">"None yet."</p> }.into_any()
                                                        } else {
                                                            view! {
                                                                <ul class="mh-ops-kv-list">
                                                                    {ins.top_media_titles.into_iter().map(|r| view! {
                                                                        <li><span>{r.label}</span><strong>{r.count.to_string()}</strong></li>
                                                                    }).collect_view()}
                                                                </ul>
                                                            }.into_any()
                                                        }}
                                                    </section>
                                                </div>
                                            </>
                                        }.into_any()
                                    }}
                                </div>
                            }.into_any(),

                            OpsTab::Channels => view! {
                                <div
                                    id=OpsTab::Channels.panel_id()
                                    class="mh-ops-panel"
                                    role="tabpanel"
                                    aria-labelledby=OpsTab::Channels.tab_id()
                                    tabindex="0"
                                >
                                    <div class="mh-ops-bar">
                                        <span class="mh-ops-caption">
                                            {move || {
                                                let list = admin_channels.get();
                                                let active_n = list.iter().filter(|c| !c.is_archived()).count();
                                                let archived_n = list.len().saturating_sub(active_n);
                                                let max_n = chan_max_active.get();
                                                if archived_n > 0 {
                                                    format!("{active_n} of {max_n} active · {archived_n} archived")
                                                } else {
                                                    format!("{active_n} of {max_n} active channels")
                                                }
                                            }}
                                        </span>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            disabled=move || chan_loading.get()
                                            on:click=move |_| load_channels()
                                        >
                                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                            <span>"Refresh"</span>
                                        </button>
                                    </div>

                                    {move || chan_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Channel update failed" body=err />
                                    })}

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h3 class="mh-ops-card-title">"Active channels"</h3>
                                            <span class="af-v2-hint">"Order controls the Chat sidebar."</span>
                                        </div>

                                        {move || {
                                            let all = admin_channels.get();
                                            let active: Vec<ChannelSummary> =
                                                all.into_iter().filter(|c| !c.is_archived()).collect();
                                            let total_active = active.len();
                                            if chan_loading.get() && total_active == 0 {
                                                return view! {
                                                    <div class="mh-ops-list" aria-busy="true" aria-label="Loading channels">
                                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                                    </div>
                                                }.into_any();
                                            }
                                            if total_active == 0 {
                                                return view! {
                                                    <EmptyState
                                                        icon=IconName::Hash
                                                        title="No active channels"
                                                        hint="Create a channel below to start chat conversations."
                                                    />
                                                }.into_any();
                                            }
                                            view! {
                                                <div class="mh-ops-list">
                                                    {active.into_iter().enumerate().map(|(idx, ch)| {
                                                        let slug_up = ch.slug.clone();
                                                        let slug_down = ch.slug.clone();
                                                        let slug_arch = ch.slug.clone();
                                                        let slug_confirm = ch.slug.clone();
                                                        let slug_check = ch.slug.clone();
                                                        let ch_for_edit = ch.clone();
                                                        let edit_btn_id = format!("admin-chan-edit-btn-{}", ch.slug);
                                                        let is_first = idx == 0;
                                                        let is_last = idx + 1 == total_active;
                                                        let is_only_active = total_active <= 1;
                                                        let icon_name = IconName::from_channel_icon_key(&ch.icon);
                                                        let move_up_aria = format!("Move {} up", ch.name);
                                                        let move_down_aria = format!("Move {} down", ch.name);
                                                        let edit_aria = format!("Edit {}", ch.name);
                                                        let archive_aria = format!("Archive {}", ch.name);
                                                        let confirm_label = format!("Archive {} (#{})?", ch.name, ch.slug);
                                                        let msg_label = if ch.message_count == 1 {
                                                            "1 message".to_string()
                                                        } else {
                                                            format!("{} messages", ch.message_count)
                                                        };
                                                        view! {
                                                            <div class="mh-admin-chan-row">
                                                                <div class="mh-admin-chan-main">
                                                                    <span class="mh-admin-chan-icon" aria-hidden="true">
                                                                        <Icon name=icon_name class="af-icon--sm" />
                                                                    </span>
                                                                    <div class="mh-admin-chan-copy">
                                                                        <div class="mh-admin-chan-title-row">
                                                                            <strong class="mh-admin-chan-name">{ch.name}</strong>
                                                                            <code class="mh-admin-chan-slug">{format!("#{}", ch.slug)}</code>
                                                                        </div>
                                                                        {(!ch.description.is_empty()).then(|| view! {
                                                                            <div class="mh-ops-subtext">{ch.description}</div>
                                                                        })}
                                                                        <div class="mh-admin-chan-meta">{msg_label}</div>
                                                                    </div>
                                                                    <div class="mh-admin-chan-actions">
                                                                        <button
                                                                            type="button"
                                                                            class="af-v2-icon-btn af-v2-icon-btn--sm mh-admin-chan-move-btn"
                                                                            data-variant="ghost"
                                                                            aria-label=move_up_aria
                                                                            title="Move up"
                                                                            disabled=move || is_first || chan_saving.get()
                                                                            on:click=move |_| move_channel(slug_up.clone(), -1)
                                                                        >
                                                                            <Icon name=IconName::ArrowUp class="af-icon--sm" />
                                                                        </button>
                                                                        <button
                                                                            type="button"
                                                                            class="af-v2-icon-btn af-v2-icon-btn--sm mh-admin-chan-move-btn"
                                                                            data-variant="ghost"
                                                                            aria-label=move_down_aria
                                                                            title="Move down"
                                                                            disabled=move || is_last || chan_saving.get()
                                                                            on:click=move |_| move_channel(slug_down.clone(), 1)
                                                                        >
                                                                            <Icon name=IconName::ArrowDown class="af-icon--sm" />
                                                                        </button>
                                                                        <button
                                                                            id=edit_btn_id
                                                                            type="button"
                                                                            class="af-v2-btn af-v2-btn--sm"
                                                                            data-variant="ghost"
                                                                            aria-label=edit_aria
                                                                            disabled=move || chan_saving.get()
                                                                            on:click=move |_| open_edit_channel(ch_for_edit.clone())
                                                                        >
                                                                            <Icon name=IconName::Pencil class="af-icon--sm" />
                                                                            <span>"Edit"</span>
                                                                        </button>
                                                                        <button
                                                                            type="button"
                                                                            class="af-v2-btn af-v2-btn--sm"
                                                                            data-variant="ghost"
                                                                            data-tone="bad"
                                                                            aria-label=archive_aria
                                                                            title=if is_only_active {
                                                                                "At least one active channel must remain"
                                                                            } else {
                                                                                "Archive channel"
                                                                            }
                                                                            disabled=move || is_only_active || chan_saving.get()
                                                                            on:click=move |_| confirm_archive.set(Some((slug_arch.clone(), true)))
                                                                        >
                                                                            <span>"Archive"</span>
                                                                        </button>
                                                                    </div>
                                                                </div>
                                                                {move || {
                                                                    let matching = confirm_archive.get().is_some_and(|(s, want)| s == slug_check && want);
                                                                    matching.then(|| {
                                                                        let slug_go = slug_confirm.clone();
                                                                        view! {
                                                                            <div class="mh-admin-chan-confirm" role="alert">
                                                                                <span class="mh-admin-chan-confirm-copy">
                                                                                    {format!("{confirm_label} Members won't be able to post or react here, and past messages stay read-only.")}
                                                                                </span>
                                                                                <div class="mh-admin-chan-confirm-btns">
                                                                                    <button
                                                                                        type="button"
                                                                                        class="af-v2-btn af-v2-btn--sm"
                                                                                        data-variant="ghost"
                                                                                        disabled=move || chan_saving.get()
                                                                                        on:click=move |_| confirm_archive.set(None)
                                                                                    >
                                                                                        "Cancel"
                                                                                    </button>
                                                                                    <button
                                                                                        type="button"
                                                                                        class="af-v2-btn af-v2-btn--sm"
                                                                                        data-tone="bad"
                                                                                        disabled=move || chan_saving.get()
                                                                                        on:click=move |_| set_channel_archived(slug_go.clone(), true)
                                                                                    >
                                                                                        "Archive channel"
                                                                                    </button>
                                                                                </div>
                                                                            </div>
                                                                        }
                                                                    })
                                                                }}
                                                            </div>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            }.into_any()
                                        }}
                                    </section>

                                    <section class="mh-ops-card">
                                        <h3 class="mh-ops-card-title">"Create a channel"</h3>
                                        <form class="mh-ops-form" on:submit=create_channel>
                                            <div class="af-v2-field">
                                                <label class="af-v2-label" for="ops-chan-name">"Name"</label>
                                                <input
                                                    id="ops-chan-name"
                                                    type="text"
                                                    class="af-v2-input"
                                                    maxlength=MAX_CHANNEL_NAME_CHARS as i64
                                                    placeholder="e.g. Sci-Fi & Anime"
                                                    prop:value=move || new_chan_name.get()
                                                    on:input=move |ev| new_chan_name.set(event_target_value(&ev))
                                                />
                                                <span class="af-v2-hint">
                                                    {move || {
                                                        let raw = new_chan_name.get();
                                                        let trimmed = raw.trim();
                                                        if trimmed.is_empty() {
                                                            format!("1–{MAX_CHANNEL_NAME_CHARS} characters. Link slug is set automatically and stays fixed.")
                                                        } else {
                                                            format!("Link slug: #{} (cannot be changed later)", slugify_channel_name(trimmed))
                                                        }
                                                    }}
                                                </span>
                                            </div>

                                            <div class="af-v2-field">
                                                <label class="af-v2-label" for="ops-chan-desc">"Description (optional)"</label>
                                                <input
                                                    id="ops-chan-desc"
                                                    type="text"
                                                    class="af-v2-input"
                                                    maxlength=MAX_CHANNEL_DESC_CHARS as i64
                                                    placeholder="Short topic summary shown in the channel header"
                                                    prop:value=move || new_chan_desc.get()
                                                    on:input=move |ev| new_chan_desc.set(event_target_value(&ev))
                                                />
                                            </div>

                                            <div class="af-v2-field">
                                                <span class="af-v2-label">"Icon"</span>
                                                <div class="mh-icon-picker" role="group" aria-label="Channel icon">
                                                    {CHANNEL_ICON_CHOICES.into_iter().map(|(key, label)| {
                                                        let icon_name = IconName::from_channel_icon_key(key);
                                                        view! {
                                                            <button
                                                                type="button"
                                                                class=move || {
                                                                    if new_chan_icon.get() == key {
                                                                        "mh-icon-picker-btn mh-icon-picker-btn--active"
                                                                    } else {
                                                                        "mh-icon-picker-btn"
                                                                    }
                                                                }
                                                                aria-label=label
                                                                title=label
                                                                aria-pressed=move || (new_chan_icon.get() == key).to_string()
                                                                on:click=move |_| new_chan_icon.set(key.to_string())
                                                            >
                                                                <Icon name=icon_name class="af-icon--sm" />
                                                            </button>
                                                        }
                                                    }).collect_view()}
                                                </div>
                                            </div>

                                            <div class="af-v2-toolbar-group">
                                                <button
                                                    type="submit"
                                                    class="af-v2-btn-primary af-v2-btn-primary--sm"
                                                    disabled=move || {
                                                        let active_n = admin_channels.with(|l| l.iter().filter(|c| !c.is_archived()).count());
                                                        chan_saving.get()
                                                            || new_chan_name.with(|n| n.trim().is_empty())
                                                            || active_n >= chan_max_active.get()
                                                    }
                                                >
                                                    <Icon name=IconName::Plus class="af-icon--sm" />
                                                    <span>{move || if chan_saving.get() { "Creating..." } else { "Create channel" }}</span>
                                                </button>
                                            </div>
                                        </form>
                                    </section>

                                    {move || {
                                        let archived: Vec<ChannelSummary> = admin_channels
                                            .get()
                                            .into_iter()
                                            .filter(|c| c.is_archived())
                                            .collect();
                                        (!archived.is_empty()).then(|| {
                                            let count = archived.len();
                                            let at_cap = admin_channels.with(|l| {
                                                l.iter().filter(|c| !c.is_archived()).count() >= chan_max_active.get()
                                            });
                                            view! {
                                                <section class="mh-ops-card">
                                                    <div class="mh-ops-bar">
                                                        <h3 class="mh-ops-card-title">"Archived channels"</h3>
                                                        <Chip tone="neutral" xs=true>{count.to_string()}</Chip>
                                                    </div>
                                                    <div class="mh-ops-list">
                                                        {archived.into_iter().map(|ch| {
                                                            let slug_unarch = ch.slug.clone();
                                                            let slug_confirm = ch.slug.clone();
                                                            let slug_check = ch.slug.clone();
                                                            let ch_for_edit = ch.clone();
                                                            let edit_btn_id = format!("admin-chan-edit-btn-{}", ch.slug);
                                                            let icon_name = IconName::from_channel_icon_key(&ch.icon);
                                                            let edit_aria = format!("Edit {}", ch.name);
                                                            let unarchive_aria = format!("Unarchive {}", ch.name);
                                                            let confirm_label = format!("Restore {} (#{})?", ch.name, ch.slug);
                                                            let count_label = if ch.message_count == 1 {
                                                                "1 message".to_string()
                                                            } else {
                                                                format!("{} messages", ch.message_count)
                                                            };
                                                            let archived_meta = ch
                                                                .archived_at
                                                                .as_deref()
                                                                .map(|ts| format!("Archived {} · {count_label}", fmt_relative_time(ts)))
                                                                .unwrap_or(count_label);
                                                            view! {
                                                                <div class="mh-admin-chan-row mh-admin-chan-row--archived">
                                                                    <div class="mh-admin-chan-main">
                                                                        <span class="mh-admin-chan-icon" aria-hidden="true">
                                                                            <Icon name=icon_name class="af-icon--sm" />
                                                                        </span>
                                                                        <div class="mh-admin-chan-copy">
                                                                            <div class="mh-admin-chan-title-row">
                                                                                <strong class="mh-admin-chan-name">{ch.name}</strong>
                                                                                <code class="mh-admin-chan-slug">{format!("#{}", ch.slug)}</code>
                                                                                <Chip tone="neutral" xs=true>"Archived"</Chip>
                                                                            </div>
                                                                            {(!ch.description.is_empty()).then(|| view! {
                                                                                <div class="mh-ops-subtext">{ch.description}</div>
                                                                            })}
                                                                            <div class="mh-admin-chan-meta">{archived_meta}</div>
                                                                        </div>
                                                                        <div class="mh-admin-chan-actions">
                                                                            <button
                                                                                id=edit_btn_id
                                                                                type="button"
                                                                                class="af-v2-btn af-v2-btn--sm"
                                                                                data-variant="ghost"
                                                                                aria-label=edit_aria
                                                                                disabled=move || chan_saving.get()
                                                                                on:click=move |_| open_edit_channel(ch_for_edit.clone())
                                                                            >
                                                                                <Icon name=IconName::Pencil class="af-icon--sm" />
                                                                                <span>"Edit"</span>
                                                                            </button>
                                                                            <button
                                                                                type="button"
                                                                                class="af-v2-btn af-v2-btn--sm"
                                                                                data-variant="ghost"
                                                                                data-tone="accent"
                                                                                aria-label=unarchive_aria
                                                                                disabled=move || at_cap || chan_saving.get()
                                                                                on:click=move |_| confirm_archive.set(Some((slug_unarch.clone(), false)))
                                                                            >
                                                                                <span>"Unarchive"</span>
                                                                            </button>
                                                                        </div>
                                                                    </div>
                                                                    {move || {
                                                                        let matching = confirm_archive.get().is_some_and(|(s, want)| s == slug_check && !want);
                                                                        matching.then(|| {
                                                                            let slug_go = slug_confirm.clone();
                                                                            view! {
                                                                                <div class="mh-admin-chan-confirm" role="alert">
                                                                                    <span class="mh-admin-chan-confirm-copy">
                                                                                        {format!("{confirm_label} It will reappear in Chat for all members.")}
                                                                                    </span>
                                                                                    <div class="mh-admin-chan-confirm-btns">
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-btn af-v2-btn--sm"
                                                                                            data-variant="ghost"
                                                                                            disabled=move || chan_saving.get()
                                                                                            on:click=move |_| confirm_archive.set(None)
                                                                                        >
                                                                                            "Cancel"
                                                                                        </button>
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-btn af-v2-btn--sm"
                                                                                            data-tone="accent"
                                                                                            disabled=move || chan_saving.get()
                                                                                            on:click=move |_| set_channel_archived(slug_go.clone(), false)
                                                                                        >
                                                                                            "Unarchive channel"
                                                                                        </button>
                                                                                    </div>
                                                                                </div>
                                                                            }
                                                                        })
                                                                    }}
                                                                </div>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                </section>
                                            }
                                        })
                                    }}
                                </div>
                            }.into_any(),

                            OpsTab::Moderation => view! {
                                <div
                                    id=OpsTab::Moderation.panel_id()
                                    class="mh-ops-panel"
                                    role="tabpanel"
                                    aria-labelledby=OpsTab::Moderation.tab_id()
                                    tabindex="0"
                                >
                                    {move || mod_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Moderation error" body=err />
                                    })}

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h3 class="mh-ops-card-title">"Reported messages"</h3>
                                            <div class="mh-ops-bar-actions">
                                                <div class="af-v2-seg" role="group" aria-label="Report queue filter">
                                                    <button
                                                        type="button"
                                                        class=move || {
                                                            if reports_status.get() == ReportStatus::Open {
                                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                                            } else {
                                                                "af-v2-seg-btn"
                                                            }
                                                        }
                                                        aria-pressed=move || (reports_status.get() == ReportStatus::Open).to_string()
                                                        on:click=move |_| {
                                                            reports_status.set(ReportStatus::Open);
                                                            report_suspend_id.set(None);
                                                            load_moderation();
                                                        }
                                                    >
                                                        {move || {
                                                            let c = ctx.open_reports_count.get();
                                                            if c > 0 {
                                                                format!("Open ({c})")
                                                            } else {
                                                                "Open".to_string()
                                                            }
                                                        }}
                                                    </button>
                                                    <button
                                                        type="button"
                                                        class=move || {
                                                            if reports_status.get() == ReportStatus::Resolved {
                                                                "af-v2-seg-btn af-v2-seg-btn--active"
                                                            } else {
                                                                "af-v2-seg-btn"
                                                            }
                                                        }
                                                        aria-pressed=move || (reports_status.get() == ReportStatus::Resolved).to_string()
                                                        on:click=move |_| {
                                                            reports_status.set(ReportStatus::Resolved);
                                                            report_suspend_id.set(None);
                                                            load_moderation();
                                                        }
                                                    >
                                                        "Resolved"
                                                    </button>
                                                </div>
                                                <button
                                                    type="button"
                                                    class="af-v2-icon-btn"
                                                    data-variant="ghost"
                                                    aria-label="Refresh reports"
                                                    title="Refresh reports"
                                                    disabled=move || mod_loading.get()
                                                    on:click=move |_| load_moderation()
                                                >
                                                    <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                                </button>
                                            </div>
                                        </div>

                                        {move || {
                                            let items = reports_list.get();
                                            if items.is_empty() {
                                                let hint = if reports_status.get() == ReportStatus::Open {
                                                    "No open message reports right now."
                                                } else {
                                                    "No resolved message reports yet."
                                                };
                                                let hint = mod_failed.with(|f| moderation_empty_hint(f, ModerationList::Reports, hint));
                                                view! { <p class="af-v2-hint">{hint}</p> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="mh-ops-list">
                                                        {items.into_iter().map(|rep| {
                                                            let rep_id = rep.id.clone();
                                                            let rep_id_dismiss = rep.id.clone();
                                                            let rep_id_del = rep.id.clone();
                                                            let rep_id_mute = rep.id.clone();
                                                            let rep_id_susp_toggle = rep.id.clone();
                                                            let rep_id_susp_check = rep.id.clone();
                                                            let author_id = rep.author.id.clone();
                                                            let author_name = clean_display_name(&rep.author.display_name);
                                                            let author_is_admin = rep.author.is_admin;
                                                            let channel_slug = rep.channel_slug.clone();
                                                            let channel_for_reason = rep.channel_slug.clone();
                                                            let reporter_label = if rep.reporter_count == 1 {
                                                                "1 report".to_string()
                                                            } else {
                                                                format!("{} reports", rep.reporter_count)
                                                            };
                                                            let is_open_item = rep.status == ReportStatus::Open;
                                                            let message_deleted = rep.message_deleted;
                                                            view! {
                                                                <article class="mh-report-card">
                                                                    <div class="mh-report-card-head">
                                                                        <div class="mh-report-card-meta">
                                                                            <Chip tone="accent" xs=true>{format!("#{channel_slug}")}</Chip>
                                                                            <strong>{author_name}</strong>
                                                                            <span class="mh-muted">{format!("(@{}) · {}", rep.author.username, fmt_relative_time(&rep.created_at))}</span>
                                                                        </div>
                                                                        <div class="mh-report-card-badges">
                                                                            <Chip tone="warn" xs=true>{reporter_label}</Chip>
                                                                            {rep.reasons.into_iter().map(|reason| {
                                                                                view! { <Chip tone="neutral" xs=true>{reason.label()}</Chip> }
                                                                            }).collect_view()}
                                                                            {message_deleted.then(|| view! { <Chip tone="bad" xs=true>"Deleted"</Chip> })}
                                                                            {rep.resolution_action.map(|act| view! { <Chip tone="ok" xs=true>{act.label()}</Chip> })}
                                                                        </div>
                                                                    </div>

                                                                    <blockquote class="mh-report-excerpt">{rep.message_excerpt}</blockquote>

                                                                    {(!rep.notes.is_empty()).then(|| view! {
                                                                        <ul class="mh-report-notes">
                                                                            {rep.notes.into_iter().map(|n| view! { <li>{n}</li> }).collect_view()}
                                                                        </ul>
                                                                    })}

                                                                    {if is_open_item {
                                                                        let rep_id_busy = rep_id.clone();
                                                                        view! {
                                                                            <div class="mh-report-actions">
                                                                                <button
                                                                                    type="button"
                                                                                    class="af-v2-btn af-v2-btn--xs"
                                                                                    data-variant="ghost"
                                                                                    disabled=move || resolving_report_id.get().is_some()
                                                                                    on:click=move |_| resolve_report(rep_id_dismiss.clone(), ReportResolveAction::Dismiss, None)
                                                                                >
                                                                                    "Dismiss"
                                                                                </button>
                                                                                {(!message_deleted).then(|| view! {
                                                                                    <button
                                                                                        type="button"
                                                                                        class="af-v2-btn af-v2-btn--xs"
                                                                                        data-tone="bad"
                                                                                        disabled=move || resolving_report_id.get().is_some()
                                                                                        on:click=move |_| resolve_report(rep_id_del.clone(), ReportResolveAction::DeleteMessage, None)
                                                                                    >
                                                                                        <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                                                        <span>"Delete message"</span>
                                                                                    </button>
                                                                                })}
                                                                                {(!author_is_admin).then(|| {
                                                                                    let default_reason = format!("Reported message in #{channel_for_reason}");
                                                                                    view! {
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-btn af-v2-btn--xs"
                                                                                            data-tone="warn"
                                                                                            disabled=move || resolving_report_id.get().is_some()
                                                                                            on:click=move |_| resolve_report(rep_id_mute.clone(), ReportResolveAction::MuteAuthor, Some(24))
                                                                                        >
                                                                                            <Icon name=IconName::VolumeX class="af-icon--sm" />
                                                                                            <span>"Timeout 24h"</span>
                                                                                        </button>
                                                                                        <button
                                                                                            type="button"
                                                                                            class="af-v2-btn af-v2-btn--xs"
                                                                                            data-tone="bad"
                                                                                            disabled=move || resolving_report_id.get().is_some() || ban_saving.get()
                                                                                            on:click=move |_| {
                                                                                                if report_suspend_id.get_untracked().as_deref() == Some(rep_id_susp_toggle.as_str()) {
                                                                                                    report_suspend_id.set(None);
                                                                                                } else {
                                                                                                    report_suspend_hours.set("24".to_string());
                                                                                                    report_suspend_reason.set(default_reason.clone());
                                                                                                    report_suspend_id.set(Some(rep_id_susp_toggle.clone()));
                                                                                                }
                                                                                            }
                                                                                        >
                                                                                            <Icon name=IconName::Ban class="af-icon--sm" />
                                                                                            <span>"Suspend"</span>
                                                                                        </button>
                                                                                    }
                                                                                })}
                                                                            </div>
                                                                            {move || {
                                                                                let is_suspending = report_suspend_id.get().as_deref() == Some(rep_id_susp_check.as_str());
                                                                                let uid_for_ban = author_id.clone();
                                                                                let dur_id = format!("report-susp-dur-{rep_id_busy}");
                                                                                let dur_for = dur_id.clone();
                                                                                let reason_id = format!("report-susp-reason-{rep_id_busy}");
                                                                                let reason_for = reason_id.clone();
                                                                                is_suspending.then(move || view! {
                                                                                    <div class="mh-report-suspend-box">
                                                                                        <div class="af-v2-field-row">
                                                                                            <div class="af-v2-field">
                                                                                                <label class="af-v2-label" for=dur_for>"Suspension length"</label>
                                                                                                <select
                                                                                                    id=dur_id
                                                                                                    class="af-v2-select"
                                                                                                    prop:value=move || report_suspend_hours.get()
                                                                                                    on:change=move |ev| report_suspend_hours.set(event_target_value(&ev))
                                                                                                >
                                                                                                    <option value="24">"24 hours"</option>
                                                                                                    <option value="168">"7 days"</option>
                                                                                                    <option value="720">"30 days"</option>
                                                                                                    <option value="">"Permanent"</option>
                                                                                                </select>
                                                                                            </div>
                                                                                            <div class="af-v2-field">
                                                                                                <label class="af-v2-label" for=reason_for>"Reason"</label>
                                                                                                <input
                                                                                                    id=reason_id
                                                                                                    type="text"
                                                                                                    class="af-v2-input"
                                                                                                    maxlength=MAX_BAN_REASON_CHARS as i64
                                                                                                    prop:value=move || report_suspend_reason.get()
                                                                                                    on:input=move |ev| report_suspend_reason.set(event_target_value(&ev))
                                                                                                />
                                                                                            </div>
                                                                                        </div>
                                                                                        <div class="mh-report-actions">
                                                                                            <button
                                                                                                type="button"
                                                                                                class="af-v2-btn af-v2-btn--xs"
                                                                                                data-tone="bad"
                                                                                                disabled=move || ban_saving.get()
                                                                                                on:click=move |_| {
                                                                                                    submit_ban_for(
                                                                                                        uid_for_ban.clone(),
                                                                                                        report_suspend_hours.get_untracked(),
                                                                                                        report_suspend_reason.get_untracked(),
                                                                                                        false,
                                                                                                    );
                                                                                                }
                                                                                            >
                                                                                                {move || if ban_saving.get() { "Suspending..." } else { "Confirm suspend" }}
                                                                                            </button>
                                                                                            <button
                                                                                                type="button"
                                                                                                class="af-v2-btn af-v2-btn--xs"
                                                                                                data-variant="ghost"
                                                                                                on:click=move |_| report_suspend_id.set(None)
                                                                                            >
                                                                                                "Cancel"
                                                                                            </button>
                                                                                        </div>
                                                                                    </div>
                                                                                })
                                                                            }}
                                                                        }.into_any()
                                                                    } else {
                                                                        let resolved_meta = match (rep.resolved_by, rep.resolved_at) {
                                                                            (Some(by), Some(at)) => format!(
                                                                                "Reviewed by {} · {}",
                                                                                clean_display_name(&by.display_name),
                                                                                fmt_relative_time(&at)
                                                                            ),
                                                                            (None, Some(at)) => format!("Reviewed {}", fmt_relative_time(&at)),
                                                                            _ => "Reviewed".to_string(),
                                                                        };
                                                                        view! {
                                                                            <div class="mh-ops-subtext">{resolved_meta}</div>
                                                                        }.into_any()
                                                                    }}
                                                                </article>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            }
                                        }}
                                    </section>

                                    <div class="mh-ops-two-col">
                                        <section class="mh-ops-card">
                                            <h3 class="mh-ops-card-title">"Timeout member in Chat"</h3>
                                            <form class="mh-ops-form" on:submit=apply_mute>
                                                <div class="af-v2-field-row">
                                                    <div class="af-v2-field">
                                                        <label class="af-v2-label" for="ops-mute-user">"Member"</label>
                                                        <select
                                                            id="ops-mute-user"
                                                            class="af-v2-select"
                                                            prop:value=move || mute_user_id.get()
                                                            on:change=move |ev| mute_user_id.set(event_target_value(&ev))
                                                        >
                                                            {move || {
                                                                let members: Vec<UserSummary> = users_list
                                                                    .get()
                                                                    .into_iter()
                                                                    .filter(|u| !u.is_admin && u.id != "system-mchub-bot")
                                                                    .collect();
                                                                if members.is_empty() {
                                                                    view! { <option value="">"No non-admin members"</option> }.into_any()
                                                                } else {
                                                                    members.into_iter().map(|u| {
                                                                        view! { <option value=u.id>{format!("{} (@{})", clean_display_name(&u.display_name), u.username)}</option> }
                                                                    }).collect_view().into_any()
                                                                }
                                                            }}
                                                        </select>
                                                    </div>
                                                    <div class="af-v2-field">
                                                        <label class="af-v2-label" for="ops-mute-duration">"Duration"</label>
                                                        <select
                                                            id="ops-mute-duration"
                                                            class="af-v2-select"
                                                            prop:value=move || mute_minutes.get().to_string()
                                                            on:change=move |ev| {
                                                                if let Ok(mins) = event_target_value(&ev).parse::<i64>() {
                                                                    mute_minutes.set(mins);
                                                                }
                                                            }
                                                        >
                                                            <option value="15">"15 minutes"</option>
                                                            <option value="60">"1 hour"</option>
                                                            <option value="1440">"24 hours"</option>
                                                            <option value="10080">"7 days"</option>
                                                        </select>
                                                    </div>
                                                </div>
                                                <div class="af-v2-field">
                                                    <label class="af-v2-label" for="ops-mute-reason">"Reason (optional)"</label>
                                                    <input
                                                        id="ops-mute-reason"
                                                        type="text"
                                                        class="af-v2-input"
                                                        maxlength=MAX_MUTE_REASON_CHARS as i64
                                                        placeholder="e.g. Unmarked spoilers in #movies"
                                                        prop:value=move || mute_reason.get()
                                                        on:input=move |ev| mute_reason.set(event_target_value(&ev))
                                                    />
                                                </div>
                                                <div class="af-v2-toolbar-group">
                                                    <button
                                                        type="submit"
                                                        class="af-v2-btn-primary af-v2-btn-primary--sm"
                                                        disabled=move || mute_saving.get()
                                                    >
                                                        <Icon name=IconName::VolumeX class="af-icon--sm" />
                                                        <span>{move || if mute_saving.get() { "Applying..." } else { "Apply timeout" }}</span>
                                                    </button>
                                                </div>
                                            </form>
                                        </section>

                                        <section class="mh-ops-card">
                                            <h3 class="mh-ops-card-title">"Suspend account"</h3>
                                            <form class="mh-ops-form" on:submit=apply_ban>
                                                <div class="af-v2-field-row">
                                                    <div class="af-v2-field">
                                                        <label class="af-v2-label" for="ops-ban-user">"Member"</label>
                                                        <select
                                                            id="ops-ban-user"
                                                            class="af-v2-select"
                                                            prop:value=move || ban_user_id.get()
                                                            on:change=move |ev| {
                                                                ban_user_id.set(event_target_value(&ev));
                                                                confirm_purge.set(false);
                                                            }
                                                        >
                                                            {move || {
                                                                let members: Vec<UserSummary> = users_list
                                                                    .get()
                                                                    .into_iter()
                                                                    .filter(|u| !u.is_admin && u.id != "system-mchub-bot")
                                                                    .collect();
                                                                if members.is_empty() {
                                                                    view! { <option value="">"No non-admin members"</option> }.into_any()
                                                                } else {
                                                                    members.into_iter().map(|u| {
                                                                        view! { <option value=u.id>{format!("{} (@{})", clean_display_name(&u.display_name), u.username)}</option> }
                                                                    }).collect_view().into_any()
                                                                }
                                                            }}
                                                        </select>
                                                    </div>
                                                    <div class="af-v2-field">
                                                        <label class="af-v2-label" for="ops-ban-duration">"Duration"</label>
                                                        <select
                                                            id="ops-ban-duration"
                                                            class="af-v2-select"
                                                            prop:value=move || ban_hours.get()
                                                            on:change=move |ev| ban_hours.set(event_target_value(&ev))
                                                        >
                                                            <option value="24">"24 hours"</option>
                                                            <option value="168">"7 days"</option>
                                                            <option value="720">"30 days"</option>
                                                            <option value="">"Permanent"</option>
                                                        </select>
                                                    </div>
                                                </div>
                                                <div class="af-v2-field">
                                                    <label class="af-v2-label" for="ops-ban-reason">"Reason"</label>
                                                    <input
                                                        id="ops-ban-reason"
                                                        type="text"
                                                        class="af-v2-input"
                                                        maxlength=MAX_BAN_REASON_CHARS as i64
                                                        placeholder="e.g. Repeated harassment after warning"
                                                        prop:value=move || ban_reason.get()
                                                        on:input=move |ev| ban_reason.set(event_target_value(&ev))
                                                    />
                                                </div>
                                                <div class="mh-report-actions">
                                                    <button
                                                        type="submit"
                                                        class="af-v2-btn af-v2-btn--sm"
                                                        data-tone="bad"
                                                        disabled=move || ban_saving.get()
                                                    >
                                                        <Icon name=IconName::Ban class="af-icon--sm" />
                                                        <span>{move || if ban_saving.get() { "Suspending..." } else { "Suspend" }}</span>
                                                    </button>
                                                    {move || {
                                                        if confirm_purge.get() {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--sm"
                                                                    data-tone="bad"
                                                                    disabled=move || purging_user.get()
                                                                    on:click=purge_selected_user_messages
                                                                >
                                                                    {move || if purging_user.get() { "Purging..." } else { "Confirm purge" }}
                                                                </button>
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--sm"
                                                                    data-variant="ghost"
                                                                    on:click=move |_| confirm_purge.set(false)
                                                                >
                                                                    "Cancel"
                                                                </button>
                                                            }.into_any()
                                                        } else {
                                                            view! {
                                                                <button
                                                                    type="button"
                                                                    class="af-v2-btn af-v2-btn--sm"
                                                                    data-variant="ghost"
                                                                    disabled=move || purging_user.get() || ban_user_id.with(|u| u.is_empty())
                                                                    on:click=move |_| confirm_purge.set(true)
                                                                >
                                                                    <Icon name=IconName::Trash2 class="af-icon--sm" />
                                                                    <span>"Purge messages"</span>
                                                                </button>
                                                            }.into_any()
                                                        }
                                                    }}
                                                </div>
                                            </form>
                                        </section>
                                    </div>

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h3 class="mh-ops-card-title">"Suspended accounts"</h3>
                                        </div>
                                        {move || {
                                            let bans = bans_list.get();
                                            if bans.is_empty() {
                                                let hint = mod_failed.with(|f| moderation_empty_hint(f, ModerationList::Suspensions, "No accounts are currently suspended."));
                                                view! { <p class="af-v2-hint">{hint}</p> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="mh-ops-list">
                                                        {bans.into_iter().map(|b| {
                                                            let uid = b.user.id.clone();
                                                            let expiry_label = match b.banned_until.as_deref() {
                                                                Some(until) => format!("until {}", fmt_date_time(until)),
                                                                None => "permanent".to_string(),
                                                            };
                                                            view! {
                                                                <div class="mh-ops-list-row">
                                                                    <div>
                                                                        <strong>{clean_display_name(&b.user.display_name)}</strong>
                                                                        <span class="mh-muted">{format!(" (@{}) · {expiry_label}", b.user.username)}</span>
                                                                        <div class="mh-ops-subtext">{b.reason}</div>
                                                                    </div>
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn af-v2-btn--xs"
                                                                        on:click=move |_| remove_ban(uid.clone())
                                                                    >
                                                                        "Unban"
                                                                    </button>
                                                                </div>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            }
                                        }}
                                    </section>

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h3 class="mh-ops-card-title">"Active timeouts"</h3>
                                            <button
                                                type="button"
                                                class="af-v2-icon-btn"
                                                data-variant="ghost"
                                                aria-label="Refresh timeouts"
                                                title="Refresh timeouts"
                                                disabled=move || mod_loading.get()
                                                on:click=move |_| load_moderation()
                                            >
                                                <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                            </button>
                                        </div>
                                        {move || {
                                            let mutes = mutes_list.get();
                                            if mutes.is_empty() {
                                                let hint = mod_failed.with(|f| moderation_empty_hint(f, ModerationList::Timeouts, "No members are currently timed out."));
                                                view! { <p class="af-v2-hint">{hint}</p> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="mh-ops-list">
                                                        {mutes.into_iter().map(|m| {
                                                            let uid = m.user.id.clone();
                                                            view! {
                                                                <div class="mh-ops-list-row">
                                                                    <div>
                                                                        <strong>{clean_display_name(&m.user.display_name)}</strong>
                                                                        <span class="mh-muted">{format!(" (@{}) · until {}", m.user.username, fmt_date_time(&m.muted_until))}</span>
                                                                        {m.reason.map(|r| view! { <div class="mh-ops-subtext">{r}</div> })}
                                                                    </div>
                                                                    <button
                                                                        type="button"
                                                                        class="af-v2-btn af-v2-btn--xs"
                                                                        on:click=move |_| remove_mute(uid.clone())
                                                                    >
                                                                        "Remove"
                                                                    </button>
                                                                </div>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            }
                                        }}
                                    </section>

                                    {move || {
                                        (tube_users.with(Option::is_some) || tube_users_error.with(Option::is_some)).then(|| view! {
                                            <section class="mh-ops-card mh-tube-access" aria-labelledby="ops-tube-access-title">
                                                <div class="mh-ops-bar">
                                                    <h3 id="ops-tube-access-title" class="mh-ops-card-title">"YouTube access"</h3>
                                                    <button
                                                        type="button"
                                                        class="af-v2-icon-btn"
                                                        data-variant="ghost"
                                                        aria-label="Refresh YouTube access"
                                                        title="Refresh YouTube access"
                                                        disabled=move || tube_users_loading.get()
                                                        on:click=move |_| load_tube_users()
                                                    >
                                                        <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                                    </button>
                                                </div>
                                                <p class="af-v2-hint">
                                                    "Choose who can browse and watch YouTube in McHub. Turning it off hides YouTube for that member on every device."
                                                </p>
                                                {move || tube_users_error.get().map(|err| view! {
                                                    <Callout tone="bad" title="Could not load YouTube access" body=err />
                                                })}
                                                {move || {
                                                    let rows = tube_users.get().unwrap_or_default();
                                                    if rows.is_empty() {
                                                        return view! { <p class="af-v2-hint">"No members yet."</p> }.into_any();
                                                    }
                                                    view! {
                                                        <div class="mh-ops-list">
                                                            {rows.into_iter().map(|row| {
                                                                let name = clean_display_name(&row.display_name);
                                                                let enabled = row.tube_enabled;
                                                                let uid_busy = row.user_id.clone();
                                                                let uid_click = row.user_id.clone();
                                                                let name_click = name.clone();
                                                                let aria = format!("YouTube access for {name}");
                                                                view! {
                                                                    <div class="mh-ops-list-row">
                                                                        <div>
                                                                            <strong>{name}</strong>
                                                                            <span class="mh-muted">{format!(" (@{})", row.username)}</span>
                                                                            {row.is_admin.then(|| view! {
                                                                                <span class="mh-tube-access-admin"><Chip tone="accent" xs=true>"Admin"</Chip></span>
                                                                            })}
                                                                        </div>
                                                                        <button
                                                                            type="button"
                                                                            class="mh-tube-access-toggle"
                                                                            role="switch"
                                                                            aria-checked=enabled.to_string()
                                                                            aria-label=aria
                                                                            disabled=move || tube_toggling_user.get().is_some()
                                                                            aria-busy=move || {
                                                                                (tube_toggling_user.get().as_deref() == Some(uid_busy.as_str())).to_string()
                                                                            }
                                                                            on:click=move |_| toggle_tube_access(uid_click.clone(), name_click.clone(), !enabled)
                                                                        >
                                                                            <span
                                                                                class=if enabled {
                                                                                    "mh-switch mh-switch--sm mh-switch--on"
                                                                                } else {
                                                                                    "mh-switch mh-switch--sm"
                                                                                }
                                                                                aria-hidden="true"
                                                                            >
                                                                                <span class="mh-switch-thumb"></span>
                                                                            </span>
                                                                            <span class="mh-tube-access-state">{if enabled { "On" } else { "Off" }}</span>
                                                                        </button>
                                                                    </div>
                                                                }
                                                            }).collect_view()}
                                                        </div>
                                                    }
                                                    .into_any()
                                                }}
                                            </section>
                                        })
                                    }}

                                    <section class="mh-ops-card">
                                        <h3 class="mh-ops-card-title">"Admin audit trail"</h3>
                                        {move || {
                                            let entries = audit_list.get();
                                            if entries.is_empty() {
                                                let hint = mod_failed.with(|f| moderation_empty_hint(f, ModerationList::Audit, "No admin actions recorded yet."));
                                                view! { <p class="af-v2-hint">{hint}</p> }.into_any()
                                            } else {
                                                view! {
                                                    <div class="mh-ops-list">
                                                        {entries.into_iter().map(|entry| {
                                                            let raw_action = entry.action.clone();
                                                            let action_label = audit_action_label(&entry.action);
                                                            let summary = humanize_audit_summary(&entry.summary);
                                                            view! {
                                                                <div class="mh-audit-row">
                                                                    <div class="mh-audit-head">
                                                                        <span title=raw_action>
                                                                            <Chip tone="neutral" xs=true>{action_label}</Chip>
                                                                        </span>
                                                                        <span class="mh-muted">{format!("{} · {}", entry.actor_name, fmt_relative_time(&entry.created_at))}</span>
                                                                    </div>
                                                                    <div class="mh-audit-summary">{summary}</div>
                                                                </div>
                                                            }
                                                        }).collect_view()}
                                                    </div>
                                                }.into_any()
                                            }
                                        }}
                                    </section>
                                </div>
                            }.into_any(),

                            OpsTab::Backups => view! {
                                <div
                                    id=OpsTab::Backups.panel_id()
                                    class="mh-ops-panel"
                                    role="tabpanel"
                                    aria-labelledby=OpsTab::Backups.tab_id()
                                    tabindex="0"
                                >
                                    <div class="mh-ops-bar">
                                        <span class="mh-ops-caption">"Alerts, local SQLite snapshots & off-site S3 status"</span>
                                        <button
                                            type="button"
                                            class="af-v2-btn af-v2-btn--sm"
                                            data-variant="ghost"
                                            disabled=move || ops_loading.get()
                                            on:click=move |_| load_backups_and_ops()
                                        >
                                            <Icon name=IconName::RefreshCw class="af-icon--sm" />
                                            <span>"Refresh"</span>
                                        </button>
                                    </div>

                                    {move || ops_error.get().map(|err| view! {
                                        <Callout tone="bad" title="Operations request failed" body=err />
                                    })}

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h3 class="mh-ops-card-title">"Outbound alerts & webhooks"</h3>
                                            <button
                                                type="button"
                                                class="af-v2-btn af-v2-btn--sm"
                                                disabled=move || alert_testing.get() || ops_loading.get()
                                                on:click=run_test_alert
                                            >
                                                <Icon name=IconName::BellRing class="af-icon--sm" />
                                                <span>{move || if alert_testing.get() { "Sending..." } else { "Send test alert" }}</span>
                                            </button>
                                        </div>

                                        {move || ops_status_error.get().map(|err| view! {
                                            <Callout tone="bad" title="Couldn't load the alert details" body=err />
                                        })}
                                        {move || (ops_loading.get() && ops_status.with(Option::is_none)).then(|| view! {
                                            <div class="mh-ops-list" aria-busy="true" aria-label="Loading alert details">
                                                <div class="af-v2-skeleton mh-skeleton--row" />
                                                <div class="af-v2-skeleton mh-skeleton--row" />
                                            </div>
                                        })}
                                        {move || ops_status.get().map(|st| {
                                            let ch = if st.alert_channels.is_empty() {
                                                "None configured".to_string()
                                            } else {
                                                st.alert_channels.join(", ")
                                            };
                                            let pending_label = if st.alert_outbox.pending_count == 1 {
                                                "1 pending".to_string()
                                            } else {
                                                format!("{} pending", st.alert_outbox.pending_count)
                                            };
                                            let failed_label = if st.alert_outbox.failed_last_24h == 1 {
                                                "1 failed".to_string()
                                            } else {
                                                format!("{} failed", st.alert_outbox.failed_last_24h)
                                            };
                                            let last_error_text = alert_last_error_text(
                                                st.alert_outbox.last_error.as_deref(),
                                                st.alert_outbox.last_error_at.as_deref().map(fmt_relative_time),
                                            );
                                            view! {
                                                <dl class="af-v2-facts mh-ops-facts">
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Alert targets"</dt>
                                                        <dd class="af-v2-fact-value">{ch}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Vote spike threshold"</dt>
                                                        <dd class="af-v2-fact-value">{format!("{}+ votes", st.alert_vote_threshold)}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Outbox queue"</dt>
                                                        <dd class="af-v2-fact-value">{pending_label}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Alert failures (24h)"</dt>
                                                        <dd class="af-v2-fact-value">{failed_label}</dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Just Added webhook"</dt>
                                                        <dd class="af-v2-fact-value">
                                                            {if st.ingest_webhook_configured {
                                                                format!("Enabled ({}s debounce · {} posts/7d)", st.ingest_debounce_secs, st.recent_ingest_posts)
                                                            } else {
                                                                "Not configured".to_string()
                                                            }}
                                                        </dd>
                                                    </div>
                                                    <div class="af-v2-fact">
                                                        <dt class="af-v2-fact-label">"Chat rate limit"</dt>
                                                        <dd class="af-v2-fact-value">{format!("{} msgs / {}s", st.chat_rate_limit_max, st.chat_rate_limit_window_secs)}</dd>
                                                    </div>
                                                    <div class="af-v2-fact mh-ops-fact--wide">
                                                        <dt class="af-v2-fact-label">"Last alert error"</dt>
                                                        <dd class="af-v2-fact-value mh-ops-error-value">{last_error_text}</dd>
                                                    </div>
                                                </dl>
                                            }
                                        })}

                                        {move || alert_test_result.get().map(|res| {
                                            if res.attempted == 0 {
                                                view! {
                                                    <Callout tone="warn" title="No alert webhook channels configured" body="Set Discord, ntfy, Pushover, Gotify, or Telegram env vars in .env to enable push alerts." />
                                                }.into_any()
                                            } else if res.errors.is_empty() {
                                                view! {
                                                    <Callout tone="ok" title="Test alert delivered" body=format!("Queued via outbox and delivered to {}/{} channel(s): {}", res.succeeded, res.attempted, res.channels.join(", ")) />
                                                }.into_any()
                                            } else if res.succeeded > 0 {
                                                view! {
                                                    <Callout tone="warn" title="Test alert partially delivered" body=format!("{}/{} delivered; {} queued for retry — {}", res.succeeded, res.attempted, res.pending, res.errors.join(" · ")) />
                                                }.into_any()
                                            } else if res.pending > 0 {
                                                view! {
                                                    <Callout tone="bad" title="Test alert failed — queued for retry" body=format!("{} channel(s) will retry automatically: {}", res.pending, res.errors.join(" · ")) />
                                                }.into_any()
                                            } else {
                                                view! {
                                                    <Callout tone="bad" title="Test alert failed" body=res.errors.join(" · ") />
                                                }.into_any()
                                            }
                                        })}
                                    </section>

                                    <section class="mh-ops-card">
                                        <div class="mh-ops-bar">
                                            <h3 class="mh-ops-card-title">"Automatic database backups"</h3>
                                            <button
                                                type="button"
                                                class="af-v2-btn-primary af-v2-btn-primary--sm"
                                                disabled=move || backup_running.get()
                                                on:click=run_backup_now
                                            >
                                                <Icon name=IconName::Database class="af-icon--sm" />
                                                <span>{move || if backup_running.get() { "Backing up..." } else { "Run backup now" }}</span>
                                            </button>
                                        </div>

                                        {move || {
                                            let Some(b) = backups_data.get() else {
                                                return ops_loading.get().then(|| view! {
                                                    <div class="mh-ops-list" aria-busy="true" aria-label="Loading backups">
                                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                                    </div>
                                                }).into_any();
                                            };
                                            let backup_dir = b.backup_dir.clone();
                                            let sample_file = b
                                                .backups
                                                .first()
                                                .map(|f| f.filename.clone())
                                                .unwrap_or_else(|| "mchub-backup-YYYYMMDD-HHMMSS.sqlite".to_string());
                                            view! {
                                                <>
                                                    <p class="af-v2-hint">
                                                        {format!(
                                                            "{} · every {}h · keeping newest {}. Restores are performed from the server host.",
                                                            if b.enabled { "Automatic" } else { "Manual only" },
                                                            b.interval_hours,
                                                            b.retain_count,
                                                        )}
                                                    </p>
                                                    {if b.backups.is_empty() {
                                                        view! { <p class="af-v2-hint">"No backups saved yet. Click Run backup now to create a snapshot."</p> }.into_any()
                                                    } else {
                                                        view! {
                                                            <div class="mh-ops-list">
                                                                {b.backups.into_iter().map(|f| {
                                                                    let size_label = if f.bytes >= 1_048_576 {
                                                                        format!("{:.1} MB", f.bytes as f64 / 1_048_576.0)
                                                                    } else {
                                                                        format!("{} KB", (f.bytes / 1024).max(1))
                                                                    };
                                                                    let download_href = format!(
                                                                        "/api/hub/admin/backups/{}/download",
                                                                        encode_uri_component(&f.filename)
                                                                    );
                                                                    let download_name = f.filename.clone();
                                                                    let download_aria = format!("Download backup {}", f.filename);
                                                                    view! {
                                                                        <div class="mh-ops-list-row mh-ops-backup-row">
                                                                            <div class="mh-ops-backup-meta">
                                                                                <code class="mh-ops-filename">{f.filename}</code>
                                                                                <span class="mh-muted">{format!("{size_label} · {}", fmt_date_time(&f.created_at))}</span>
                                                                            </div>
                                                                            <a
                                                                                class="af-v2-btn af-v2-btn--sm mh-ops-backup-dl"
                                                                                href=download_href
                                                                                download=download_name
                                                                                aria-label=download_aria
                                                                            >
                                                                                <Icon name=IconName::Download class="af-icon--sm" />
                                                                                <span>"Download"</span>
                                                                            </a>
                                                                        </div>
                                                                    }
                                                                }).collect_view()}
                                                            </div>
                                                        }.into_any()
                                                    }}
                                                    {(!b.pre_migration_backups.is_empty()).then(|| {
                                                        let pre_count = b.pre_migration_backups.len();
                                                        let pre_retain = b.pre_migration_retain_count;
                                                        view! {
                                                            <details class="mh-ops-details">
                                                                <summary class="mh-ops-details-summary">
                                                                    {format!("Pre-migration snapshots ({pre_count})")}
                                                                </summary>
                                                                {(pre_retain > 0).then(|| view! {
                                                                    <p class="af-v2-hint">
                                                                        {format!("Captured automatically before schema migrations · keeping newest {pre_retain}.")}
                                                                    </p>
                                                                })}
                                                                <div class="mh-ops-list">
                                                                    {b.pre_migration_backups.into_iter().map(|f| {
                                                                        let size_label = if f.bytes >= 1_048_576 {
                                                                            format!("{:.1} MB", f.bytes as f64 / 1_048_576.0)
                                                                        } else {
                                                                            format!("{} KB", (f.bytes / 1024).max(1))
                                                                        };
                                                                        let download_href = format!(
                                                                            "/api/hub/admin/backups/{}/download",
                                                                            encode_uri_component(&f.filename)
                                                                        );
                                                                        let download_name = f.filename.clone();
                                                                        let download_aria = format!("Download pre-migration snapshot {}", f.filename);
                                                                        view! {
                                                                            <div class="mh-ops-list-row mh-ops-backup-row">
                                                                                <div class="mh-ops-backup-meta">
                                                                                    <code class="mh-ops-filename">{f.filename}</code>
                                                                                    <span class="mh-muted">{format!("{size_label} · {}", fmt_date_time(&f.created_at))}</span>
                                                                                </div>
                                                                                <a
                                                                                    class="af-v2-btn af-v2-btn--sm mh-ops-backup-dl"
                                                                                    href=download_href
                                                                                    download=download_name
                                                                                    aria-label=download_aria
                                                                                >
                                                                                    <Icon name=IconName::Download class="af-icon--sm" />
                                                                                    <span>"Download"</span>
                                                                                </a>
                                                                            </div>
                                                                        }
                                                                    }).collect_view()}
                                                                </div>
                                                            </details>
                                                        }
                                                    })}
                                                    <details class="mh-ops-details">
                                                        <summary class="mh-ops-details-summary">"Where backups are stored"</summary>
                                                        <code class="mh-ops-path">{backup_dir.clone()}</code>
                                                    </details>
                                                    <details class="mh-ops-details">
                                                        <summary class="mh-ops-details-summary">"How to restore a backup"</summary>
                                                        <p class="af-v2-hint">"Stop McHub, replace the database file with a snapshot, then start McHub again:"</p>
                                                        <code class="mh-ops-path">{format!("cp {backup_dir}/{sample_file} /path/to/mchub/mchub.db")}</code>
                                                    </details>
                                                </>
                                            }
                                            .into_any()
                                        }}
                                    </section>

                                    {move || {
                                        // The S3 panel below owns configuration, listing, probing and pruning; this card
                                        // only reports the scheduler's last upload, so it is hidden while S3 is disabled.
                                        let s3_enabled = backups_data
                                            .get()
                                            .map(|b| b.s3.enabled)
                                            .or_else(|| ops_status.get().map(|o| o.backup_s3.enabled))
                                            .unwrap_or(false);
                                        s3_enabled.then(|| view! {
                                    <section class="mh-ops-card" aria-labelledby="ops-s3-backups-title">
                                        <div class="mh-ops-bar">
                                            <h3 id="ops-s3-backups-title" class="mh-ops-card-title">"Last off-site upload"</h3>
                                            {move || {
                                                let s3_opt = backups_data
                                                    .get()
                                                    .map(|b| b.s3)
                                                    .or_else(|| ops_status.get().map(|o| o.backup_s3));
                                                s3_opt.map(|s3| {
                                                    let (tone, label) = s3_status_chip(&s3);
                                                    view! { <Chip tone=tone xs=true>{label}</Chip> }
                                                })
                                            }}
                                        </div>

                                        {move || {
                                            let s3_opt = backups_data
                                                .get()
                                                .map(|b| b.s3)
                                                .or_else(|| ops_status.get().map(|o| o.backup_s3));
                                            let Some(s3) = s3_opt else {
                                                return ops_loading.get().then(|| view! {
                                                    <div class="mh-ops-list" aria-busy="true" aria-label="Loading S3 backup status">
                                                        <div class="af-v2-skeleton mh-skeleton--row" />
                                                    </div>
                                                }).into_any();
                                            };
                                            if !s3.enabled {
                                                return view! {
                                                    <p class="af-v2-hint">
                                                        "Local snapshots only. Set MCHUB_BACKUP_S3_* variables in .env to mirror SQLite backups to S3-compatible storage."
                                                    </p>
                                                }
                                                .into_any();
                                            }
                                            let bucket_text = s3
                                                .bucket
                                                .clone()
                                                .unwrap_or_else(|| "Configured".to_string());
                                            let prefix_text = s3_prefix_display(s3.prefix.as_deref());
                                            let outcome_text = s3_last_outcome_label(&s3);
                                            let upload_time_text = match s3.last_upload_at.as_deref() {
                                                Some(ts) => format!("{} ({})", fmt_date_time(ts), fmt_relative_time(ts)),
                                                None => "Not yet run".to_string(),
                                            };
                                            let last_filename = s3.last_filename.clone();
                                            let last_error = s3.last_error.clone();
                                            let failed = s3.last_outcome == Some(S3BackupUploadOutcome::Failed);
                                            view! {
                                                <>
                                                    <dl class="af-v2-facts mh-ops-facts">
                                                        <div class="af-v2-fact">
                                                            <dt class="af-v2-fact-label">"Bucket"</dt>
                                                            <dd class="af-v2-fact-value">
                                                                <code class="mh-ops-filename">{bucket_text}</code>
                                                            </dd>
                                                        </div>
                                                        <div class="af-v2-fact">
                                                            <dt class="af-v2-fact-label">"Prefix"</dt>
                                                            <dd class="af-v2-fact-value">
                                                                <code class="mh-ops-filename">{prefix_text}</code>
                                                            </dd>
                                                        </div>
                                                        <div class="af-v2-fact">
                                                            <dt class="af-v2-fact-label">"Last outcome"</dt>
                                                            <dd class="af-v2-fact-value">{outcome_text}</dd>
                                                        </div>
                                                        <div class="af-v2-fact">
                                                            <dt class="af-v2-fact-label">"Last upload"</dt>
                                                            <dd class="af-v2-fact-value">{upload_time_text}</dd>
                                                        </div>
                                                        {last_filename.map(|file| view! {
                                                            <div class="af-v2-fact mh-ops-fact--wide">
                                                                <dt class="af-v2-fact-label">"Last snapshot"</dt>
                                                                <dd class="af-v2-fact-value">
                                                                    <code class="mh-ops-filename">{file}</code>
                                                                </dd>
                                                            </div>
                                                        })}
                                                        {last_error.map(|err| view! {
                                                            <div class="af-v2-fact mh-ops-fact--wide">
                                                                <dt class="af-v2-fact-label">"Last S3 error"</dt>
                                                                <dd class="af-v2-fact-value mh-ops-error-value">{err}</dd>
                                                            </div>
                                                        })}
                                                    </dl>
                                                    {failed.then(|| view! {
                                                        <p class="af-v2-hint">
                                                            "Local SQLite snapshots are preserved on disk even when an off-site S3 upload fails."
                                                        </p>
                                                    })}
                                                </>
                                            }
                                            .into_any()
                                        }}
                                    </section>
                                        })
                                    }}

                                    <crate::admin_s3_backups::AdminS3BackupsPanel />
                                </div>
                            }.into_any(),

                            OpsTab::Updates => view! {
                                <div
                                    id=OpsTab::Updates.panel_id()
                                    class="mh-ops-panel"
                                    role="tabpanel"
                                    aria-labelledby=OpsTab::Updates.tab_id()
                                    tabindex="0"
                                >
                                    <crate::admin_updates::AdminUpdatesPanel
                                        active=Signal::derive(move || {
                                            open.get() && active_tab.get() == OpsTab::Updates
                                        })
                                        dismiss_subconfirm=dismiss_subconfirm
                                    />
                                </div>
                            }.into_any(),
                        }}
                    </div>
                </div>
            </div>

            <Show when=move || edit_chan_slug.get().is_some()>
                <div
                    class="mh-backdrop mh-backdrop--nested"
                    on:pointerdown=move |ev| {
                        let on_bg = ev
                            .target()
                            .zip(ev.current_target())
                            .is_some_and(|(a, b)| a == b);
                        edit_backdrop_pressed.set_value(on_bg);
                    }
                    on:click=move |ev| {
                        let on_bg = ev
                            .target()
                            .zip(ev.current_target())
                            .is_some_and(|(a, b)| a == b);
                        let pressed = edit_backdrop_pressed.get_value();
                        edit_backdrop_pressed.set_value(false);
                        if on_bg && pressed {
                            edit_chan_slug.set(None);
                        }
                    }
                >
                    <div
                        id=EDIT_CHAN_DIALOG_ID
                        class="mh-modal mh-admin-chan-modal"
                        role="dialog"
                        aria-modal="true"
                        aria-labelledby="admin-chan-edit-title"
                        tabindex="-1"
                    >
                        <div class="mh-dialog-head">
                            <div class="mh-dialog-head-copy">
                                <h3 id="admin-chan-edit-title" class="mh-dialog-title">
                                    "Edit channel"
                                </h3>
                                <p class="mh-dialog-sub">
                                    {move || {
                                        let slug = edit_chan_slug.get().unwrap_or_default();
                                        format!("Slug #{slug} stays fixed so existing links, drafts, and messages keep working.")
                                    }}
                                </p>
                            </div>
                            <button
                                type="button"
                                class="af-v2-icon-btn af-v2-icon-btn--sm"
                                data-variant="ghost"
                                aria-label="Close edit channel dialog"
                                on:click=move |_| edit_chan_slug.set(None)
                            >
                                <Icon name=IconName::X class="af-icon--sm" />
                            </button>
                        </div>

                        <form on:submit=save_channel_edit>
                            <div class="mh-dialog-body mh-ops-form">
                                {move || edit_chan_error.get().map(|err| view! {
                                    <Callout tone="bad" title="Could not save channel" body=err />
                                })}

                                <div class="af-v2-field">
                                    <label class="af-v2-label" for=EDIT_CHAN_NAME_ID>"Name"</label>
                                    <input
                                        id=EDIT_CHAN_NAME_ID
                                        type="text"
                                        class="af-v2-input"
                                        maxlength=MAX_CHANNEL_NAME_CHARS as i64
                                        prop:value=move || edit_chan_name.get()
                                        on:input=move |ev| edit_chan_name.set(event_target_value(&ev))
                                    />
                                </div>

                                <div class="af-v2-field">
                                    <label class="af-v2-label" for="admin-chan-edit-desc">"Description"</label>
                                    <input
                                        id="admin-chan-edit-desc"
                                        type="text"
                                        class="af-v2-input"
                                        maxlength=MAX_CHANNEL_DESC_CHARS as i64
                                        prop:value=move || edit_chan_desc.get()
                                        on:input=move |ev| edit_chan_desc.set(event_target_value(&ev))
                                    />
                                </div>

                                <div class="af-v2-field">
                                    <span class="af-v2-label">"Icon"</span>
                                    <div class="mh-icon-picker" role="group" aria-label="Channel icon">
                                        {CHANNEL_ICON_CHOICES.into_iter().map(|(key, label)| {
                                            let icon_name = IconName::from_channel_icon_key(key);
                                            view! {
                                                <button
                                                    type="button"
                                                    class=move || {
                                                        if edit_chan_icon.get() == key {
                                                            "mh-icon-picker-btn mh-icon-picker-btn--active"
                                                        } else {
                                                            "mh-icon-picker-btn"
                                                        }
                                                    }
                                                    aria-label=label
                                                    title=label
                                                    aria-pressed=move || (edit_chan_icon.get() == key).to_string()
                                                    on:click=move |_| edit_chan_icon.set(key.to_string())
                                                >
                                                    <Icon name=icon_name class="af-icon--sm" />
                                                </button>
                                            }
                                        }).collect_view()}
                                    </div>
                                </div>
                            </div>

                            <div class="mh-dialog-foot">
                                <button
                                    type="button"
                                    class="af-v2-btn af-v2-btn--sm"
                                    data-variant="ghost"
                                    disabled=move || edit_chan_saving.get()
                                    on:click=move |_| edit_chan_slug.set(None)
                                >
                                    "Cancel"
                                </button>
                                <button
                                    type="submit"
                                    class="af-v2-btn-primary af-v2-btn-primary--sm"
                                    disabled=move || {
                                        edit_chan_saving.get()
                                            || edit_chan_name.with(|n| n.trim().is_empty())
                                    }
                                >
                                    <span>{move || if edit_chan_saving.get() { "Saving..." } else { "Save changes" }}</span>
                                </button>
                            </div>
                        </form>
                    </div>
                </div>
            </Show>
        </Show>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moderation_lists_that_failed_to_load_are_not_called_empty() {
        let failed = [
            (ModerationList::Reports, "Server error.".to_string()),
            (ModerationList::Audit, "Server error.".to_string()),
        ];
        assert_eq!(
            moderation_load_error(&failed).as_deref(),
            Some("Couldn't load reported messages, audit trail. Server error.")
        );
        assert_eq!(moderation_load_error(&[]), None);

        let failed = failed.map(|(list, _)| list);
        let empty = "No open message reports right now.";
        assert_eq!(
            moderation_empty_hint(&failed, ModerationList::Reports, empty),
            MODERATION_NOT_LOADED_HINT
        );
        assert_eq!(
            moderation_empty_hint(&failed, ModerationList::Timeouts, empty),
            empty
        );
    }

    #[test]
    fn audit_action_label_names_updater_and_s3_slugs() {
        for (slug, label) in [
            ("update_auto_apply_queued", "Queued automatic update"),
            ("update_auto_apply_skipped", "Skipped automatic update"),
            (
                "update_container_hook_requested",
                "Requested container update",
            ),
            ("backup_s3_pruned", "Old S3 backups pruned"),
            ("backup_s3_tested", "S3 connection tested"),
            ("backup_s3_downloaded", "S3 backup downloaded"),
            ("tube_account_signed_in", "YouTube account signed in"),
            ("tube_account_removed", "YouTube account removed"),
        ] {
            assert_eq!(audit_action_label(slug), label);
        }
        assert_eq!(audit_action_label("some_new_action"), "Some new action");
    }

    #[test]
    fn audit_action_label_formats_s3_backup_and_player_stop_events() {
        assert_eq!(
            audit_action_label("backup_s3_uploaded"),
            "S3 backup uploaded"
        );
        assert_eq!(audit_action_label("backup_s3_failed"), "S3 backup failed");
        assert_eq!(
            audit_action_label("player_handle_stopped"),
            "Native stream stopped"
        );
        assert_eq!(audit_action_label("backup_created"), "Backup created");
        assert_eq!(audit_action_label("custom_new_event"), "Custom new event");
    }

    #[test]
    fn s3_backup_display_helpers_cover_disabled_configured_uploaded_and_failed() {
        let disabled = S3BackupStatus::default();
        assert_eq!(s3_status_chip(&disabled), ("neutral", "Not configured"));
        assert_eq!(s3_prefix_display(None), "Bucket root");
        assert_eq!(s3_prefix_display(Some("  ")), "Bucket root");
        assert_eq!(s3_prefix_display(Some("mchub-backups/")), "mchub-backups/");
        assert_eq!(s3_last_outcome_label(&disabled), "No upload recorded yet");

        let configured = S3BackupStatus {
            enabled: true,
            bucket: Some("homelab-backups".to_string()),
            prefix: Some("mchub/".to_string()),
            last_outcome: None,
            last_upload_at: None,
            last_filename: None,
            last_error: None,
        };
        assert_eq!(s3_status_chip(&configured), ("accent", "Configured"));

        let uploaded = S3BackupStatus {
            last_outcome: Some(S3BackupUploadOutcome::Uploaded),
            ..configured.clone()
        };
        assert_eq!(s3_status_chip(&uploaded), ("ok", "Uploaded"));
        assert_eq!(s3_last_outcome_label(&uploaded), "Uploaded");

        let failed = S3BackupStatus {
            last_outcome: Some(S3BackupUploadOutcome::Failed),
            last_error: Some("S3 backup upload returned HTTP 503".to_string()),
            ..configured
        };
        assert_eq!(s3_status_chip(&failed), ("bad", "Last upload failed"));
        assert_eq!(s3_last_outcome_label(&failed), "Failed");
    }

    #[test]
    fn native_player_pulse_helpers_format_duration_breakdown_and_stop_url() {
        assert_eq!(format_compact_duration(0), "0s");
        assert_eq!(format_compact_duration(45), "45s");
        assert_eq!(format_compact_duration(60), "1m");
        assert_eq!(format_compact_duration(3725), "1h 2m");

        let empty = NativePlayerPulseSummary::default();
        assert_eq!(native_player_breakdown_text(&empty), None);

        let populated = NativePlayerPulseSummary {
            active_handles: 3,
            direct_play_count: 1,
            direct_stream_count: 1,
            transcode_count: 1,
            live_count: 1,
            paused_count: 1,
            handles: Vec::new(),
        };
        assert_eq!(
            native_player_breakdown_text(&populated).as_deref(),
            Some("1 direct play · 1 direct stream · 1 transcode · 1 live · 1 paused")
        );

        assert_eq!(
            stop_native_handle_url("550e8400-e29b-41d4-a716-446655440000"),
            "/api/hub/admin/pulse/handles/550e8400-e29b-41d4-a716-446655440000/stop"
        );
    }

    #[test]
    fn stop_confirm_guards_stale_handles_and_in_flight_escape() {
        let active = vec!["h-1".to_string(), "h-2".to_string()];

        // Active confirm bar while idle -> Escape dismisses, not stale.
        assert!(!should_clear_stale_stop_confirm(
            Some("h-1"),
            &active,
            false
        ));
        assert_eq!(
            decide_stop_confirm_escape(Some("h-1"), &active, false),
            StopConfirmEscapeAction::Dismiss
        );

        // Active confirm bar while stop request is in flight -> Escape waits, bar stays mounted.
        assert!(!should_clear_stale_stop_confirm(Some("h-1"), &active, true));
        assert_eq!(
            decide_stop_confirm_escape(Some("h-1"), &active, true),
            StopConfirmEscapeAction::WaitInFlight
        );

        // Handle ended naturally during refresh -> stale confirm clears and never swallows Escape.
        assert!(should_clear_stale_stop_confirm(
            Some("h-gone"),
            &active,
            false
        ));
        assert_eq!(
            decide_stop_confirm_escape(Some("h-gone"), &active, false),
            StopConfirmEscapeAction::FallThrough
        );
        assert_eq!(
            decide_stop_confirm_escape(None, &active, false),
            StopConfirmEscapeAction::FallThrough
        );
    }

    fn tube_health(enabled: bool, demo_mode: bool) -> TubeAdminHealthResponse {
        TubeAdminHealthResponse {
            enabled,
            demo_mode,
            jsc_mode: "worker".to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn last_alert_error_says_when_it_happened() {
        assert_eq!(alert_last_error_text(None, None), "None");
        assert_eq!(
            alert_last_error_text(Some("HTTP 500"), Some("3d ago".to_string())),
            "HTTP 500 (3d ago)"
        );
        // Still being retried: there is no final failure to date yet.
        assert_eq!(alert_last_error_text(Some("HTTP 500"), None), "HTTP 500");
    }

    #[test]
    fn tube_engine_chips_cover_enabled_demo_disabled_pot_rss_and_canary() {
        assert_eq!(
            tube_engine_status(&tube_health(true, false)),
            ("Enabled", "ok")
        );
        assert_eq!(
            tube_engine_status(&tube_health(true, true)),
            ("Demo", "accent")
        );
        assert_eq!(
            tube_engine_status(&tube_health(false, true)),
            ("Disabled", "neutral")
        );

        let mut h = tube_health(true, false);
        assert_eq!(tube_pot_status(&h), ("Not configured", "neutral"));
        h.pot_configured = true;
        assert_eq!(tube_pot_status(&h), ("Configured", "accent"));
        h.pot_healthy = Some(true);
        assert_eq!(tube_pot_status(&h), ("Healthy", "ok"));
        h.pot_healthy = Some(false);
        assert_eq!(tube_pot_status(&h), ("Failing", "bad"));

        assert_eq!(tube_rss_status(&h), ("Healthy", "ok"));
        h.rss_breaker_open = true;
        assert_eq!(tube_rss_status(&h).1, "warn");

        assert_eq!(tube_canary_status(None), ("Never run", "neutral"));
        assert_eq!(tube_canary_status(Some(true)), ("Passed", "ok"));
        assert_eq!(tube_canary_status(Some(false)), ("Failed", "bad"));
    }

    #[test]
    fn tube_client_chips_describe_health_backoff_and_errors() {
        let healthy = TubeClientHealthEntry {
            client: "web".to_string(),
            healthy: true,
            ..Default::default()
        };
        assert_eq!(tube_client_tone(&healthy), "ok");
        assert_eq!(tube_client_detail(&healthy), "web: healthy");

        let backing_off = TubeClientHealthEntry {
            client: "ios".to_string(),
            healthy: false,
            backoff_until: Some("2026-12-15T10:00:00Z".to_string()),
            consecutive_failures: 3,
            last_error: Some("  LOGIN_REQUIRED ".to_string()),
            ..Default::default()
        };
        assert_eq!(tube_client_tone(&backing_off), "warn");
        assert_eq!(
            tube_client_detail(&backing_off),
            "ios: unhealthy · 3 failures in a row · backing off until 2026-12-15T10:00:00Z · last error: LOGIN_REQUIRED"
        );

        let failing = TubeClientHealthEntry {
            client: "tv".to_string(),
            healthy: false,
            consecutive_failures: 1,
            ..Default::default()
        };
        assert_eq!(tube_client_tone(&failing), "bad");
        assert_eq!(
            tube_client_detail(&failing),
            "tv: unhealthy · 1 failure in a row"
        );
    }

    #[test]
    fn tube_canary_and_users_payloads_tolerate_response_shapes() {
        assert_eq!(
            tube_canary_outcome(&serde_json::json!({ "ok": true })),
            Some(true)
        );
        assert_eq!(
            tube_canary_outcome(&serde_json::json!({ "passed": false })),
            Some(false)
        );
        assert_eq!(
            tube_canary_outcome(&serde_json::json!({ "last_canary_ok": true })),
            Some(true)
        );
        assert_eq!(
            tube_canary_outcome(&serde_json::json!({ "status": "done" })),
            None
        );
        assert_eq!(tube_canary_outcome(&serde_json::Value::Null), None);

        let row = serde_json::json!({
            "user_id": "u1",
            "username": "ana",
            "display_name": "Ana",
            "is_admin": false,
            "tube_enabled": true
        });
        let bare: TubeUsersPayload =
            serde_json::from_value(serde_json::json!([row.clone()])).expect("bare list");
        assert_eq!(bare.into_rows().len(), 1);
        let wrapped: TubeUsersPayload =
            serde_json::from_value(serde_json::json!({ "users": [row] })).expect("wrapped list");
        let rows = wrapped.into_rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].tube_enabled);

        assert_eq!(
            tube_canary_error(&serde_json::json!({ "ok": false, "error": "bot check" })).as_deref(),
            Some("bot check")
        );
        assert_eq!(
            tube_canary_error(&serde_json::json!({ "ok": true, "error": "   " })),
            None
        );

        let mut h = tube_health(true, false);
        assert!(!tube_has_open_breakers(&h));
        h.rss_breaker_open = true;
        assert!(tube_has_open_breakers(&h));
        h.feed_poll_paused_reason = Some("Paused while player clients recover".to_string());
        assert_eq!(tube_rss_status(&h), ("Paused (player cooldown)", "warn"));
        h.last_canary_ok = Some(false);
        h.last_canary_error = Some("bot check: confirm".to_string());
        h.pot_configured = true;
        h.pot_healthy = Some(false);
        h.pot_last_error = Some("connection refused".to_string());
        h.clients.push(TubeClientHealthEntry {
            client: "visionos".to_string(),
            healthy: false,
            backoff_until: Some("2026-12-16T08:00:00Z".to_string()),
            consecutive_failures: 1,
            trips: 2,
            role: Some("player".to_string()),
            last_error: Some("bot check".to_string()),
        });
        let rows = tube_engine_diag_rows(&h);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[0].1, "canary");
        assert_eq!(rows[1].1, "pot");
        assert_eq!(rows[2].1, "feed");
        assert_eq!(rows[3].1, "visionos");
        assert!(rows[3].2.contains("trip #2"));

        assert_eq!(tube_access_toast("Ana", true), "YouTube turned on for Ana.");
        assert_eq!(
            tube_access_toast("Ana", false),
            "YouTube turned off for Ana."
        );
    }

    #[test]
    fn music_engine_card_helpers_handle_status_caches_clients_and_diagnostics() {
        assert_eq!(audit_action_label("music_canary_run"), "Music canary run");
        assert_eq!(
            audit_action_label("music_cache_purged"),
            "Music cache purged"
        );

        assert_eq!(format_cache_bytes(0), "0 B");
        assert_eq!(format_cache_bytes(512), "512 B");
        assert_eq!(format_cache_bytes(2048), "2.0 KB");
        assert_eq!(format_cache_bytes(5 * 1024 * 1024), "5.0 MB");
        assert_eq!(format_cache_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");

        // Tolerates minimal base MusicAdminHealthResponse payload.
        let base_json = serde_json::json!({
            "enabled": true,
            "demo_mode": false,
            "song_cache_enabled": true,
            "song_cache_max_mb": 512,
            "song_cache_used_bytes": 1048576,
            "song_cache_entries": 4,
            "last_canary_at": "2026-12-22T18:00:00Z",
            "last_canary_ok": true,
            "last_canary_error": null
        });
        let base_only: MusicAdminHealthPayload =
            serde_json::from_value(base_json).expect("decode base health");
        assert_eq!(music_engine_status(&base_only), ("Enabled", "ok"));
        assert_eq!(music_song_cache_status(&base_only), ("On", "ok"));
        assert!(base_only.clients.is_empty());

        // Falls back to YouTube health snapshot for web_remix and android_music.
        let mut tube = tube_health(true, false);
        tube.clients = vec![
            TubeClientHealthEntry {
                client: "visionos".to_string(),
                healthy: true,
                ..Default::default()
            },
            TubeClientHealthEntry {
                client: "android_music".to_string(),
                healthy: true,
                ..Default::default()
            },
            TubeClientHealthEntry {
                client: "web_remix".to_string(),
                healthy: false,
                backoff_until: Some("2026-12-22T18:10:00Z".to_string()),
                consecutive_failures: 2,
                trips: 1,
                last_error: Some("429 rate limited".to_string()),
                ..Default::default()
            },
        ];
        let clients = music_engine_clients(&base_only, Some(&tube));
        let names: Vec<&str> = clients.iter().map(|c| c.client.as_str()).collect();
        assert_eq!(names, vec!["web_remix", "android_music"]);

        // Extended payload with canary failure + player pressure produces clear diagnostic rows.
        let mut failing = base_only;
        failing.base.last_canary_ok = Some(false);
        failing.base.last_canary_error = Some("search timed out".to_string());
        failing.player_under_pressure = true;
        let rows = music_engine_diag_rows(&failing, &clients);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].1, "canary");
        assert_eq!(rows[1].1, "player");
        assert_eq!(rows[2].1, "web_remix");
        assert!(rows[2].2.contains("trip #1"));

        // Disabled and demo status labels.
        let mut demo = MusicAdminHealthPayload::default();
        demo.base.enabled = true;
        demo.base.demo_mode = true;
        assert_eq!(music_engine_status(&demo), ("Demo", "accent"));
        assert_eq!(music_song_cache_status(&demo), ("Off", "neutral"));
        demo.base.enabled = false;
        assert_eq!(music_engine_status(&demo), ("Disabled", "neutral"));
    }
}
