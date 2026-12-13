use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
    Json, Router,
};
use bytes::Bytes;
use chrono::{Duration, SecondsFormat, Utc};
use mchub_models::{
    is_valid_channel_icon, is_valid_channel_slug, AdminAuditEntry, AdminChannelsResponse,
    AdminLivePulseResponse, AlertTestResponse, BackupFileInfo, BackupStatusResponse,
    ChannelSummary, CreateChannelRequest, CreateMuteRequest, OpsStatusResponse,
    ReorderChannelsRequest, UpdateChannelRequest, UsageInsightsResponse, UserMute, UserSummary,
    WsServerEvent, MAX_ACTIVE_CHANNELS, MAX_CHANNEL_DESC_CHARS, MAX_CHANNEL_NAME_CHARS,
    MAX_MUTE_REASON_CHARS,
};
use serde::Deserialize;
use serde_json::json;

use crate::{
    auth::{self, AuthUser},
    backup,
    error::{ApiError, ApiResult},
    jellyfin,
    state::AppState,
    webhooks,
};

#[derive(Debug, Deserialize)]
struct InsightsQuery {
    days: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct AuditQuery {
    limit: Option<i64>,
}

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/pulse", get(get_live_pulse))
        .route("/insights", get(get_usage_insights))
        .route("/audit", get(get_audit_log))
        .route("/users", get(list_admin_users))
        .route(
            "/users/{id}/purge-messages",
            post(crate::moderation::purge_user_messages),
        )
        .route("/mutes", get(list_mutes).post(create_mute))
        .route("/mutes/{user_id}", delete(delete_mute))
        .route("/reports", get(crate::moderation::list_reports))
        .route(
            "/reports/{id}/resolve",
            post(crate::moderation::resolve_report),
        )
        .route(
            "/bans",
            get(crate::moderation::list_bans).post(crate::moderation::create_ban),
        )
        .route("/bans/{user_id}", delete(crate::moderation::delete_ban))
        .route("/backups", get(get_backups))
        .route("/backups/run", post(trigger_backup))
        .route("/backups/{name}/download", get(download_backup))
        .route("/ops-status", get(get_ops_status))
        .route("/alerts/test", post(trigger_test_alert))
        .route(
            "/channels",
            get(list_admin_channels).post(create_admin_channel),
        )
        .route("/channels/reorder", post(reorder_admin_channels))
        .route("/channels/{slug}", patch(update_admin_channel))
        .nest("/updates", crate::updater::api_router())
        .nest("/s3-backups", crate::s3_ops::router())
}

pub(crate) async fn require_admin_revalidated(
    state: &AppState,
    auth: &mut AuthUser,
) -> ApiResult<()> {
    jellyfin::revalidate_session(state, auth, false).await?;
    if !auth.session.user.is_admin {
        return Err(ApiError::Forbidden("Admin privileges required".into()));
    }
    Ok(())
}

async fn get_live_pulse(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<AdminLivePulseResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let pulse = jellyfin::fetch_admin_pulse(&state, &auth).await?;
    Ok(Json(pulse))
}

async fn get_usage_insights(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Query(query): Query<InsightsQuery>,
) -> ApiResult<Json<UsageInsightsResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let days = query.days.unwrap_or(30).clamp(1, 365);
    let db = state.db.clone();
    let insights = tokio::task::spawn_blocking(move || db.usage_insights(days))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(insights))
}

async fn get_audit_log(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Query(query): Query<AuditQuery>,
) -> ApiResult<Json<Vec<AdminAuditEntry>>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let limit = query.limit.unwrap_or(50).clamp(1, 200);
    let db = state.db.clone();
    let entries = tokio::task::spawn_blocking(move || db.list_audit_entries(limit))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(entries))
}

async fn list_admin_users(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<Vec<UserSummary>>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let db = state.db.clone();
    let users = tokio::task::spawn_blocking(move || db.list_users())
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(users))
}

async fn list_mutes(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<Vec<UserMute>>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let db = state.db.clone();
    let mutes = tokio::task::spawn_blocking(move || db.list_active_mutes())
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(mutes))
}

async fn create_mute(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<CreateMuteRequest>,
) -> ApiResult<Json<UserMute>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let target_id = req.user_id.trim().to_string();
    if target_id.is_empty() {
        return Err(ApiError::BadRequest("user_id is required".into()));
    }
    if target_id == auth.session.user.id {
        return Err(ApiError::BadRequest("You cannot timeout yourself".into()));
    }

    let db = state.db.clone();
    let actor = auth.session.user;
    let duration_mins = req.duration_minutes.clamp(1, 43_200);
    let reason = req.reason;
    let mute = tokio::task::spawn_blocking(move || -> ApiResult<UserMute> {
        let target_user = db
            .get_user(&target_id)?
            .ok_or_else(|| ApiError::NotFound("User not found".into()))?;
        if target_user.is_admin {
            return Err(ApiError::BadRequest(
                "Cannot timeout another admin user".into(),
            ));
        }

        if let Some(ref reason) = reason {
            if reason.trim().chars().count() > MAX_MUTE_REASON_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Mute reason must be {MAX_MUTE_REASON_CHARS} characters or fewer"
                )));
            }
        }

        let muted_until = (Utc::now() + Duration::minutes(duration_mins))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let mute =
            db.upsert_user_mute(&target_user.id, &muted_until, reason.as_deref(), &actor.id)?;

        let summary = format!(
            "Timed out {} (@{}) for {}m{}",
            target_user.display_name,
            target_user.username,
            duration_mins,
            mute.reason
                .as_deref()
                .map(|r| format!(" ({r})"))
                .unwrap_or_default()
        );
        let _ = db.record_audit(
            Some(&actor),
            "user_muted",
            "user",
            &target_user.id,
            &summary,
            Some(&json!({ "duration_minutes": duration_mins })),
        );

        Ok(mute)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(mute))
}

async fn delete_mute(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(user_id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let actor = auth.session.user;
    let target_id = user_id.trim().to_string();
    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        let removed = db.delete_user_mute(&target_id)?;
        if !removed {
            return Err(ApiError::NotFound("Active mute not found".into()));
        }

        let _ = db.record_audit(
            Some(&actor),
            "user_unmuted",
            "user",
            &target_id,
            &format!("Removed chat timeout for user {target_id}"),
            None,
        );

        Ok(())
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(json!({ "unmuted": true })))
}

async fn get_backups(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<BackupStatusResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let cfg = state.config.clone();
    let backups = tokio::task::spawn_blocking(move || backup::list_backups(&cfg))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(backups))
}

async fn trigger_backup(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
) -> ApiResult<Json<BackupFileInfo>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let state_clone = Arc::clone(&state);
    let actor = auth.session.user.clone();
    let info = tokio::task::spawn_blocking(move || backup::run_backup(&state_clone, Some(&actor)))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    if state.config.backup_s3.is_some() {
        let upload_state = Arc::clone(&state);
        let filename = info.filename.clone();
        tokio::spawn(async move {
            backup::upload_backup_to_s3_if_configured(&upload_state, &filename).await;
            crate::s3_ops::prune_s3_backups_if_configured(&upload_state).await;
        });
    }
    Ok(Json(info))
}

async fn download_backup(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    require_admin_revalidated(&state, &mut auth).await?;

    let cfg = state.config.clone();
    let (path, info) =
        tokio::task::spawn_blocking(move || backup::resolve_backup_for_download(&cfg, &name))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let file = tokio::fs::File::open(&path)
        .await
        .map_err(|e| ApiError::Internal(format!("Failed to open backup file: {e}")))?;
    let file_len = file.metadata().await.map(|m| m.len()).unwrap_or(info.bytes);

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let audit_filename = info.filename.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let summary = format!(
            "Downloaded SQLite backup {} ({} KB)",
            audit_filename,
            (file_len / 1024).max(1)
        );
        let _ = db.record_audit(
            Some(&actor),
            "backup_downloaded",
            "backup",
            &audit_filename,
            &summary,
            None,
        );
    })
    .await;

    let stream = futures::stream::try_unfold(file, |mut file| async move {
        let mut buf = vec![0u8; 64 * 1024];
        match tokio::io::AsyncReadExt::read(&mut file, &mut buf).await {
            Ok(0) => Ok(None),
            Ok(n) => {
                buf.truncate(n);
                Ok(Some((Bytes::from(buf), file)))
            }
            Err(err) => Err(err),
        }
    });

    let disposition = format!("attachment; filename=\"{}\"", info.filename);
    let mut resp = (StatusCode::OK, Body::from_stream(stream)).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.sqlite3"),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition)
            .map_err(|e| ApiError::Internal(format!("Invalid Content-Disposition header: {e}")))?,
    );
    if let Ok(len_val) = HeaderValue::from_str(&file_len.to_string()) {
        resp.headers_mut().insert(header::CONTENT_LENGTH, len_val);
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn get_ops_status(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<OpsStatusResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let cfg = state.config.clone();
    let db = state.db.clone();
    let (backups, recent_ingest_posts, alert_outbox) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let backups = backup::list_backups(&cfg)?;
            let recent_ingest_posts = db.count_recent_ingest_posts(7).unwrap_or(0);
            let alert_outbox = db.alert_outbox_health()?;
            Ok((backups, recent_ingest_posts, alert_outbox))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(OpsStatusResponse {
        alert_channels: state.config.configured_alert_channels(),
        alert_vote_threshold: state.config.alert_vote_threshold,
        ingest_webhook_configured: state.config.ingest_webhook_secret.is_some(),
        ingest_debounce_secs: state.config.ingest_debounce_secs,
        recent_ingest_posts,
        chat_rate_limit_max: state.config.chat_rate_limit_max,
        chat_rate_limit_window_secs: state.config.chat_rate_limit_window_secs,
        backup_enabled: backups.enabled,
        backup_count: backups.backups.len(),
        last_backup_at: backups.backups.first().map(|b| b.created_at.clone()),
        alert_outbox,
    }))
}

async fn trigger_test_alert(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
) -> ApiResult<Json<AlertTestResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let res =
        webhooks::enqueue_and_deliver_test(&state, auth.session.user.display_name.clone()).await?;

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let succeeded = res.succeeded;
    let attempted = res.attempted;
    let _ = tokio::task::spawn_blocking(move || {
        let _ = db.record_audit(
            Some(&actor),
            "alert_test_sent",
            "webhook",
            "alerts",
            &format!("Queued test alert via outbox ({succeeded}/{attempted} delivered)"),
            None,
        );
    })
    .await;

    Ok(Json(res))
}

fn validate_channel_name(raw: &str) -> ApiResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::BadRequest("Channel name cannot be empty.".into()));
    }
    if trimmed.chars().count() > MAX_CHANNEL_NAME_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Channel name must be {MAX_CHANNEL_NAME_CHARS} characters or fewer."
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_channel_description(raw: &str) -> ApiResult<String> {
    let trimmed = raw.trim();
    if trimmed.chars().count() > MAX_CHANNEL_DESC_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Channel description must be {MAX_CHANNEL_DESC_CHARS} characters or fewer."
        )));
    }
    Ok(trimmed.to_string())
}

fn validate_channel_icon(raw: &str) -> ApiResult<String> {
    let trimmed = raw.trim();
    if !is_valid_channel_icon(trimmed) {
        return Err(ApiError::BadRequest(format!(
            "Icon '{trimmed}' is not an allowed channel icon."
        )));
    }
    Ok(trimmed.to_string())
}

async fn list_admin_channels(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<AdminChannelsResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let db = state.db.clone();
    let channels = tokio::task::spawn_blocking(move || db.list_all_channels())
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    let active_count = channels.iter().filter(|c| !c.is_archived()).count();
    Ok(Json(AdminChannelsResponse {
        channels,
        active_count,
        max_active: MAX_ACTIVE_CHANNELS,
    }))
}

async fn create_admin_channel(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<CreateChannelRequest>,
) -> ApiResult<(StatusCode, Json<ChannelSummary>)> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    require_admin_revalidated(&state, &mut auth).await?;

    let name = validate_channel_name(&req.name)?;
    let description = validate_channel_description(&req.description)?;
    let icon = validate_channel_icon(&req.icon)?;

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let (created, active_channels) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let created = db.create_channel(&name, &description, &icon, &actor.id)?;
        let _ = db.record_audit(
            Some(&actor),
            "channel_created",
            "channel",
            &created.slug,
            &format!("Created channel {} (#{})", created.name, created.slug),
            Some(&json!({ "icon": created.icon })),
        );
        let active = db.list_channels()?;
        Ok((created, active))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::ChannelsUpdated {
        channels: active_channels,
    });

    Ok((StatusCode::CREATED, Json(created)))
}

async fn update_admin_channel(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(slug): Path<String>,
    Json(req): Json<UpdateChannelRequest>,
) -> ApiResult<Json<ChannelSummary>> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    require_admin_revalidated(&state, &mut auth).await?;

    let slug = slug.trim().to_string();
    if !is_valid_channel_slug(&slug) {
        return Err(ApiError::NotFound(format!("Channel '{slug}' not found")));
    }

    if req.name.is_none()
        && req.description.is_none()
        && req.icon.is_none()
        && req.archived.is_none()
    {
        return Err(ApiError::BadRequest(
            "Provide at least one channel field to update.".into(),
        ));
    }

    let name = req.name.as_deref().map(validate_channel_name).transpose()?;
    let description = req
        .description
        .as_deref()
        .map(validate_channel_description)
        .transpose()?;
    let icon = req.icon.as_deref().map(validate_channel_icon).transpose()?;
    let archived = req.archived;

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let (updated, active_channels) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let (updated, archive_transition) = db.update_channel(
            &slug,
            name.as_deref(),
            description.as_deref(),
            icon.as_deref(),
            archived,
        )?;
        let (action, summary) = match archive_transition {
            Some(true) => (
                "channel_archived",
                format!("Archived channel {} (#{})", updated.name, updated.slug),
            ),
            Some(false) => (
                "channel_unarchived",
                format!("Restored channel {} (#{})", updated.name, updated.slug),
            ),
            None => (
                "channel_updated",
                format!("Updated channel {} (#{})", updated.name, updated.slug),
            ),
        };
        let _ = db.record_audit(
            Some(&actor),
            action,
            "channel",
            &updated.slug,
            &summary,
            Some(&json!({
                "name": updated.name,
                "icon": updated.icon,
                "archived": updated.is_archived(),
            })),
        );
        let active = db.list_channels()?;
        Ok((updated, active))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::ChannelsUpdated {
        channels: active_channels,
    });

    Ok(Json(updated))
}

async fn reorder_admin_channels(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<ReorderChannelsRequest>,
) -> ApiResult<Json<AdminChannelsResponse>> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    require_admin_revalidated(&state, &mut auth).await?;

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let slugs = req.slugs;
    let (channels, active_channels) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let channels = db.reorder_channels(&slugs)?;
        let _ = db.record_audit(
            Some(&actor),
            "channels_reordered",
            "channel",
            "order",
            &format!("Reordered {} chat channel(s)", slugs.len()),
            Some(&json!({ "slugs": slugs })),
        );
        let active = db.list_channels()?;
        Ok((channels, active))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::ChannelsUpdated {
        channels: active_channels,
    });

    let active_count = channels.iter().filter(|c| !c.is_archived()).count();
    Ok(Json(AdminChannelsResponse {
        channels,
        active_count,
        max_active: MAX_ACTIVE_CHANNELS,
    }))
}
