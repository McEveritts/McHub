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
    let announcements = state.db.list_active_announcements(&auth.session.user.id)?;
    Ok(Json(AnnouncementsResponse { announcements }))
}

async fn create_announcement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: AuthUser,
    Json(req): Json<CreateAnnouncementRequest>,
) -> ApiResult<(StatusCode, Json<Announcement>)> {
    auth::verify_csrf_origin(&state.config, &headers)?;

    if !auth.session.user.is_admin {
        return Err(ApiError::Forbidden(
            "Only administrators can post announcements.".to_string(),
        ));
    }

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

    let created = state.db.create_announcement(
        &auth.session.user.id,
        title,
        body,
        req.tone,
        expires_at.as_deref(),
    )?;

    state.chat.broadcast(WsServerEvent::AnnouncementCreated {
        announcement: created.clone(),
    });

    Ok((StatusCode::CREATED, Json(created)))
}

async fn delete_announcement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    auth::verify_csrf_origin(&state.config, &headers)?;

    if !auth.session.user.is_admin {
        return Err(ApiError::Forbidden(
            "Only administrators can remove announcements.".to_string(),
        ));
    }

    if !state.db.deactivate_announcement(&id)? {
        return Err(ApiError::NotFound("Announcement not found.".to_string()));
    }

    state
        .chat
        .broadcast(WsServerEvent::AnnouncementRemoved { id });

    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn dismiss_announcement(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    auth::verify_csrf_origin(&state.config, &headers)?;

    if !state.db.dismiss_announcement(&id, &auth.session.user.id)? {
        return Err(ApiError::NotFound("Announcement not found.".to_string()));
    }

    state.chat.send_to_user(
        &auth.session.user.id,
        WsServerEvent::AnnouncementDismissed { id },
    );

    Ok(Json(serde_json::json!({ "ok": true })))
}
