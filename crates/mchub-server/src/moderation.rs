use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use chrono::{Duration, SecondsFormat, Utc};
use mchub_models::{
    AdminReportsResponse, CreateBanRequest, CreateMessageReportRequest, NotificationKind,
    PurgeUserMessagesResponse, ReportResolveAction, ReportStatus, ResolveMessageReportRequest,
    ResolveMessageReportResponse, UserBan, UserSummary, WsServerEvent, MAX_BAN_REASON_CHARS,
    MAX_REPORT_NOTE_CHARS,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    admin::require_admin_revalidated,
    auth::{self, AuthUser},
    error::{ApiError, ApiResult},
    state::AppState,
};

const MAX_REPORT_EXCERPT_CHARS: usize = 280;
const DEFAULT_REPORT_MUTE_HOURS: i64 = 24;
const MAX_REPORT_MUTE_HOURS: i64 = 24 * 30;
const MAX_BAN_HOURS: i64 = 24 * 365 * 10;

#[derive(Debug, Deserialize)]
pub struct ReportsQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
}

/// Centralized mute enforcement for every write of user-generated content.
/// Returns 403 Forbidden with the mute expiry (and optional reason) when active.
pub async fn ensure_not_muted(state: &AppState, user: &UserSummary) -> ApiResult<()> {
    if user.is_admin {
        return Ok(());
    }
    let db = state.db.clone();
    let user_id = user.id.clone();
    let active_mute = tokio::task::spawn_blocking(move || db.get_active_mute(&user_id))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if let Some(mute) = active_mute {
        let reason_part = mute
            .reason
            .as_deref()
            .map(|r| format!(" ({r})"))
            .unwrap_or_default();
        return Err(ApiError::Forbidden(format!(
            "You are currently timed out until {}{reason_part}.",
            mute.muted_until
        )));
    }
    Ok(())
}

pub fn format_ban_message(ban: &UserBan) -> String {
    match ban.banned_until.as_deref() {
        Some(until) => format!(
            "This account is suspended until {until}. Reason: {}",
            ban.reason
        ),
        None => format!(
            "This account is suspended permanently. Reason: {}",
            ban.reason
        ),
    }
}

fn truncate_excerpt(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    if trimmed.chars().count() <= max_chars {
        return trimmed.to_string();
    }
    let head: String = trimmed.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}

fn no_store_json<T: serde::Serialize>(status: StatusCode, payload: T) -> Response {
    let mut resp = (status, Json(payload)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

pub async fn report_message(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(message_id): Path<String>,
    Json(req): Json<CreateMessageReportRequest>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    if !auth.session.user.is_admin {
        if let Err(wait_secs) = state.report_limiter.check_and_record(&auth.session.user.id) {
            return Err(ApiError::TooManyRequests(format!(
                "Too many reports submitted — please wait {wait_secs}s and try again."
            )));
        }
    }

    let clean_note = match req.note.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(note) => {
            if note.chars().count() > MAX_REPORT_NOTE_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Report note must be {MAX_REPORT_NOTE_CHARS} characters or fewer."
                )));
            }
            Some(note.to_string())
        }
        None => None,
    };

    let db = state.db.clone();
    let reporter_id = auth.session.user.id.clone();
    let msg_id = message_id.trim().to_string();
    let reason = req.reason;

    let (report, new_open_count) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let msg = db
            .get_message(&msg_id)?
            .ok_or_else(|| ApiError::NotFound("Message not found.".into()))?;
        if msg.author.id == reporter_id {
            return Err(ApiError::BadRequest(
                "You cannot report your own message.".into(),
            ));
        }
        let excerpt = truncate_excerpt(&msg.body, MAX_REPORT_EXCERPT_CHARS);
        let report = db.create_message_report(
            &msg.id,
            &msg.channel_slug,
            &msg.author.id,
            &excerpt,
            &reporter_id,
            reason,
            clean_note.as_deref(),
        )?;
        let open_count = if report.already_reported {
            None
        } else {
            Some(db.count_open_report_targets()?)
        };
        Ok((report, open_count))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if let Some(open_count) = new_open_count {
        state
            .chat
            .send_to_admins(WsServerEvent::ModerationReportsUpdated { open_count });
    }

    let status = if report.already_reported {
        StatusCode::OK
    } else {
        StatusCode::CREATED
    };
    Ok(no_store_json(status, report))
}

pub async fn list_reports(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Query(query): Query<ReportsQuery>,
) -> ApiResult<Response> {
    require_admin_revalidated(&state, &mut auth).await?;

    let status = match query
        .status
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None => ReportStatus::Open,
        Some(raw) => ReportStatus::parse(raw).ok_or_else(|| {
            ApiError::BadRequest(format!(
                "Invalid report status '{raw}'. Expected 'open' or 'resolved'."
            ))
        })?,
    };
    let limit = query.limit.unwrap_or(50).clamp(1, 200);

    let db = state.db.clone();
    let payload = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let open_count = db.count_open_report_targets()?;
        let reports = db.list_admin_reports(status, limit)?;
        Ok(AdminReportsResponse {
            open_count,
            reports,
        })
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(no_store_json(StatusCode::OK, payload))
}

pub async fn resolve_report(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(report_id): Path<String>,
    Json(req): Json<ResolveMessageReportRequest>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    require_admin_revalidated(&state, &mut auth).await?;

    let applied_mute_hours = if req.action == ReportResolveAction::MuteAuthor {
        let raw_hours = req.mute_hours.unwrap_or(DEFAULT_REPORT_MUTE_HOURS);
        if raw_hours < 1 {
            return Err(ApiError::BadRequest(
                "mute_hours must be at least 1 hour.".into(),
            ));
        }
        Some(raw_hours.clamp(1, MAX_REPORT_MUTE_HOURS))
    } else {
        None
    };

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let action = req.action;
    let report_id_owned = report_id.trim().to_string();

    let (batch, resolved_count, open_count, deleted_msg) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let batch = db
                .get_open_report_batch_by_report_id(&report_id_owned)?
                .ok_or_else(|| ApiError::NotFound("Report not found.".into()))?;

            if action == ReportResolveAction::MuteAuthor {
                if batch.author.id == actor.id || batch.author.is_admin {
                    return Err(ApiError::BadRequest("Cannot timeout an admin user.".into()));
                }
                let hours = applied_mute_hours.unwrap_or(DEFAULT_REPORT_MUTE_HOURS);
                let muted_until = (Utc::now() + Duration::hours(hours))
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                db.upsert_user_mute(
                    &batch.author.id,
                    &muted_until,
                    Some("Timed out following a message report"),
                    &actor.id,
                )?;
            }

            let deleted_msg = if action == ReportResolveAction::DeleteMessage {
                if let Some(existing) = db.get_message(&batch.message_id)? {
                    if db.delete_message(&existing.id)? {
                        Some((existing.id, existing.channel_slug, existing.parent_id))
                    } else {
                        None
                    }
                } else {
                    None
                }
            } else {
                None
            };

            let resolved_count =
                db.resolve_open_reports_for_message(&batch.message_id, action, &actor.id)?;
            let open_count = db.count_open_report_targets()?;

            let action_desc = match action {
                ReportResolveAction::Dismiss => "dismissed".to_string(),
                ReportResolveAction::DeleteMessage => "deleted message".to_string(),
                ReportResolveAction::MuteAuthor => format!(
                    "timed out author for {}h",
                    applied_mute_hours.unwrap_or(DEFAULT_REPORT_MUTE_HOURS)
                ),
            };
            let summary = format!(
                "Resolved {} report(s) on message by {} in #{} ({action_desc})",
                resolved_count.max(batch.open_report_count),
                batch.author.display_name,
                batch.channel_slug
            );
            let _ = db.record_audit(
                Some(&actor),
                "report_resolved",
                "chat_message",
                &batch.message_id,
                &summary,
                Some(&json!({
                    "report_id": report_id_owned,
                    "action": action.as_str(),
                    "resolved_count": resolved_count,
                    "mute_hours": applied_mute_hours,
                })),
            );

            Ok((batch, resolved_count, open_count, deleted_msg))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if let Some((id, channel_slug, parent_id)) = deleted_msg {
        state.chat.broadcast(WsServerEvent::MessageDeleted {
            id,
            channel_slug,
            parent_id,
        });
    }

    // Notify every distinct reporter without revealing which moderation action was taken.
    let link_path = format!("/discuss?channel={}", batch.channel_slug);
    let state_for_notify = Arc::clone(&state);
    let reporters = batch.reporter_ids;
    let _ = tokio::task::spawn_blocking(move || {
        for reporter_id in reporters {
            crate::notifications::notify_user(
                &state_for_notify,
                &reporter_id,
                NotificationKind::Moderation,
                "Thanks — a moderator reviewed your report",
                "A moderator reviewed the chat message you reported.",
                &link_path,
                None,
            );
        }
    })
    .await;

    state
        .chat
        .send_to_admins(WsServerEvent::ModerationReportsUpdated { open_count });

    Ok(no_store_json(
        StatusCode::OK,
        ResolveMessageReportResponse {
            resolved_count,
            message_id: batch.message_id,
            action,
            open_count,
        },
    ))
}

pub async fn list_bans(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    require_admin_revalidated(&state, &mut auth).await?;
    let db = state.db.clone();
    let bans = tokio::task::spawn_blocking(move || db.list_active_bans())
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(no_store_json(StatusCode::OK, bans))
}

pub async fn create_ban(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<CreateBanRequest>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    require_admin_revalidated(&state, &mut auth).await?;

    let target_id = req.user_id.trim().to_string();
    if target_id.is_empty() {
        return Err(ApiError::BadRequest("user_id is required.".into()));
    }
    if target_id == auth.session.user.id {
        return Err(ApiError::BadRequest("You cannot suspend yourself.".into()));
    }

    let reason = req.reason.trim().to_string();
    if reason.is_empty() {
        return Err(ApiError::BadRequest(
            "Suspension reason is required.".into(),
        ));
    }
    if reason.chars().count() > MAX_BAN_REASON_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Suspension reason must be {MAX_BAN_REASON_CHARS} characters or fewer."
        )));
    }

    let (clamped_hours, banned_until) = match req.hours {
        Some(h) => {
            if h < 1 {
                return Err(ApiError::BadRequest(
                    "Suspension duration must be at least 1 hour, or omit hours for a permanent suspension."
                        .into(),
                ));
            }
            let clamped = h.clamp(1, MAX_BAN_HOURS);
            let until = (Utc::now() + Duration::hours(clamped))
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            (Some(clamped), Some(until))
        }
        None => (None, None),
    };

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let target_id_c = target_id.clone();
    let reason_c = reason.clone();
    let banned_until_c = banned_until.clone();

    let (ban, removed_sessions) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let target_user = db
            .get_user(&target_id_c)?
            .ok_or_else(|| ApiError::NotFound("User not found.".into()))?;
        if target_user.is_admin {
            return Err(ApiError::BadRequest(
                "Cannot suspend another admin user.".into(),
            ));
        }

        let ban = db.upsert_user_ban(
            &target_user.id,
            &reason_c,
            banned_until_c.as_deref(),
            &actor.id,
        )?;
        let removed_sessions = db.delete_all_user_sessions(&target_user.id)?;

        let duration_label = match clamped_hours {
            Some(h) => format!("for {h}h"),
            None => "permanently".to_string(),
        };
        let summary = format!(
            "Suspended {} (@{}) {duration_label} ({reason_c})",
            target_user.display_name, target_user.username
        );
        let _ = db.record_audit(
            Some(&actor),
            "user_banned",
            "user",
            &target_user.id,
            &summary,
            Some(&json!({
                "hours": clamped_hours,
                "banned_until": banned_until_c,
                "revoked_sessions": removed_sessions.len(),
            })),
        );

        Ok((ban, removed_sessions))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let mut handles = state.player.drain_user(&ban.user.id);
    let mut logouts = Vec::new();
    for row in removed_sessions {
        state.session_validation_cache.invalidate(&row.token_hash);
        state.session_last_seen_throttle.invalidate(&row.token_hash);
        handles.extend(state.player.drain_session(&row.token_hash));
        if let Ok(jf_token) = state.crypto.decrypt_str(&row.jf_token_enc) {
            logouts.push(crate::player::DeferredJfLogout {
                token: jf_token,
                device_id: row.jf_device_id,
            });
        }
    }
    state.chat.disconnect_user_sessions(&ban.user.id);
    crate::player::spawn_teardown_then_logout(&state, handles, logouts);

    Ok(no_store_json(StatusCode::OK, ban))
}

pub async fn delete_ban(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(user_id): Path<String>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    require_admin_revalidated(&state, &mut auth).await?;

    let target_id = user_id.trim().to_string();
    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let removed = tokio::task::spawn_blocking(move || -> ApiResult<bool> {
        let user_label = db
            .get_user(&target_id)?
            .map(|u| format!("{} (@{})", u.display_name, u.username))
            .unwrap_or_else(|| target_id.clone());
        let removed = db.delete_user_ban(&target_id)?;
        if removed {
            let _ = db.record_audit(
                Some(&actor),
                "user_unbanned",
                "user",
                &target_id,
                &format!("Lifted suspension for {user_label}"),
                None,
            );
        }
        Ok(removed)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if !removed {
        return Err(ApiError::NotFound("Active suspension not found.".into()));
    }

    Ok(no_store_json(StatusCode::OK, json!({ "unbanned": true })))
}

pub async fn purge_user_messages(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(user_id): Path<String>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    require_admin_revalidated(&state, &mut auth).await?;

    let target_id = user_id.trim().to_string();
    let db = state.db.clone();
    let actor = auth.session.user.clone();

    let (resolved_user_id, deleted_events) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let target_user = db
                .get_user(&target_id)?
                .ok_or_else(|| ApiError::NotFound("User not found.".into()))?;
            let messages = db.list_user_messages_for_purge(&target_user.id)?;
            let mut deleted_events = Vec::with_capacity(messages.len());
            for (msg_id, channel_slug, parent_id) in messages {
                if db.delete_message(&msg_id)? {
                    deleted_events.push((msg_id, channel_slug, parent_id));
                }
            }
            let deleted_count = deleted_events.len();
            let _ = db.record_audit(
                Some(&actor),
                "user_messages_purged",
                "user",
                &target_user.id,
                &format!(
                    "Purged {} chat message(s) by {} (@{})",
                    deleted_count, target_user.display_name, target_user.username
                ),
                Some(&json!({ "deleted_count": deleted_count })),
            );
            Ok((target_user.id, deleted_events))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let deleted_count = deleted_events.len();
    for (id, channel_slug, parent_id) in deleted_events {
        state.chat.broadcast(WsServerEvent::MessageDeleted {
            id,
            channel_slug,
            parent_id,
        });
    }

    Ok(no_store_json(
        StatusCode::OK,
        PurgeUserMessagesResponse {
            user_id: resolved_user_id,
            deleted_count,
        },
    ))
}
