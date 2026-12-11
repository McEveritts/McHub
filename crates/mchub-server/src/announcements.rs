use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    routing::{delete, get, post},
    Json, Router,
};
use chrono::{Duration, SecondsFormat, Utc};
use mchub_models::{
    Announcement, AnnouncementsResponse, CreateAnnouncementRequest, WsServerEvent,
    MAX_ANNOUNCEMENT_BODY_CHARS, MAX_ANNOUNCEMENT_TITLE_CHARS,
};

use crate::{
    auth::{self, AuthUser},
    error::{ApiError, ApiResult},
    state::AppState,
};

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(list_announcements).post(create_announcement))
        .route("/{id}", delete(delete_announcement))
        .route("/{id}/dismiss", post(dismiss_announcement))
}

async fn list_announcements(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<Json<AnnouncementsResponse>> {
    let db = state.db.clone();
    let uid = auth.session.user.id;
    let announcements = tokio::task::spawn_blocking(move || db.list_active_announcements(&uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(AnnouncementsResponse { announcements }))
}

async fn create_announcement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Json(req): Json<CreateAnnouncementRequest>,
) -> ApiResult<(StatusCode, Json<Announcement>)> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;

    let title = req.title.trim();
    if title.is_empty() {
        return Err(ApiError::BadRequest(
            "Announcement title cannot be empty.".to_string(),
        ));
    }
    if title.chars().count() > MAX_ANNOUNCEMENT_TITLE_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Announcement title exceeds {MAX_ANNOUNCEMENT_TITLE_CHARS} characters."
        )));
    }

    let body = req
        .body
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("");
    if body.chars().count() > MAX_ANNOUNCEMENT_BODY_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Announcement details exceed {MAX_ANNOUNCEMENT_BODY_CHARS} characters."
        )));
    }

    let expires_at = req.expires_in_hours.map(|hours| {
        let clamped = hours.clamp(1, 720);
        (Utc::now() + Duration::hours(clamped)).to_rfc3339_opts(SecondsFormat::Millis, true)
    });

    let db = state.db.clone();
    let actor = auth.session.user;
    let title = title.to_string();
    let body = body.to_string();
    let tone = req.tone;
    let created = tokio::task::spawn_blocking(move || -> ApiResult<Announcement> {
        let created =
            db.create_announcement(&actor.id, &title, &body, tone, expires_at.as_deref())?;
        let audit_title = truncate_chars(&title, 80);
        let tone_str = created.tone.as_str();
        let summary = format!("Created {tone_str} announcement: \"{audit_title}\"");
        let meta = serde_json::json!({ "tone": tone_str });
        let _ = db.record_audit(
            Some(&actor),
            "announcement_created",
            "announcement",
            &created.id,
            &summary,
            Some(&meta),
        );
        Ok(created)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::AnnouncementCreated {
        announcement: created.clone(),
    });

    Ok((StatusCode::CREATED, Json(created)))
}

async fn delete_announcement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;

    let db = state.db.clone();
    let actor = auth.session.user;
    let id_c = id.clone();
    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        if !db.deactivate_announcement(&id_c)? {
            return Err(ApiError::NotFound("Announcement not found.".to_string()));
        }
        let summary = format!("Deleted announcement {id_c}");
        let _ = db.record_audit(
            Some(&actor),
            "announcement_deleted",
            "announcement",
            &id_c,
            &summary,
            None,
        );
        Ok(())
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state
        .chat
        .broadcast(WsServerEvent::AnnouncementRemoved { id });

    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn dismiss_announcement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let id_c = id.clone();
    let uid = auth.session.user.id.clone();
    let dismissed = tokio::task::spawn_blocking(move || db.dismiss_announcement(&id_c, &uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    if !dismissed {
        return Err(ApiError::NotFound("Announcement not found.".to_string()));
    }

    state.chat.send_to_user(
        &auth.session.user.id,
        WsServerEvent::AnnouncementDismissed { id },
    );

    Ok(Json(serde_json::json!({ "ok": true })))
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}...")
}
