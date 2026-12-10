use std::sync::Arc;

use mchub_models::{AlertTestResponse, IssueSeverity, IssueSummary};
use serde_json::json;
use tracing::{info, warn};

use crate::state::AppState;

#[derive(Clone, Debug)]
pub enum AlertEvent {
    NewIssue(IssueSummary),
    OutageIssue(IssueSummary),
    VoteThreshold { issue: IssueSummary, threshold: i64 },
    TestAlert { actor_name: String },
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
    }
}

pub const MAX_VOTE_ALERT_ATTEMPTS: i64 = 6;

pub fn spawn_dispatch(state: Arc<AppState>, event: AlertEvent) {
    if state.config.configured_alert_channels().is_empty() {
        return;
    }
    tokio::spawn(async move {
        let res = dispatch_all(&state, &event).await;
        if !res.errors.is_empty() {
            warn!(
                attempted = res.attempted,
                succeeded = res.succeeded,
                failed = res.errors.len(),
                "Some outbound admin alert webhooks failed"
            );
        } else if res.attempted > 0 {
            info!(
                channels = ?res.channels,
                "Dispatched outbound admin alert"
            );
        }
    });
}

pub fn spawn_vote_threshold_dispatch(state: Arc<AppState>, issue: IssueSummary, threshold: i64) {
    if state.config.configured_alert_channels().is_empty() {
        return;
    }
    tokio::spawn(async move {
        let _ = deliver_vote_threshold_alert(&state, issue, threshold).await;
    });
}

async fn deliver_vote_threshold_alert(
    state: &AppState,
    issue: IssueSummary,
    threshold: i64,
) -> bool {
    let issue_id = issue.id.clone();
    let res = dispatch_all(state, &AlertEvent::VoteThreshold { issue, threshold }).await;
    if res.attempted == 0 || res.succeeded > 0 {
        let db = state.db.clone();
        let id_c = issue_id.clone();
        let _ = tokio::task::spawn_blocking(move || db.mark_vote_threshold_alert_sent(&id_c)).await;
        if !res.errors.is_empty() {
            warn!(
                issue_id = %issue_id,
                attempted = res.attempted,
                succeeded = res.succeeded,
                failed = res.errors.len(),
                "Vote-threshold alert partially delivered"
            );
        } else if res.attempted > 0 {
            info!(
                issue_id = %issue_id,
                channels = ?res.channels,
                "Dispatched vote-threshold admin alert"
            );
        }
        true
    } else {
        let db = state.db.clone();
        let id_c = issue_id.clone();
        let queued_for_retry = tokio::task::spawn_blocking(move || {
            db.record_vote_threshold_alert_failure(&id_c, MAX_VOTE_ALERT_ATTEMPTS)
        })
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or(false);
        warn!(
            issue_id = %issue_id,
            attempted = res.attempted,
            queued_for_retry,
            "Vote-threshold alert delivery failed across all channels"
        );
        false
    }
}

pub async fn process_pending_vote_alerts(state: &Arc<AppState>) -> usize {
    if state.config.configured_alert_channels().is_empty() {
        return 0;
    }
    let db = state.db.clone();
    let due_ids =
        match tokio::task::spawn_blocking(move || db.list_due_vote_threshold_alerts(10)).await {
            Ok(Ok(ids)) => ids,
            Ok(Err(err)) => {
                warn!(error = %err, "Failed querying pending vote-threshold alerts");
                return 0;
            }
            Err(err) => {
                warn!(error = %err, "Pending vote-threshold alert task failed");
                return 0;
            }
        };

    let threshold = state.config.alert_vote_threshold;
    let mut delivered = 0usize;
    for issue_id in due_ids {
        let db = state.db.clone();
        let id_c = issue_id.clone();
        let issue = match tokio::task::spawn_blocking(move || db.get_issue(&id_c, "")).await {
            Ok(Ok(Some(issue))) => issue,
            Ok(Ok(None)) => {
                let db = state.db.clone();
                let id_c = issue_id.clone();
                let _ =
                    tokio::task::spawn_blocking(move || db.mark_vote_threshold_alert_sent(&id_c))
                        .await;
                continue;
            }
            _ => continue,
        };
        if deliver_vote_threshold_alert(state, issue, threshold).await {
            delivered += 1;
        }
    }
    delivered
}

pub async fn dispatch_all(state: &AppState, event: &AlertEvent) -> AlertTestResponse {
    let fmt = format_alert(event, &state.config.public_url);
    let mut channels = Vec::new();
    let mut errors = Vec::new();
    let mut attempted = 0usize;
    let mut succeeded = 0usize;

    if let Some(ref url) = state.config.alert_discord_webhook_url {
        attempted += 1;
        channels.push("discord".to_string());
        match send_discord(&state.http, url, &fmt).await {
            Ok(()) => succeeded += 1,
            Err(err) => errors.push(format!("discord: {err}")),
        }
    }

    if let Some(ref url) = state.config.alert_ntfy_url {
        attempted += 1;
        channels.push("ntfy".to_string());
        match send_ntfy(
            &state.http,
            url,
            state.config.alert_ntfy_token.as_deref(),
            &fmt,
        )
        .await
        {
            Ok(()) => succeeded += 1,
            Err(err) => errors.push(format!("ntfy: {err}")),
        }
    }

    if let (Some(token), Some(user)) = (
        state.config.alert_pushover_token.as_deref(),
        state.config.alert_pushover_user.as_deref(),
    ) {
        attempted += 1;
        channels.push("pushover".to_string());
        let endpoint = state
            .config
            .alert_pushover_api_url
            .as_deref()
            .unwrap_or("https://api.pushover.net/1/messages.json");
        match send_pushover(&state.http, endpoint, token, user, &fmt).await {
            Ok(()) => succeeded += 1,
            Err(err) => errors.push(format!("pushover: {err}")),
        }
    }

    if let (Some(base_url), Some(token)) = (
        state.config.alert_gotify_url.as_deref(),
        state.config.alert_gotify_token.as_deref(),
    ) {
        attempted += 1;
        channels.push("gotify".to_string());
        match send_gotify(&state.http, base_url, token, &fmt).await {
            Ok(()) => succeeded += 1,
            Err(err) => errors.push(format!("gotify: {err}")),
        }
    }

    if let (Some(bot_token), Some(chat_id)) = (
        state.config.alert_telegram_bot_token.as_deref(),
        state.config.alert_telegram_chat_id.as_deref(),
    ) {
        attempted += 1;
        channels.push("telegram".to_string());
        let api_base = state
            .config
            .alert_telegram_api_base
            .as_deref()
            .unwrap_or("https://api.telegram.org");
        match send_telegram(&state.http, api_base, bot_token, chat_id, &fmt).await {
            Ok(()) => succeeded += 1,
            Err(err) => errors.push(format!("telegram: {err}")),
        }
    }

    AlertTestResponse {
        attempted,
        succeeded,
        channels,
        errors,
    }
}

async fn send_discord(
    http: &reqwest::Client,
    webhook_url: &str,
    alert: &FormattedAlert,
) -> Result<(), String> {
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

async fn send_ntfy(
    http: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    alert: &FormattedAlert,
) -> Result<(), String> {
    let clean_title = alert.title.replace(['\r', '\n'], " ");
    let mut req = http
        .post(url)
        .header("Title", truncate(&clean_title, 200))
        .header("Priority", alert.ntfy_priority)
        .header("Tags", alert.ntfy_tags)
        .body(alert.body.clone());
    if let Some(ref link) = alert.link_url {
        req = req.header("Click", link.replace(['\r', '\n'], ""));
    }
    if let Some(tok) = token {
        req = req.bearer_auth(tok);
    }
    post_json_checked(req).await
}

async fn send_pushover(
    http: &reqwest::Client,
    endpoint: &str,
    token: &str,
    user: &str,
    alert: &FormattedAlert,
) -> Result<(), String> {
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
    alert: &FormattedAlert,
) -> Result<(), String> {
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
    alert: &FormattedAlert,
) -> Result<(), String> {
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

async fn post_json_checked(req: reqwest::RequestBuilder) -> Result<(), String> {
    let resp = req
        .send()
        .await
        .map_err(|e| format!("request failed: {}", e.without_url()))?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {}", status.as_u16()));
    }
    Ok(())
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
    }
}
