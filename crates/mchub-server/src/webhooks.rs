use std::sync::Arc;
use std::time::Duration;

use chrono::Utc;
use futures::stream::{self, StreamExt};
use mchub_models::{AlertTestResponse, IssueSeverity, IssueSummary};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::{info, warn};

use crate::config::Config;
use crate::db::AlertOutboxRow;
use crate::error::ApiResult;
use crate::state::AppState;

/// Maximum delivery attempts per outbox row before transitioning to terminal `failed`.
pub const MAX_OUTBOX_ATTEMPTS: i64 = 6;

/// Deterministic exponential retry backoff delays (seconds) between attempts 1..6:
/// 30s, 2m, 8m, 30m, 2h.
pub const OUTBOX_BACKOFF_SECS: [i64; 5] = [30, 120, 480, 1_800, 7_200];

/// Maximum due outbox rows fetched per worker tick.
pub const OUTBOX_BATCH_LIMIT: i64 = 32;

/// Maximum concurrent outbound webhook HTTP deliveries per tick.
pub const OUTBOX_MAX_CONCURRENCY: usize = 4;

/// Per-request outbound delivery timeout.
pub const OUTBOX_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Delivered outbox rows older than this many days are pruned automatically.
pub const OUTBOX_DELIVERED_RETENTION_DAYS: i64 = 30;

/// Rows that ran out of attempts are kept longer than delivered ones so they can be looked into.
pub const OUTBOX_FAILED_RETENTION_DAYS: i64 = 90;

/// Legacy constant kept for compatibility with callers referencing vote alert attempt caps.
pub const MAX_VOTE_ALERT_ATTEMPTS: i64 = MAX_OUTBOX_ATTEMPTS;

pub fn backoff_delay_secs(completed_attempts: i64) -> i64 {
    let idx = completed_attempts.saturating_sub(1).clamp(0, 4) as usize;
    OUTBOX_BACKOFF_SECS[idx]
}

#[derive(Clone, Debug)]
pub enum AlertEvent {
    NewIssue(IssueSummary),
    OutageIssue(IssueSummary),
    VoteThreshold {
        issue: IssueSummary,
        threshold: i64,
    },
    TestAlert {
        actor_name: String,
    },
    SystemUpdate {
        operation_id: String,
        state_label: String,
        summary: String,
    },
    YouTubeAccountSignedOut {
        /// Opaque hash of the dead sign-in cookies, deduplicating alerts per outage.
        fingerprint: String,
        detail: Option<String>,
    },
}

impl AlertEvent {
    pub fn kind_str(&self) -> &'static str {
        match self {
            AlertEvent::NewIssue(_) => "new_issue",
            AlertEvent::OutageIssue(_) => "outage_issue",
            AlertEvent::VoteThreshold { .. } => "vote_threshold",
            AlertEvent::TestAlert { .. } => "test_alert",
            AlertEvent::SystemUpdate { .. } => "system_update",
            AlertEvent::YouTubeAccountSignedOut { .. } => "youtube_account_signed_out",
        }
    }

    pub fn dedupe_base(&self) -> String {
        match self {
            AlertEvent::NewIssue(issue) => format!("new_issue:{}", issue.id),
            AlertEvent::OutageIssue(issue) => format!("outage_issue:{}", issue.id),
            AlertEvent::VoteThreshold { issue, .. } => format!("vote_threshold:{}", issue.id),
            AlertEvent::TestAlert { .. } => format!("test_alert:{}", uuid::Uuid::new_v4()),
            AlertEvent::SystemUpdate { operation_id, .. } => {
                format!("system_update:{operation_id}")
            }
            AlertEvent::YouTubeAccountSignedOut { fingerprint, .. } => {
                format!("youtube_account_signed_out:{fingerprint}")
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FormattedAlert {
    pub title: String,
    pub body: String,
    pub link_url: Option<String>,
    pub ntfy_priority: &'static str,
    pub ntfy_tags: &'static str,
    pub gotify_priority: i64,
    pub pushover_priority: i64,
    pub discord_color: u32,
    pub fields: Vec<(String, String, bool)>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredAlert {
    pub title: String,
    pub body: String,
    pub link_url: Option<String>,
    pub ntfy_priority: String,
    pub ntfy_tags: String,
    pub gotify_priority: i64,
    pub pushover_priority: i64,
    pub discord_color: u32,
    pub fields: Vec<(String, String, bool)>,
}

impl From<&FormattedAlert> for StoredAlert {
    fn from(fmt: &FormattedAlert) -> Self {
        Self {
            title: fmt.title.clone(),
            body: fmt.body.clone(),
            link_url: fmt.link_url.clone(),
            ntfy_priority: fmt.ntfy_priority.to_string(),
            ntfy_tags: fmt.ntfy_tags.to_string(),
            gotify_priority: fmt.gotify_priority,
            pushover_priority: fmt.pushover_priority,
            discord_color: fmt.discord_color,
            fields: fmt.fields.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutboxPayload {
    Formatted { alert: StoredAlert },
    MigratedVoteThreshold { issue_id: String },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutboxTickReport {
    pub attempted: usize,
    pub delivered: usize,
    pub retried: usize,
    pub failed: usize,
}

#[derive(Debug)]
struct DeliveryError {
    message: String,
    retry_after_secs: Option<i64>,
}

enum RowDeliveryOutcome {
    Delivered,
    Retried,
    Failed,
    Skipped,
}

pub fn format_alert(event: &AlertEvent, public_url: &str) -> FormattedAlert {
    let base = public_url.trim_end_matches('/');
    match event {
        AlertEvent::NewIssue(issue) => {
            let link = format!("{base}/issues?id={}", issue.id);
            let mut body = format!(
                "{} reported {} ({}) on {}.",
                issue.reporter.display_name,
                issue.media_title,
                issue.media_kind.label(),
                issue.platform.label()
            );
            if let Some(ref sym) = issue.symptom {
                body.push_str(&format!("\nSymptom: {sym}"));
            }
            if !issue.description.trim().is_empty() {
                body.push_str(&format!("\n\n{}", truncate(&issue.description, 320)));
            }
            let priority = match issue.severity {
                IssueSeverity::Outage => ("5", 9, 1, 0xE5484D),
                IssueSeverity::High => ("4", 7, 1, 0xF5A623),
                _ => ("3", 5, 0, 0x3B82F6),
            };
            FormattedAlert {
                title: format!("New issue: {}", issue.summary),
                body,
                link_url: Some(link),
                ntfy_priority: priority.0,
                ntfy_tags: "ticket",
                gotify_priority: priority.1,
                pushover_priority: priority.2,
                discord_color: priority.3,
                fields: vec![
                    (
                        "Platform".to_string(),
                        issue.platform.label().to_string(),
                        true,
                    ),
                    (
                        "Severity".to_string(),
                        issue.severity.label().to_string(),
                        true,
                    ),
                    (
                        "Reporter".to_string(),
                        issue.reporter.display_name.clone(),
                        true,
                    ),
                ],
            }
        }
        AlertEvent::OutageIssue(issue) => {
            let link = format!("{base}/issues?id={}", issue.id);
            let mut body = format!(
                "OUTAGE flagged by {} on {} for {}.",
                issue.reporter.display_name,
                issue.platform.label(),
                issue.media_title
            );
            if !issue.description.trim().is_empty() {
                body.push_str(&format!("\n\n{}", truncate(&issue.description, 320)));
            }
            FormattedAlert {
                title: format!("OUTAGE: {}", issue.summary),
                body,
                link_url: Some(link),
                ntfy_priority: "5",
                ntfy_tags: "rotating_light",
                gotify_priority: 10,
                pushover_priority: 1,
                discord_color: 0xE5484D,
                fields: vec![
                    (
                        "Platform".to_string(),
                        issue.platform.label().to_string(),
                        true,
                    ),
                    ("Severity".to_string(), "Down for all".to_string(), true),
                    (
                        "Votes".to_string(),
                        (issue.vote_count + 1).to_string(),
                        true,
                    ),
                ],
            }
        }
        AlertEvent::VoteThreshold { issue, threshold } => {
            let link = format!("{base}/issues?id={}", issue.id);
            let body = format!(
                "{} now has {} \"Me too\" votes (threshold {threshold}) on {}.",
                issue.summary,
                issue.vote_count,
                issue.platform.label()
            );
            FormattedAlert {
                title: format!(
                    "Trending issue ({}+ votes): {}",
                    issue.vote_count, issue.media_title
                ),
                body,
                link_url: Some(link),
                ntfy_priority: "4",
                ntfy_tags: "warning",
                gotify_priority: 8,
                pushover_priority: 1,
                discord_color: 0xF5A623,
                fields: vec![
                    ("Votes".to_string(), issue.vote_count.to_string(), true),
                    (
                        "Platform".to_string(),
                        issue.platform.label().to_string(),
                        true,
                    ),
                    ("Status".to_string(), issue.status.label().to_string(), true),
                ],
            }
        }
        AlertEvent::TestAlert { actor_name } => {
            let link = format!("{base}/issues");
            FormattedAlert {
                title: "McHub test alert".to_string(),
                body: format!("Test admin notification triggered by {actor_name} from McHub Ops."),
                link_url: Some(link),
                ntfy_priority: "3",
                ntfy_tags: "white_check_mark",
                gotify_priority: 4,
                pushover_priority: 0,
                discord_color: 0x2EA043,
                fields: vec![("Triggered by".to_string(), actor_name.clone(), true)],
            }
        }
        AlertEvent::SystemUpdate {
            operation_id,
            state_label,
            summary,
        } => FormattedAlert {
            title: format!("McHub update: {state_label}"),
            body: summary.clone(),
            link_url: Some(base.to_string()),
            ntfy_priority: "4",
            ntfy_tags: "warning",
            gotify_priority: 7,
            pushover_priority: 1,
            discord_color: 0xD29922,
            fields: vec![
                ("State".to_string(), state_label.clone(), true),
                ("Operation".to_string(), operation_id.clone(), true),
            ],
        },
        AlertEvent::YouTubeAccountSignedOut { detail, .. } => {
            let mut body = String::from(
                "YouTube signed out McHub's shared account. New YouTube videos and music will not play until an admin signs in again under Admin Operations -> Pulse -> YouTube Engine.",
            );
            if let Some(reason) = detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                body.push_str(&format!("\n\nDetails: {}", truncate(reason, 240)));
            }
            FormattedAlert {
                title: "YouTube account signed out".to_string(),
                body,
                link_url: Some(base.to_string()),
                ntfy_priority: "4",
                ntfy_tags: "warning",
                gotify_priority: 8,
                pushover_priority: 1,
                discord_color: 0xE5484D,
                fields: vec![
                    ("Subsystem".to_string(), "YouTube Engine".to_string(), true),
                    (
                        "Impact".to_string(),
                        "New videos and music paused".to_string(),
                        true,
                    ),
                ],
            }
        }
    }
}

/// Synchronously formats and enqueues an `AlertEvent` into `alert_outbox`, creating one
/// independent row per configured channel (deduplicated by `dedupe_key`). Call inside an
/// existing `spawn_blocking` closure right after claiming a one-shot alert so client request
/// cancellation between `.await` points cannot consume the claim without queueing the row.
pub fn enqueue_event_sync(
    state: &AppState,
    event: &AlertEvent,
) -> ApiResult<Vec<(String, String)>> {
    let channels = state.config.configured_alert_channels();
    if channels.is_empty() {
        return Ok(Vec::new());
    }
    let formatted = format_alert(event, &state.config.public_url);
    let payload = OutboxPayload::Formatted {
        alert: StoredAlert::from(&formatted),
    };
    let payload_json = serde_json::to_string(&payload)?;
    let event_kind = event.kind_str();
    let dedupe_base = event.dedupe_base();

    let mut created = Vec::with_capacity(channels.len());
    for ch in channels {
        let dedupe_key = format!("{dedupe_base}:{ch}");
        if let Some(id) =
            state
                .db
                .enqueue_alert_outbox(event_kind, &ch, &payload_json, &dedupe_key)?
        {
            created.push((id, ch));
        }
    }
    Ok(created)
}

/// Durably enqueues an `AlertEvent` into `alert_outbox`, creating one independent row per
/// configured channel and deduplicating identical pending events by `dedupe_key`.
/// Returns the created `(outbox_id, channel)` pairs.
pub async fn enqueue_event(
    state: &Arc<AppState>,
    event: &AlertEvent,
) -> ApiResult<Vec<(String, String)>> {
    if state.config.configured_alert_channels().is_empty() {
        return Ok(Vec::new());
    }
    let state = Arc::clone(state);
    let event = event.clone();
    tokio::task::spawn_blocking(move || enqueue_event_sync(&state, &event))
        .await
        .map_err(|e| crate::error::ApiError::Internal(format!("Outbox enqueue task failed: {e}")))?
}

/// Durably enqueues an alert into `alert_outbox` and kicks the background delivery worker
/// so healthy channels deliver immediately while failures retry on the outbox schedule.
pub async fn enqueue_and_dispatch(state: Arc<AppState>, event: AlertEvent) {
    match enqueue_event(&state, &event).await {
        Ok(rows) if !rows.is_empty() => {
            kick_outbox_worker(state);
        }
        Ok(_) => {}
        Err(err) => {
            warn!(error = %err, kind = event.kind_str(), "Failed to enqueue alert into outbox");
        }
    }
}

/// Signals the outbox worker of newly queued alerts and spawns a drain task only when no
/// worker currently holds `outbox_worker_lock`, avoiding stacked waiter tasks under bursts.
pub fn kick_outbox_worker(state: Arc<AppState>) {
    if state.config.configured_alert_channels().is_empty() {
        return;
    }
    state.outbox_notify.notify_one();
    let Ok(guard) = state.outbox_worker_lock.clone().try_lock_owned() else {
        return;
    };
    tokio::spawn(async move {
        let report = drain_alert_outbox_with_guard(&state, guard).await;
        if report.failed > 0 || report.retried > 0 {
            warn!(
                attempted = report.attempted,
                delivered = report.delivered,
                retried = report.retried,
                failed = report.failed,
                "Outbound alert outbox pass finished with failures"
            );
        } else if report.delivered > 0 {
            info!(
                delivered = report.delivered,
                "Delivered outbound alerts from outbox"
            );
        }
    });
}

/// Directly delivers a test alert to every configured channel without waiting behind
/// `outbox_worker_lock` or draining unrelated pending outbox rows, persists each test row's
/// status in `alert_outbox` for history, and returns the resulting per-channel summary.
pub async fn enqueue_and_deliver_test(
    state: &Arc<AppState>,
    actor_name: String,
) -> ApiResult<AlertTestResponse> {
    let channels = state.config.configured_alert_channels();
    if channels.is_empty() {
        return Ok(AlertTestResponse {
            attempted: 0,
            succeeded: 0,
            channels: Vec::new(),
            errors: Vec::new(),
            queued: 0,
            pending: 0,
            outbox_ids: Vec::new(),
        });
    }

    let event = AlertEvent::TestAlert { actor_name };
    let formatted = format_alert(&event, &state.config.public_url);
    let stored_alert = StoredAlert::from(&formatted);
    let payload = OutboxPayload::Formatted {
        alert: stored_alert.clone(),
    };
    let payload_json = serde_json::to_string(&payload)?;
    let event_kind = event.kind_str().to_string();
    let dedupe_base = event.dedupe_base();

    type TestDeliveryOutcome = (String, Result<(), (String, Option<i64>)>);
    let outcomes: Vec<TestDeliveryOutcome> = stream::iter(channels)
        .map(|channel| {
            let state = Arc::clone(state);
            let alert = stored_alert.clone();
            async move {
                let result = send_to_channel(&state, &channel, &alert)
                    .await
                    .map_err(|err| {
                        (
                            sanitize_error(&state.config, &err.message),
                            err.retry_after_secs,
                        )
                    });
                (channel, result)
            }
        })
        .buffered(OUTBOX_MAX_CONCURRENCY)
        .collect()
        .await;

    let db = state.db.clone();
    tokio::task::spawn_blocking(move || -> ApiResult<AlertTestResponse> {
        let mut recorded_channels = Vec::with_capacity(outcomes.len());
        let mut outbox_ids = Vec::with_capacity(outcomes.len());
        let mut succeeded = 0usize;
        let mut pending = 0usize;
        let mut errors = Vec::new();

        for (channel, outcome) in outcomes {
            let dedupe_key = format!("{dedupe_base}:{channel}");
            let failure = outcome
                .as_ref()
                .err()
                .map(|(sanitized, retry_after)| (sanitized.as_str(), *retry_after));
            let Some((id, still_pending)) = db.insert_alert_outbox_with_outcome(
                &event_kind,
                &channel,
                &payload_json,
                &dedupe_key,
                failure,
                MAX_OUTBOX_ATTEMPTS,
                backoff_delay_secs,
            )?
            else {
                continue;
            };
            match outcome {
                Ok(()) => succeeded += 1,
                Err((sanitized, _)) => {
                    if still_pending {
                        pending += 1;
                    }
                    errors.push(format!("{channel}: {sanitized}"));
                }
            }
            recorded_channels.push(channel);
            outbox_ids.push(id);
        }

        let count = recorded_channels.len();
        Ok(AlertTestResponse {
            attempted: count,
            succeeded,
            channels: recorded_channels,
            errors,
            queued: count,
            pending,
            outbox_ids,
        })
    })
    .await
    .map_err(|e| crate::error::ApiError::Internal(format!("Outbox test record task failed: {e}")))?
}

/// Drains due `alert_outbox` rows (expanding any migrated legacy rows first), delivering
/// independent channels with bounded concurrency and per-request timeouts. Returns immediately
/// after signaling `outbox_notify` when another worker already holds `outbox_worker_lock`.
pub async fn process_alert_outbox(state: &Arc<AppState>) -> OutboxTickReport {
    if state.config.configured_alert_channels().is_empty() {
        return OutboxTickReport::default();
    }

    state.outbox_notify.notify_one();
    let Ok(guard) = state.outbox_worker_lock.clone().try_lock_owned() else {
        return OutboxTickReport::default();
    };

    drain_alert_outbox_with_guard(state, guard).await
}

async fn drain_alert_outbox_with_guard(
    state: &Arc<AppState>,
    mut guard: tokio::sync::OwnedMutexGuard<()>,
) -> OutboxTickReport {
    let mut total = OutboxTickReport::default();
    loop {
        let _ = futures::FutureExt::now_or_never(state.outbox_notify.notified());
        let pass = process_alert_outbox_once(state).await;
        total.attempted += pass.attempted;
        total.delivered += pass.delivered;
        total.retried += pass.retried;
        total.failed += pass.failed;

        drop(guard);

        let notified = futures::FutureExt::now_or_never(state.outbox_notify.notified()).is_some();
        if !notified {
            break;
        }
        match state.outbox_worker_lock.clone().try_lock_owned() {
            Ok(next_guard) => guard = next_guard,
            Err(_) => break,
        }
    }
    total
}

async fn process_alert_outbox_once(state: &Arc<AppState>) -> OutboxTickReport {
    let configured = state.config.configured_alert_channels();
    if configured.is_empty() {
        return OutboxTickReport::default();
    }

    let db = state.db.clone();
    if let Err(err) = tokio::task::spawn_blocking(move || {
        db.expand_migrated_outbox_rows(&configured, OUTBOX_BATCH_LIMIT)
    })
    .await
    .map_err(|e| format!("task join failed: {e}"))
    .and_then(|res| res.map_err(|e| format!("{e}")))
    {
        warn!(error = %err, "Failed expanding migrated alert_outbox rows");
    }

    let db = state.db.clone();
    let due_rows =
        match tokio::task::spawn_blocking(move || db.list_due_alert_outbox(OUTBOX_BATCH_LIMIT))
            .await
        {
            Ok(Ok(rows)) => rows,
            Ok(Err(err)) => {
                warn!(error = %err, "Failed querying due alert_outbox rows");
                return OutboxTickReport::default();
            }
            Err(err) => {
                warn!(error = %err, "Alert outbox query task failed");
                return OutboxTickReport::default();
            }
        };

    if due_rows.is_empty() {
        return OutboxTickReport::default();
    }

    deliver_rows_bounded(state, due_rows).await
}

/// Compatibility alias for the unified outbox worker tick.
pub async fn process_pending_vote_alerts(state: &Arc<AppState>) -> usize {
    process_alert_outbox(state).await.delivered
}

async fn deliver_rows_bounded(
    state: &Arc<AppState>,
    rows: Vec<AlertOutboxRow>,
) -> OutboxTickReport {
    let outcomes: Vec<RowDeliveryOutcome> = stream::iter(rows)
        .map(|row| deliver_one_row(Arc::clone(state), row))
        .buffer_unordered(OUTBOX_MAX_CONCURRENCY)
        .collect()
        .await;

    let mut report = OutboxTickReport::default();
    for outcome in outcomes {
        match outcome {
            RowDeliveryOutcome::Delivered => {
                report.attempted += 1;
                report.delivered += 1;
            }
            RowDeliveryOutcome::Retried => {
                report.attempted += 1;
                report.retried += 1;
            }
            RowDeliveryOutcome::Failed => {
                report.attempted += 1;
                report.failed += 1;
            }
            RowDeliveryOutcome::Skipped => {}
        }
    }
    report
}

async fn deliver_one_row(state: Arc<AppState>, row: AlertOutboxRow) -> RowDeliveryOutcome {
    if row.status != "pending" {
        return RowDeliveryOutcome::Skipped;
    }

    let stored_alert = match resolve_outbox_payload(&state, &row).await {
        Ok(Some(alert)) => alert,
        Ok(None) => {
            // Issue referenced by a migrated vote-threshold row no longer exists; retire row.
            let db = state.db.clone();
            let id = row.id.clone();
            let _ = tokio::task::spawn_blocking(move || db.mark_alert_outbox_delivered(&id)).await;
            return RowDeliveryOutcome::Skipped;
        }
        Err(err_msg) => {
            let sanitized = sanitize_error(&state.config, &err_msg);
            let db = state.db.clone();
            let id = row.id.clone();
            let err_c = sanitized.clone();
            let _ = tokio::task::spawn_blocking(move || {
                db.record_alert_outbox_failure(
                    &id,
                    &err_c,
                    None,
                    MAX_OUTBOX_ATTEMPTS,
                    backoff_delay_secs,
                )
            })
            .await;
            return RowDeliveryOutcome::Failed;
        }
    };

    match send_to_channel(&state, &row.channel, &stored_alert).await {
        Ok(()) => {
            let db = state.db.clone();
            let id = row.id.clone();
            let _ = tokio::task::spawn_blocking(move || db.mark_alert_outbox_delivered(&id)).await;
            RowDeliveryOutcome::Delivered
        }
        Err(err) => {
            let sanitized = sanitize_error(&state.config, &err.message);
            let db = state.db.clone();
            let id = row.id.clone();
            let err_c = sanitized.clone();
            let retry_after = err.retry_after_secs;
            let still_pending = tokio::task::spawn_blocking(move || {
                db.record_alert_outbox_failure(
                    &id,
                    &err_c,
                    retry_after,
                    MAX_OUTBOX_ATTEMPTS,
                    backoff_delay_secs,
                )
            })
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or(false);

            if still_pending {
                RowDeliveryOutcome::Retried
            } else {
                RowDeliveryOutcome::Failed
            }
        }
    }
}

async fn resolve_outbox_payload(
    state: &Arc<AppState>,
    row: &AlertOutboxRow,
) -> Result<Option<StoredAlert>, String> {
    let payload: OutboxPayload = serde_json::from_str(&row.payload_json)
        .map_err(|_| "invalid outbox payload".to_string())?;
    match payload {
        OutboxPayload::Formatted { alert } => Ok(Some(alert)),
        OutboxPayload::MigratedVoteThreshold { issue_id } => {
            let db = state.db.clone();
            let id_c = issue_id.clone();
            let issue = tokio::task::spawn_blocking(move || db.get_issue(&id_c, ""))
                .await
                .map_err(|_| "failed to load migrated issue".to_string())?
                .map_err(|_| "database error loading migrated issue".to_string())?;
            let Some(issue) = issue else {
                return Ok(None);
            };
            let fmt = format_alert(
                &AlertEvent::VoteThreshold {
                    issue,
                    threshold: state.config.alert_vote_threshold,
                },
                &state.config.public_url,
            );
            Ok(Some(StoredAlert::from(&fmt)))
        }
    }
}

async fn send_to_channel(
    state: &AppState,
    channel: &str,
    alert: &StoredAlert,
) -> Result<(), DeliveryError> {
    match channel {
        "discord" => {
            let Some(ref url) = state.config.alert_discord_webhook_url else {
                return Err(DeliveryError {
                    message: "discord channel is not configured".to_string(),
                    retry_after_secs: None,
                });
            };
            send_discord(&state.http, url, alert).await
        }
        "ntfy" => {
            let Some(ref url) = state.config.alert_ntfy_url else {
                return Err(DeliveryError {
                    message: "ntfy channel is not configured".to_string(),
                    retry_after_secs: None,
                });
            };
            send_ntfy(
                &state.http,
                url,
                state.config.alert_ntfy_token.as_deref(),
                alert,
            )
            .await
        }
        "pushover" => {
            let (Some(token), Some(user)) = (
                state.config.alert_pushover_token.as_deref(),
                state.config.alert_pushover_user.as_deref(),
            ) else {
                return Err(DeliveryError {
                    message: "pushover channel is not configured".to_string(),
                    retry_after_secs: None,
                });
            };
            let endpoint = state
                .config
                .alert_pushover_api_url
                .as_deref()
                .unwrap_or("https://api.pushover.net/1/messages.json");
            send_pushover(&state.http, endpoint, token, user, alert).await
        }
        "gotify" => {
            let (Some(base_url), Some(token)) = (
                state.config.alert_gotify_url.as_deref(),
                state.config.alert_gotify_token.as_deref(),
            ) else {
                return Err(DeliveryError {
                    message: "gotify channel is not configured".to_string(),
                    retry_after_secs: None,
                });
            };
            send_gotify(&state.http, base_url, token, alert).await
        }
        "telegram" => {
            let (Some(bot_token), Some(chat_id)) = (
                state.config.alert_telegram_bot_token.as_deref(),
                state.config.alert_telegram_chat_id.as_deref(),
            ) else {
                return Err(DeliveryError {
                    message: "telegram channel is not configured".to_string(),
                    retry_after_secs: None,
                });
            };
            let api_base = state
                .config
                .alert_telegram_api_base
                .as_deref()
                .unwrap_or("https://api.telegram.org");
            send_telegram(&state.http, api_base, bot_token, chat_id, alert).await
        }
        other => Err(DeliveryError {
            message: format!("unknown alert channel '{other}'"),
            retry_after_secs: None,
        }),
    }
}

async fn send_discord(
    http: &reqwest::Client,
    webhook_url: &str,
    alert: &StoredAlert,
) -> Result<(), DeliveryError> {
    let fields: Vec<serde_json::Value> = alert
        .fields
        .iter()
        .map(|(name, value, inline)| json!({ "name": name, "value": value, "inline": inline }))
        .collect();
    let mut embed = json!({
        "title": truncate(&alert.title, 240),
        "description": truncate(&alert.body, 1800),
        "color": alert.discord_color,
        "fields": fields,
    });
    if let Some(ref url) = alert.link_url {
        embed["url"] = json!(url);
    }
    let payload = json!({
        "username": "McHub Alerts",
        "embeds": [embed],
    });
    post_json_checked(http.post(webhook_url).json(&payload)).await
}

fn sanitize_ntfy_header(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if matches!(ch, '\r' | '\n' | '\t' | ' ') {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else if !ch.is_control() {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn validate_ntfy_header_token<'a>(raw: &'a str, field: &str) -> Result<&'a str, DeliveryError> {
    if raw.is_empty() || !raw.bytes().all(|b| (0x21..=0x7E).contains(&b)) {
        return Err(DeliveryError {
            message: format!("ntfy {field} contains invalid whitespace or control characters"),
            retry_after_secs: None,
        });
    }
    Ok(raw)
}

async fn send_ntfy(
    http: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    alert: &StoredAlert,
) -> Result<(), DeliveryError> {
    let clean_title = sanitize_ntfy_header(&alert.title);
    let clean_priority = sanitize_ntfy_header(&alert.ntfy_priority);
    let clean_tags = sanitize_ntfy_header(&alert.ntfy_tags);
    let mut req = http
        .post(url)
        .header("Title", truncate(&clean_title, 200))
        .header("Priority", clean_priority)
        .header("Tags", clean_tags)
        .body(alert.body.clone());
    if let Some(ref link) = alert.link_url {
        if !link.is_empty() {
            let valid_link = validate_ntfy_header_token(link, "Click URL")?;
            req = req.header("Click", valid_link);
        }
    }
    if let Some(tok) = token {
        let valid_tok = validate_ntfy_header_token(tok, "bearer token")?;
        req = req.bearer_auth(valid_tok);
    }
    post_json_checked(req).await
}

async fn send_pushover(
    http: &reqwest::Client,
    endpoint: &str,
    token: &str,
    user: &str,
    alert: &StoredAlert,
) -> Result<(), DeliveryError> {
    let mut payload = json!({
        "token": token,
        "user": user,
        "title": truncate(&alert.title, 240),
        "message": truncate(&alert.body, 1000),
        "priority": alert.pushover_priority,
    });
    if let Some(ref link) = alert.link_url {
        payload["url"] = json!(link);
        payload["url_title"] = json!("Open in McHub");
    }
    post_json_checked(http.post(endpoint).json(&payload)).await
}

async fn send_gotify(
    http: &reqwest::Client,
    base_url: &str,
    token: &str,
    alert: &StoredAlert,
) -> Result<(), DeliveryError> {
    let url = format!("{}/message", base_url.trim_end_matches('/'));
    let mut msg = alert.body.clone();
    if let Some(ref link) = alert.link_url {
        msg.push_str(&format!("\n\n{link}"));
    }
    let payload = json!({
        "title": alert.title,
        "message": msg,
        "priority": alert.gotify_priority,
    });
    post_json_checked(http.post(url).header("X-Gotify-Key", token).json(&payload)).await
}

async fn send_telegram(
    http: &reqwest::Client,
    api_base: &str,
    bot_token: &str,
    chat_id: &str,
    alert: &StoredAlert,
) -> Result<(), DeliveryError> {
    let url = format!(
        "{}/bot{}/sendMessage",
        api_base.trim_end_matches('/'),
        bot_token
    );
    let mut text = format!("{}\n\n{}", alert.title, alert.body);
    if let Some(ref link) = alert.link_url {
        text.push_str(&format!("\n\n{link}"));
    }
    let payload = json!({
        "chat_id": chat_id,
        "text": truncate(&text, 3900),
        "disable_web_page_preview": true,
    });
    post_json_checked(http.post(url).json(&payload)).await
}

async fn post_json_checked(req: reqwest::RequestBuilder) -> Result<(), DeliveryError> {
    let resp = req
        .timeout(OUTBOX_REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(|e| {
            let msg = if e.is_timeout() {
                "request timed out".to_string()
            } else {
                format!("request failed: {}", e.without_url())
            };
            DeliveryError {
                message: msg,
                retry_after_secs: None,
            }
        })?;
    let status = resp.status();
    if !status.is_success() {
        let retry_after_secs = if status == StatusCode::TOO_MANY_REQUESTS {
            parse_retry_after(resp.headers())
        } else {
            None
        };
        let message = match retry_after_secs {
            Some(secs) => format!("HTTP {} (Retry-After {secs}s)", status.as_u16()),
            None => format!("HTTP {}", status.as_u16()),
        };
        return Err(DeliveryError {
            message,
            retry_after_secs,
        });
    }
    Ok(())
}

pub fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<i64> {
    let raw = headers
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(secs) = raw.parse::<i64>() {
        return Some(secs.clamp(1, 86_400));
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(raw) {
        let delta = (dt.with_timezone(&Utc) - Utc::now()).num_seconds();
        return Some(delta.clamp(1, 86_400));
    }
    None
}

/// Sanitizes any outbound delivery error so full URLs, bearer tokens, webhook paths,
/// and configured secrets can never be persisted in `alert_outbox.last_error` or returned in APIs.
pub fn sanitize_error(config: &Config, raw: &str) -> String {
    let mut cleaned = raw.replace(['\r', '\n', '\t'], " ");

    // 1. Explicitly redact all configured webhook URLs and secrets.
    let secrets: [Option<&str>; 9] = [
        config.alert_discord_webhook_url.as_deref(),
        config.alert_ntfy_url.as_deref(),
        config.alert_ntfy_token.as_deref(),
        config.alert_pushover_token.as_deref(),
        config.alert_pushover_user.as_deref(),
        config.alert_gotify_url.as_deref(),
        config.alert_gotify_token.as_deref(),
        config.alert_telegram_bot_token.as_deref(),
        config.alert_telegram_api_base.as_deref(),
    ];
    for secret in secrets.into_iter().flatten() {
        let trimmed = secret.trim();
        if !trimmed.is_empty() {
            cleaned = cleaned.replace(trimmed, "[REDACTED]");
        }
    }

    // 2. Redact any remaining http:// or https:// URLs.
    cleaned = redact_urls(&cleaned);

    // 3. Redact Bearer tokens and Telegram `bot<id>:<token>` segments if present.
    cleaned = redact_bearer_tokens(&cleaned);

    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate(&collapsed, 240)
}

fn redact_urls(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = find_url_scheme(rest) {
        out.push_str(&rest[..pos]);
        out.push_str("[REDACTED_URL]");
        let after = &rest[pos..];
        let end = after
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | ')' | ']' | '>' | ','))
            .unwrap_or(after.len());
        rest = &after[end..];
    }
    out.push_str(rest);
    out
}

fn find_url_scheme(s: &str) -> Option<usize> {
    let lower = s.to_ascii_lowercase();
    match (lower.find("https://"), lower.find("http://")) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

fn redact_bearer_tokens(input: &str) -> String {
    let mut tokens: Vec<String> = Vec::new();
    let mut redact_next = false;
    for part in input.split_whitespace() {
        if redact_next {
            tokens.push("[REDACTED]".to_string());
            redact_next = false;
            continue;
        }
        if part.eq_ignore_ascii_case("bearer") {
            tokens.push(part.to_string());
            redact_next = true;
        } else if part.starts_with("bot") && part.contains(':') {
            tokens.push("[REDACTED]".to_string());
        } else {
            tokens.push(part.to_string());
        }
    }
    tokens.join(" ")
}

fn truncate(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        return raw.to_string();
    }
    let head: String = raw.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{IssueStatus, MediaKind, Platform, UserSummary};

    fn sample_issue(severity: IssueSeverity, votes: i64) -> IssueSummary {
        IssueSummary {
            id: "issue-99".to_string(),
            reporter: UserSummary {
                id: "u1".to_string(),
                username: "alex".to_string(),
                display_name: "Alex Rivera".to_string(),
                is_admin: false,
                has_avatar: false,
                avatar_url: None,
            },
            platform: Platform::AppleTv,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: Some("jf-42".to_string()),
            media_title: "Severance".to_string(),
            media_detail: Some("S02E03".to_string()),
            symptom: Some("Buffering or stuttering".to_string()),
            summary: "Severance — Buffering or stuttering (Apple TV)".to_string(),
            description: "Pauses every 90 seconds around minute 24.".to_string(),
            severity,
            status: IssueStatus::Open,
            admin_note: None,
            resolved_by: None,
            vote_count: votes,
            viewer_voted: false,
            comment_count: 0,
            has_screenshot: false,
            has_playback_snapshot: true,
            merged_into_id: None,
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn formats_outage_vote_threshold_and_test_alerts() {
        let outage = format_alert(
            &AlertEvent::OutageIssue(sample_issue(IssueSeverity::Outage, 0)),
            "https://hub.example.com/",
        );
        assert!(outage.title.starts_with("OUTAGE:"));
        assert_eq!(outage.ntfy_priority, "5");
        assert_eq!(outage.gotify_priority, 10);
        assert_eq!(
            outage.link_url.as_deref(),
            Some("https://hub.example.com/issues?id=issue-99")
        );

        let spike = format_alert(
            &AlertEvent::VoteThreshold {
                issue: sample_issue(IssueSeverity::Normal, 3),
                threshold: 3,
            },
            "https://hub.example.com",
        );
        assert!(spike.title.contains("3+ votes"));
        assert_eq!(spike.ntfy_priority, "4");
        assert_eq!(spike.pushover_priority, 1);

        let test = format_alert(
            &AlertEvent::TestAlert {
                actor_name: "Taylor".to_string(),
            },
            "https://hub.example.com",
        );
        assert_eq!(test.title, "McHub test alert");
        assert!(test.body.contains("Taylor"));

        let yt_event = AlertEvent::YouTubeAccountSignedOut {
            fingerprint: "deadbeef1234".to_string(),
            detail: Some("Keeper profile also signed out".to_string()),
        };
        assert_eq!(yt_event.kind_str(), "youtube_account_signed_out");
        assert_eq!(
            yt_event.dedupe_base(),
            "youtube_account_signed_out:deadbeef1234"
        );
        let yt = format_alert(&yt_event, "https://hub.example.com/");
        assert_eq!(yt.title, "YouTube account signed out");
        assert!(yt.body.contains("Admin Operations"));
        assert!(yt.body.contains("Keeper profile also signed out"));
        assert_eq!(yt.link_url.as_deref(), Some("https://hub.example.com"));
        assert_eq!(yt.ntfy_priority, "4");
    }

    #[test]
    fn deterministic_backoff_and_error_sanitization() {
        assert_eq!(backoff_delay_secs(1), 30);
        assert_eq!(backoff_delay_secs(2), 120);
        assert_eq!(backoff_delay_secs(3), 480);
        assert_eq!(backoff_delay_secs(4), 1_800);
        assert_eq!(backoff_delay_secs(5), 7_200);
        assert_eq!(backoff_delay_secs(9), 7_200);

        let mut cfg = Config::default_for_tests(
            "127.0.0.1:0".parse().unwrap(),
            std::path::PathBuf::from("."),
            std::path::PathBuf::from("."),
        );
        cfg.alert_discord_webhook_url =
            Some("https://discord.com/api/webhooks/12345/SECRET_HOOK_TOKEN".to_string());
        cfg.alert_ntfy_token = Some("tk_super_secret_ntfy".to_string());
        cfg.alert_telegram_bot_token = Some("999:TG_SECRET".to_string());

        let dirty = "request failed for https://discord.com/api/webhooks/12345/SECRET_HOOK_TOKEN with Bearer tk_super_secret_ntfy and https://other.internal/path?key=abc and bot999:TG_SECRET";
        let clean = sanitize_error(&cfg, dirty);
        assert!(!clean.contains("SECRET_HOOK_TOKEN"), "leaked hook: {clean}");
        assert!(
            !clean.contains("tk_super_secret_ntfy"),
            "leaked ntfy: {clean}"
        );
        assert!(!clean.contains("TG_SECRET"), "leaked tg: {clean}");
        assert!(!clean.contains("https://"), "leaked url: {clean}");
    }

    #[test]
    fn sanitizes_ntfy_header_control_characters() {
        assert_eq!(
            sanitize_ntfy_header("  Outage\r\nX-Injected:\tvalue  "),
            "Outage X-Injected: value"
        );
        assert_eq!(
            sanitize_ntfy_header("alert\x00\x07\x0b\x1b[31m-ok\x7f"),
            "alert[31m-ok"
        );
        assert_eq!(sanitize_ntfy_header("a \x00 \t\n b \x7f "), "a b");
        assert_eq!(sanitize_ntfy_header("\r\n\t\x00\x1f\x7f   "), "");
        assert_eq!(
            sanitize_ntfy_header("https://hub.example.com/issues?id=42"),
            "https://hub.example.com/issues?id=42"
        );
        assert_eq!(sanitize_ntfy_header("hello\u{0085}world"), "helloworld");
        assert!(validate_ntfy_header_token("tk_valid-123.abc", "bearer token").is_ok());
        assert!(validate_ntfy_header_token("", "bearer token").is_err());
        assert!(validate_ntfy_header_token("\r\n\t", "bearer token").is_err());
        assert!(validate_ntfy_header_token("bad\ntoken", "bearer token").is_err());
        assert!(validate_ntfy_header_token("https://hub.example.com/a b", "Click URL").is_err());
    }
}
