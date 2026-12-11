use std::collections::HashSet;
use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use base64::Engine as _;
use mchub_models::{
    NotificationKind, NotificationPrefsResponse, NotificationReadResponse, NotificationsResponse,
    UpdateNotificationPrefsRequest, WsServerEvent,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tracing::warn;

use crate::{
    auth::{self, AuthUser},
    error::{ApiError, ApiResult},
    state::AppState,
};

#[derive(Debug, Deserialize)]
struct ListNotificationsQuery {
    limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct SeerrWebhookPayload {
    #[serde(default)]
    notification_type: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    message: Option<String>,
    #[serde(default)]
    request: Option<SeerrWebhookRequestInfo>,
}

#[derive(Debug, Deserialize)]
pub struct SeerrWebhookRequestInfo {
    #[serde(default, rename = "requestedBy_username")]
    requested_by_username: Option<String>,
    #[serde(default, rename = "requestedBy_email")]
    requested_by_email: Option<String>,
}

pub fn notify_user(
    state: &AppState,
    user_id: &str,
    kind: NotificationKind,
    title: &str,
    body: &str,
    link_path: &str,
    actor_id: Option<&str>,
) {
    match state.db.is_notification_kind_enabled(user_id, kind) {
        Ok(false) => return,
        Ok(true) => {}
        Err(err) => {
            warn!(
                error = %err,
                user_id = %user_id,
                kind = %kind.as_str(),
                "Failed to read notification preference; skipping notification"
            );
            return;
        }
    }

    let clean_title = truncate_str(title.trim(), 160);
    let clean_body = truncate_str(body.trim(), 280);
    match state.db.create_notification(
        user_id,
        kind,
        &clean_title,
        &clean_body,
        link_path,
        actor_id,
    ) {
        Ok(notification) => {
            state
                .chat
                .send_to_user(user_id, WsServerEvent::NotificationCreated { notification });
        }
        Err(err) => {
            warn!(error = %err, user_id = %user_id, "Failed to persist notification");
        }
    }
}

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(list_notifications))
        .route(
            "/prefs",
            get(get_notification_prefs).put(update_notification_prefs),
        )
        .route("/read-all", post(mark_all_read))
        .route("/{id}/read", post(mark_one_read))
}

async fn get_notification_prefs(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let db = state.db.clone();
    let user_id = auth.session.user.id.clone();
    let (prefs, updated_at) =
        tokio::task::spawn_blocking(move || db.get_notification_prefs(&user_id))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let mut resp = (
        StatusCode::OK,
        Json(NotificationPrefsResponse { prefs, updated_at }),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn update_notification_prefs(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<UpdateNotificationPrefsRequest>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let db = state.db.clone();
    let user_id = auth.session.user.id.clone();
    let (prefs, updated_at) =
        tokio::task::spawn_blocking(move || db.update_notification_prefs(&user_id, &req))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.send_to_user(
        &auth.session.user.id,
        WsServerEvent::NotificationPrefsUpdated { prefs },
    );

    let mut resp = (
        StatusCode::OK,
        Json(NotificationPrefsResponse {
            prefs,
            updated_at: Some(updated_at),
        }),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn list_notifications(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(query): Query<ListNotificationsQuery>,
) -> ApiResult<Json<NotificationsResponse>> {
    let limit = query.limit.unwrap_or(30).clamp(1, 100);
    let db = state.db.clone();
    let uid = auth.session.user.id;
    let (notifications, unread_count) =
        tokio::task::spawn_blocking(move || db.list_notifications(&uid, limit))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(NotificationsResponse {
        notifications,
        unread_count,
    }))
}

async fn mark_one_read(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<NotificationReadResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let id_c = id.clone();
    let (found, unread_count) =
        tokio::task::spawn_blocking(move || db.mark_notification_read(&uid, &id_c))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    if !found {
        return Err(ApiError::NotFound("Notification not found.".to_string()));
    }

    state.chat.send_to_user(
        &auth.session.user.id,
        WsServerEvent::NotificationsRead {
            id: Some(id),
            unread_count,
        },
    );

    Ok(Json(NotificationReadResponse {
        ok: true,
        unread_count,
    }))
}

async fn mark_all_read(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
) -> ApiResult<Json<NotificationReadResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    tokio::task::spawn_blocking(move || db.mark_all_notifications_read(&uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.send_to_user(
        &auth.session.user.id,
        WsServerEvent::NotificationsRead {
            id: None,
            unread_count: 0,
        },
    );

    Ok(Json(NotificationReadResponse {
        ok: true,
        unread_count: 0,
    }))
}

pub async fn seerr_webhook_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(payload): Json<SeerrWebhookPayload>,
) -> ApiResult<(StatusCode, Json<serde_json::Value>)> {
    let ip = auth::client_ip_key(&state.config, &headers, remote.0);
    if let Err(retry_secs) = state.webhook_limiter.check_and_record(&ip) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many webhook requests. Wait {retry_secs}s and try again."
        )));
    }
    if let Err(retry_secs) = state.webhook_auth_fail_limiter.check_only(&ip) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many failed webhook authentication attempts. Wait {retry_secs}s and try again."
        )));
    }

    let expected = state
        .config
        .seerr_webhook_secret
        .as_deref()
        .ok_or_else(|| {
            ApiError::ServiceUnavailable("Seerr webhook ingestion is not configured.".to_string())
        })?;

    let Some(provided) = extract_webhook_secret(&headers) else {
        state.webhook_auth_fail_limiter.record(&ip);
        return Err(ApiError::Unauthorized(
            "Missing webhook authentication secret.".to_string(),
        ));
    };

    if !constant_time_eq(&provided, expected) {
        state.webhook_auth_fail_limiter.record(&ip);
        return Err(ApiError::Unauthorized(
            "Invalid webhook secret.".to_string(),
        ));
    }

    let notified = tokio::task::spawn_blocking(move || -> ApiResult<usize> {
        let mut target_user_ids: Vec<String> = Vec::new();
        if let Some(req_info) = payload.request.as_ref() {
            let candidates = [
                req_info.requested_by_username.as_deref(),
                req_info
                    .requested_by_email
                    .as_deref()
                    .and_then(|e| e.split('@').next()),
            ];
            for candidate in candidates.into_iter().flatten() {
                if let Some(user) = state.db.find_user_by_name_or_display(candidate)? {
                    target_user_ids.push(user.id);
                    break;
                }
            }
        }

        if target_user_ids.is_empty() {
            target_user_ids = state.db.list_admin_user_ids()?;
        }

        let mut seen = HashSet::new();
        target_user_ids.retain(|id| seen.insert(id.clone()));

        let notif_type = payload
            .notification_type
            .as_deref()
            .unwrap_or("")
            .to_ascii_uppercase();
        let link_path = if notif_type.contains("AVAILABLE") {
            "/"
        } else {
            "/seerr"
        };

        let title = payload
            .subject
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                payload
                    .event
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("Jellyseerr update");

        let body = payload
            .message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                payload
                    .event
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            })
            .unwrap_or("Check Seerr or your Jellyfin library for the latest status.");

        let notified = target_user_ids.len();
        for uid in target_user_ids {
            notify_user(
                &state,
                &uid,
                NotificationKind::SeerrAvailable,
                title,
                body,
                link_path,
                None,
            );
        }

        Ok(notified)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok((
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "notified": notified,
        })),
    ))
}

pub(crate) fn extract_webhook_secret(headers: &HeaderMap) -> Option<String> {
    for header_name in ["x-mchub-secret", "x-mchub-webhook-secret"] {
        if let Some(raw) = headers.get(header_name).and_then(|v| v.to_str().ok()) {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }

    if let Some(auth_val) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
    {
        let trimmed = auth_val.trim();
        if let Some((scheme, rest)) = trimmed.split_once(' ') {
            if scheme.eq_ignore_ascii_case("bearer") {
                let clean = rest.trim();
                if !clean.is_empty() {
                    return Some(clean.to_string());
                }
            } else if scheme.eq_ignore_ascii_case("basic") {
                let encoded = rest.trim();
                if let Ok(decoded_bytes) = base64::engine::general_purpose::STANDARD.decode(encoded)
                {
                    if let Ok(decoded) = String::from_utf8(decoded_bytes) {
                        if let Some((_user, pass)) = decoded.split_once(':') {
                            let clean = pass.trim();
                            if !clean.is_empty() {
                                return Some(clean.to_string());
                            }
                        }
                    }
                }
            }
        }
    }

    None
}

pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    let ha = Sha256::digest(a.as_bytes());
    let hb = Sha256::digest(b.as_bytes());
    bool::from(ha.as_slice().ct_eq(hb.as_slice()))
}

fn truncate_str(raw: &str, max_chars: usize) -> String {
    if raw.chars().count() <= max_chars {
        return raw.to_string();
    }
    let head: String = raw.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", head.trim_end())
}
