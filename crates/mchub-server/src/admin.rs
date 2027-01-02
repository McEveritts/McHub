use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
    Json, Router,
};
use bytes::Bytes;
use chrono::{Duration, SecondsFormat, Utc};
use mchub_models::{
    is_valid_channel_icon, is_valid_channel_slug, AdminAuditEntry, AdminChannelsResponse,
    AdminLivePulseResponse, AdminNativePlayerHandle, AlertTestResponse, BackupFileInfo,
    BackupStatusResponse, ChannelSummary, ClientBrowserFamily, CreateChannelRequest,
    CreateMuteRequest, NativePlayerPulseSummary, OpsStatusResponse, PlayMethodKind,
    ReorderChannelsRequest, StopNativePlayerHandleResponse, TubeAccessUpdateRequest,
    TubeAccountRequest, TubeAdminHealthResponse, TubeAdminUserRow, TubeStatus,
    UpdateChannelRequest, UsageInsightsResponse, UserMute, UserSummary, WsServerEvent,
    MAX_ACTIVE_CHANNELS, MAX_CHANNEL_DESC_CHARS, MAX_CHANNEL_NAME_CHARS, MAX_MUTE_REASON_CHARS,
};
use mchub_youtube::YouTubeError;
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
        .route(
            "/pulse/handles/{handle_id}/stop",
            post(stop_native_player_handle),
        )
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
        .route("/tube/health", get(get_tube_health))
        .route("/tube/canary", post(run_tube_canary))
        .route("/tube/reset", post(reset_tube_breakers))
        .route(
            "/tube/account",
            put(sign_in_to_youtube).delete(sign_out_of_youtube),
        )
        .route("/tube/account/keeper", post(sign_in_from_keeper))
        .route("/tube/users", get(list_tube_users))
        .route("/tube/users/{user_id}", patch(update_tube_user_access))
        .route("/music/health", get(crate::music::admin::health_handler))
        .route("/music/canary", post(crate::music::admin::canary_handler))
        .route(
            "/music/cache/purge",
            post(crate::music::admin::cache_purge_handler),
        )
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

fn browser_label(browser: ClientBrowserFamily) -> &'static str {
    match browser {
        ClientBrowserFamily::Chromium => "Chromium",
        ClientBrowserFamily::Firefox => "Firefox",
        ClientBrowserFamily::Safari => "Safari",
        ClientBrowserFamily::Other => "Browser",
    }
}

fn build_native_player_pulse_summary(
    raw_handles: Vec<crate::player::registry::AdminHandleRecord>,
    user_names: &HashMap<String, String>,
) -> NativePlayerPulseSummary {
    let mut direct_play_count = 0usize;
    let mut direct_stream_count = 0usize;
    let mut transcode_count = 0usize;
    let mut live_count = 0usize;
    let mut paused_count = 0usize;

    let handles: Vec<AdminNativePlayerHandle> = raw_handles
        .into_iter()
        .map(|rec| {
            match rec.play_method {
                PlayMethodKind::DirectPlay => direct_play_count += 1,
                PlayMethodKind::DirectStream => direct_stream_count += 1,
                PlayMethodKind::Transcode => transcode_count += 1,
                PlayMethodKind::Unknown => {}
            }
            if rec.is_live {
                live_count += 1;
            }
            if rec.is_paused {
                paused_count += 1;
            }
            let username = user_names
                .get(&rec.user_id)
                .cloned()
                .unwrap_or_else(|| "Viewer".to_string());
            AdminNativePlayerHandle {
                handle_id: rec.admin_id,
                user_id: rec.user_id,
                username,
                browser: browser_label(rec.browser).to_string(),
                media_title: rec.media_title,
                media_detail: rec.media_detail,
                media_kind: rec.media_kind,
                play_method: rec.play_method,
                video_codec: rec.video_codec,
                audio_codec: rec.audio_codec,
                bitrate_kbps: rec.bitrate_kbps,
                position_label: rec.position_label,
                subtitle_burn_in: rec.subtitle_burn_in,
                is_paused: rec.is_paused,
                is_live: rec.is_live,
                is_demo: rec.is_demo,
                age_secs: rec.age_secs,
                idle_secs: rec.idle_secs,
            }
        })
        .collect();

    NativePlayerPulseSummary {
        active_handles: handles.len(),
        direct_play_count,
        direct_stream_count,
        transcode_count,
        live_count,
        paused_count,
        handles,
    }
}

async fn get_live_pulse(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<AdminLivePulseResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let mut pulse = jellyfin::fetch_admin_pulse(&state, &auth).await?;
    let raw_handles = state.player.list_admin_handles();
    let user_names: HashMap<String, String> = if raw_handles.is_empty() {
        HashMap::new()
    } else {
        let db = state.db.clone();
        tokio::task::spawn_blocking(move || db.list_users())
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
            .into_iter()
            .map(|u| {
                let label = if !u.display_name.trim().is_empty() {
                    u.display_name
                } else {
                    u.username
                };
                (u.id, label)
            })
            .collect()
    };
    pulse.native_player = build_native_player_pulse_summary(raw_handles, &user_names);
    Ok(Json(pulse))
}

async fn stop_native_player_handle(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(handle_id): Path<String>,
) -> ApiResult<Json<StopNativePlayerHandleResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_admin_revalidated(&state, &mut auth).await?;

    let handle_id = handle_id.trim().to_string();
    if !crate::player::registry::is_valid_admin_handle_id(&handle_id) {
        return Err(ApiError::NotFound(
            "Native player handle not found or already stopped".into(),
        ));
    }

    let stopped = crate::player::admin_stop_handle(&state, &handle_id)
        .await
        .ok_or_else(|| {
            ApiError::NotFound("Native player handle not found or already stopped".into())
        })?;

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let audit_handle_id = handle_id.clone();
    let audit_title = stopped.media_title.clone();
    let audit_user_id = stopped.user_id.clone();
    let audit_item_id = stopped.item_id.clone();
    let audit_method = crate::player::registry::play_method_metric_label(stopped.play_method);
    let audit_is_live = stopped.is_live;
    let _ = tokio::task::spawn_blocking(move || {
        let target_label = db
            .get_user(&audit_user_id)
            .ok()
            .flatten()
            .map(|u| {
                if !u.display_name.trim().is_empty() {
                    format!("{} (@{})", u.display_name, u.username)
                } else {
                    format!("@{}", u.username)
                }
            })
            .unwrap_or_else(|| audit_user_id.clone());
        let summary = format!("Stopped native player stream for {target_label} ({audit_title})");
        let _ = db.record_audit(
            Some(&actor),
            "player_handle_stopped",
            "player_handle",
            &audit_handle_id,
            &summary,
            Some(&json!({
                "user_id": audit_user_id,
                "item_id": audit_item_id,
                "media_title": audit_title,
                "play_method": audit_method,
                "is_live": audit_is_live,
            })),
        );
    })
    .await;

    Ok(Json(StopNativePlayerHandleResponse {
        stopped: true,
        handle_id,
        media_title: stopped.media_title,
    }))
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
    let s3_tracker = state.s3_backup_status.clone();
    let db = state.db.clone();
    let backups = tokio::task::spawn_blocking(move || {
        backup::list_backups_with_status(&cfg, &s3_tracker, &db)
    })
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
    let s3_tracker = state.s3_backup_status.clone();
    let db = state.db.clone();
    let (backups, recent_ingest_posts, alert_outbox) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let backups = backup::list_backups_with_status(&cfg, &s3_tracker, &db)?;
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
        backup_s3: backups.s3,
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

// =============================================================================================
// Tube (native YouTube) administration
// =============================================================================================

async fn build_tube_health(
    state: &Arc<AppState>,
    refresh_pot: bool,
) -> ApiResult<TubeAdminHealthResponse> {
    let tube = &state.tube;
    if refresh_pot && state.config.tube.enabled && !state.config.demo_mode {
        let _ = tube
            .engine
            .pot_health_cached(std::time::Duration::from_secs(60))
            .await;
    }
    let engine = tube.engine.health();
    let cache = tube.cache.clone();
    let (cached_channels, cached_videos, cached_clients) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let now = Utc::now().timestamp();
            Ok((
                cache.count_channels()?,
                cache.count_videos()?,
                cache.client_health_entries(now)?,
            ))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    let clients = if engine.clients.is_empty() {
        cached_clients
    } else {
        engine.clients.clone()
    };
    let last_canary = engine.last_canary.as_ref();
    Ok(TubeAdminHealthResponse {
        enabled: state.config.tube.enabled,
        demo_mode: state.config.demo_mode,
        account: engine.account.filter(|_| !state.config.demo_mode),
        account_keeper_configured: !state.config.demo_mode && tube.keeper.is_configured(),
        account_keeper_error: if state.config.demo_mode {
            None
        } else {
            tube.keeper.last_error()
        },
        pot_configured: engine.pot_configured,
        pot_healthy: engine.pot_healthy,
        pot_last_error: engine.pot_last_error,
        pot_builtin: tube.pot_helper.ready().is_some(),
        pot_blocked: tube.pot_helper.blocked_reason().map(str::to_string),
        jsc_mode: engine.jsc_mode,
        active_streams: tube.stream_guard.active_count(),
        cached_players: engine.cached_players,
        cached_preprocessed_players: engine.cached_preprocessed_players,
        cached_channels,
        cached_videos,
        rss_breaker_open: tube.rss_breaker_open(),
        rss_breaker_until: tube.rss_breaker_until_iso(),
        feed_poll_paused_reason: tube.feed_poll_paused_reason().map(str::to_string),
        clients,
        egress_family: Some(engine.egress_family),
        player_id: engine.player_id,
        visitor_data_age_secs: engine.visitor_data_age_secs,
        last_canary_at: last_canary.map(|c| c.checked_at.clone()),
        last_canary_ok: last_canary.map(|c| c.ok),
        last_canary_error: last_canary.and_then(|c| c.error.clone()),
        last_canary_client: last_canary.and_then(|c| c.client_used.clone()),
        last_canary_latency_ms: last_canary.map(|c| c.latency_ms),
    })
}

fn require_tube_enabled(state: &AppState) -> ApiResult<()> {
    if state.config.tube.enabled {
        return Ok(());
    }
    Err(ApiError::with_code(
        StatusCode::SERVICE_UNAVAILABLE,
        "tube_disabled",
        "YouTube is disabled on this server",
    ))
}

/// `GET /api/hub/admin/tube/health`: engine, cache and stream health snapshot.
async fn get_tube_health(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<TubeAdminHealthResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    Ok(Json(build_tube_health(&state, true).await?))
}

/// `POST /api/hub/admin/tube/reset`: clears all InnerTube client & RSS circuit breakers.
async fn reset_tube_breakers(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
) -> ApiResult<Json<TubeAdminHealthResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_tube_enabled(&state)?;
    let cleared_clients = state.tube.engine.reset_client_breakers();
    let cleared_rss = state.tube.reset_rss_breaker();
    let summary = format!(
        "Reset YouTube cooldowns ({cleared_clients} client{}, RSS breaker {})",
        if cleared_clients == 1 { "" } else { "s" },
        if cleared_rss { "cleared" } else { "unchanged" }
    );
    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let _ = tokio::task::spawn_blocking(move || {
        let _ = db.record_audit(
            Some(&actor),
            "tube_breakers_reset",
            "tube",
            "breakers",
            &summary,
            None,
        );
    })
    .await;
    Ok(Json(build_tube_health(&state, true).await?))
}

fn require_youtube_account(state: &AppState) -> ApiResult<()> {
    require_tube_enabled(state)?;
    if state.config.demo_mode {
        return Err(ApiError::Conflict(
            "The demo doesn't use a YouTube account".into(),
        ));
    }
    Ok(())
}

async fn audit_youtube_account(
    state: &AppState,
    auth: &AuthUser,
    action: &'static str,
    summary: &'static str,
) {
    let (db, actor) = (state.db.clone(), auth.session.user.clone());
    let _ = tokio::task::spawn_blocking(move || {
        let _ = db.record_audit(Some(&actor), action, "tube", "account", summary, None);
    })
    .await;
}

/// `PUT /api/hub/admin/tube/account`: signs McHub in to YouTube with a browser's cookies. They
/// are checked first, and the account used so far stays if YouTube doesn't accept them.
async fn sign_in_to_youtube(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<TubeAccountRequest>,
) -> ApiResult<Json<TubeAdminHealthResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_youtube_account(&state)?;
    let refused = |code, why: String| {
        Err(ApiError::with_code(
            StatusCode::UNPROCESSABLE_ENTITY,
            code,
            why,
        ))
    };
    match state.tube.engine.sign_in(&req.cookies).await {
        Ok(()) => {}
        Err(YouTubeError::InvalidInput(why)) => {
            return refused(
                "tube_account_unreadable",
                format!("McHub can't use this: {why}."),
            );
        }
        Err(YouTubeError::AccountRequired(_)) => {
            return refused(
                "tube_account_refused",
                "YouTube doesn't accept these cookies. Sign in again in a private window and copy them once more.".into(),
            );
        }
        Err(err) => return Err(crate::tube::proxy::map_yt_error(err)),
    }
    state.tube.keeper.clear_state();
    crate::tube::upkeep::clear_signed_out_alert(&state);
    audit_youtube_account(
        &state,
        &auth,
        "tube_account_signed_in",
        "Signed McHub in to YouTube",
    )
    .await;
    state
        .tube
        .youtube_account
        .save_now(&state.tube.engine)
        .await?;
    Ok(Json(build_tube_health(&state, true).await?))
}

/// `POST /api/hub/admin/tube/account/keeper`: explicitly adopts the signed-in cookies currently
/// stored by the external cookie keeper (`read` only — never launches a browser).
async fn sign_in_from_keeper(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
) -> ApiResult<Json<TubeAdminHealthResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_youtube_account(&state)?;
    state.tube.keeper.adopt_account(&state.tube.engine).await?;
    crate::tube::upkeep::clear_signed_out_alert(&state);
    audit_youtube_account(
        &state,
        &auth,
        "tube_account_signed_in",
        "Signed McHub in to YouTube from the keeper",
    )
    .await;
    state
        .tube
        .youtube_account
        .save_now(&state.tube.engine)
        .await?;
    Ok(Json(build_tube_health(&state, true).await?))
}

/// `DELETE /api/hub/admin/tube/account`: forgets the YouTube account.
async fn sign_out_of_youtube(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
) -> ApiResult<Json<TubeAdminHealthResponse>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_youtube_account(&state)?;
    state.tube.keeper.clear_state();
    crate::tube::upkeep::clear_signed_out_alert(&state);
    if state.tube.engine.sign_out() {
        audit_youtube_account(
            &state,
            &auth,
            "tube_account_removed",
            "Removed McHub's YouTube account",
        )
        .await;
    }
    // Also gets rid of a stored account that could not be decrypted.
    state
        .tube
        .youtube_account
        .save_now(&state.tube.engine)
        .await?;
    Ok(Json(build_tube_health(&state, true).await?))
}

/// `POST /api/hub/admin/tube/canary`: runs an end-to-end extraction + media probe.
async fn run_tube_canary(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
) -> ApiResult<Json<mchub_youtube::CanaryReport>> {
    require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_tube_enabled(&state)?;
    let report = if state.config.demo_mode {
        mchub_youtube::CanaryReport {
            ok: true,
            checked_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            video_id: "mcdAurora01".to_string(),
            client_used: Some("demo".to_string()),
            formats: 1,
            media_ok: Some(true),
            latency_ms: 0,
            error: None,
        }
    } else {
        state
            .tube
            .engine
            .run_canary()
            .await
            .map_err(crate::tube::proxy::map_yt_error)?
    };
    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let summary = if report.ok {
        format!("Tube canary passed ({} ms)", report.latency_ms)
    } else {
        format!(
            "Tube canary failed: {}",
            report.error.as_deref().unwrap_or("unknown error")
        )
    };
    let _ = tokio::task::spawn_blocking(move || {
        let _ = db.record_audit(
            Some(&actor),
            "tube_canary_run",
            "tube",
            "canary",
            &summary,
            None,
        );
    })
    .await;
    Ok(Json(report))
}

/// `GET /api/hub/admin/tube/users`: per-user Tube access flags.
async fn list_tube_users(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<Vec<TubeAdminUserRow>>> {
    require_admin_revalidated(&state, &mut auth).await?;
    let account = state.tube.account.clone();
    let rows = tokio::task::spawn_blocking(move || account.list_admin_users_tube_access())
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(rows))
}

/// `PATCH /api/hub/admin/tube/users/{user_id}` `{ "enabled": bool }`: toggles Tube access,
/// evicts the user's cached Tube auth immediately and pushes `TubeStatusUpdated`.
async fn update_tube_user_access(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(user_id): Path<String>,
    Json(req): Json<TubeAccessUpdateRequest>,
) -> ApiResult<Json<TubeAdminUserRow>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    require_admin_revalidated(&state, &mut auth).await?;
    let user_id = user_id.trim().to_string();
    if user_id.is_empty() || user_id.len() > 128 {
        return Err(ApiError::NotFound("User not found".into()));
    }
    let account = state.tube.account.clone();
    let uid = user_id.clone();
    let enabled = req.enabled;
    let (updated, row) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let updated = account.set_user_tube_access(&uid, enabled)?;
        let row = account
            .list_admin_users_tube_access()?
            .into_iter()
            .find(|r| r.user_id == uid);
        Ok((updated, row))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    let row = match (updated, row) {
        (true, Some(row)) => row,
        _ => return Err(ApiError::NotFound("User not found".into())),
    };

    state.tube.auth_cache.evict_user(&user_id);
    if !enabled {
        state.leave_all_media_parties_and_broadcast(&user_id);
    }
    state.chat.send_to_user(
        &user_id,
        WsServerEvent::TubeStatusUpdated {
            tube: TubeStatus {
                enabled: state.config.tube.enabled,
                allowed: state.config.tube.enabled && enabled,
                demo_mode: state.config.demo_mode,
                max_height: state.config.tube.max_height,
            },
        },
    );
    state.chat.send_to_user(
        &user_id,
        WsServerEvent::MusicStatusUpdated {
            music: state.music.status_for_user(enabled),
        },
    );

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let target = row.user_id.clone();
    let summary = format!(
        "{} YouTube access for {}",
        if enabled { "Enabled" } else { "Disabled" },
        row.username
    );
    let _ = tokio::task::spawn_blocking(move || {
        let _ = db.record_audit(
            Some(&actor),
            "tube_access_updated",
            "user",
            &target,
            &summary,
            Some(&json!({ "enabled": enabled })),
        );
    })
    .await;
    Ok(Json(row))
}
