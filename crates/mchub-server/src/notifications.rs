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
    RequestMediaKind, UpdateNotificationPrefsRequest, WebPushConfigResponse, WebPushStatusResponse,
    WebPushSubscriptionRequest, WebPushUnsubscribeRequest, WsServerEvent,
};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tracing::warn;
use zeroize::Zeroizing;

use crate::{
    auth::{self, AuthUser},
    crypto::Crypto,
    error::{ApiError, ApiResult},
    state::AppState,
    webpush,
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
    media: Option<SeerrWebhookMediaInfo>,
    #[serde(default)]
    request: Option<SeerrWebhookRequestInfo>,
}

#[derive(Debug, Deserialize)]
pub struct SeerrWebhookMediaInfo {
    #[serde(default, alias = "mediaType")]
    media_type: Option<String>,
    #[serde(
        default,
        rename = "tmdbId",
        alias = "tmdb_id",
        deserialize_with = "deserialize_opt_u64_tolerant"
    )]
    tmdb_id: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub struct SeerrWebhookRequestInfo {
    #[serde(
        default,
        alias = "requestId",
        deserialize_with = "deserialize_opt_string_tolerant"
    )]
    request_id: Option<String>,
    #[serde(
        default,
        rename = "requestedBy_id",
        alias = "requestedBy_userId",
        deserialize_with = "deserialize_opt_i64_tolerant"
    )]
    requested_by_id: Option<i64>,
    #[serde(default, rename = "requestedBy_username")]
    requested_by_username: Option<String>,
    #[serde(default, rename = "requestedBy_email")]
    requested_by_email: Option<String>,
}

fn deserialize_opt_u64_tolerant<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        serde_json::Value::Number(n) => Ok(n.as_u64().filter(|&id| id > 0)),
        serde_json::Value::String(s) => Ok(s.trim().parse::<u64>().ok().filter(|&id| id > 0)),
        _ => Ok(None),
    }
}

fn deserialize_opt_i64_tolerant<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        serde_json::Value::Number(n) => Ok(n.as_i64().filter(|&id| id > 0)),
        serde_json::Value::String(s) => Ok(s.trim().parse::<i64>().ok().filter(|&id| id > 0)),
        _ => Ok(None),
    }
}

fn deserialize_opt_string_tolerant<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let val = Option::<serde_json::Value>::deserialize(deserializer)?;
    let Some(v) = val else {
        return Ok(None);
    };
    match v {
        serde_json::Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
        serde_json::Value::Number(n) => Ok(Some(n.to_string())),
        _ => Ok(None),
    }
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
            crate::webpush::dispatch_notification(
                state,
                user_id,
                &clean_title,
                &clean_body,
                link_path,
                kind.as_str(),
            );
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
        .route("/push/config", get(get_web_push_config))
        .route("/push/subscribe", post(subscribe_web_push))
        .route("/push/unsubscribe", post(unsubscribe_web_push))
        .route("/read-all", post(mark_all_read))
        .route("/{id}/read", post(mark_one_read))
}

async fn get_web_push_config(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let payload = match state.web_push.as_ref() {
        Some(service) => {
            let db = state.db.clone();
            let uid = auth.session.user.id.clone();
            let subscription_count =
                tokio::task::spawn_blocking(move || db.count_web_push_subscriptions(&uid))
                    .await
                    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
            WebPushConfigResponse {
                enabled: true,
                public_key: Some(service.public_key().to_string()),
                subscription_count,
            }
        }
        None => WebPushConfigResponse {
            enabled: false,
            public_key: None,
            subscription_count: 0,
        },
    };

    let mut resp = (StatusCode::OK, Json(payload)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn subscribe_web_push(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<WebPushSubscriptionRequest>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    if let Err(retry_secs) = state
        .push_sub_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many push subscription updates. Wait {retry_secs}s and try again."
        )));
    }

    let Some(service) = state.web_push.as_ref() else {
        return Err(ApiError::ServiceUnavailable(
            "Web Push notifications are not enabled".into(),
        ));
    };

    let normalized_endpoint =
        webpush::validate_push_endpoint(&req.endpoint, service.allow_insecure_loopback())
            .map_err(ApiError::BadRequest)?;
    let p256dh_trimmed = req.keys.p256dh.trim();
    let auth_trimmed = req.keys.auth.trim();
    webpush::decode_p256dh(p256dh_trimmed).map_err(ApiError::BadRequest)?;
    let _auth_decoded =
        Zeroizing::new(webpush::decode_auth_secret(auth_trimmed).map_err(ApiError::BadRequest)?);

    let endpoint_str = normalized_endpoint.as_str();
    let endpoint_hash = Crypto::hash_token(endpoint_str);
    let endpoint_enc = state
        .crypto
        .encrypt_str(endpoint_str)
        .map_err(|e| ApiError::Internal(format!("Failed to encrypt Web Push endpoint: {e}")))?;
    let p256dh_enc = state
        .crypto
        .encrypt_str(p256dh_trimmed)
        .map_err(|e| ApiError::Internal(format!("Failed to encrypt Web Push p256dh key: {e}")))?;
    let auth_enc = state
        .crypto
        .encrypt_str(auth_trimmed)
        .map_err(|e| ApiError::Internal(format!("Failed to encrypt Web Push auth secret: {e}")))?;
    let user_agent = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.chars().take(256).collect::<String>());

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let subscription_count = tokio::task::spawn_blocking(move || {
        db.upsert_web_push_subscription(
            &uid,
            &endpoint_hash,
            &endpoint_enc,
            &p256dh_enc,
            &auth_enc,
            user_agent.as_deref(),
        )
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let mut resp = (
        StatusCode::OK,
        Json(WebPushStatusResponse {
            ok: true,
            subscription_count,
        }),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn unsubscribe_web_push(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<WebPushUnsubscribeRequest>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;
    if let Err(retry_secs) = state
        .push_sub_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many push subscription updates. Wait {retry_secs}s and try again."
        )));
    }

    let trimmed = req.endpoint.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return Err(ApiError::BadRequest(
            "Push endpoint URL must be between 1 and 2048 bytes".to_string(),
        ));
    }

    let normalized = url::Url::parse(trimmed)
        .map(|u| u.as_str().to_string())
        .unwrap_or_else(|_| trimmed.to_string());
    let endpoint_hash = Crypto::hash_token(&normalized);
    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let subscription_count = tokio::task::spawn_blocking(move || {
        db.delete_web_push_subscription_for_user(&uid, &endpoint_hash)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let mut resp = (
        StatusCode::OK,
        Json(WebPushStatusResponse {
            ok: true,
            subscription_count,
        }),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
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
        let mut matched_user_ids: Vec<String> = Vec::new();
        if let Some(req_info) = payload.request.as_ref() {
            if let Some(linked_uid) = state.db.find_user_id_by_seerr_link(
                req_info.requested_by_id,
                req_info.requested_by_username.as_deref(),
                req_info.requested_by_email.as_deref(),
            )? {
                matched_user_ids.push(linked_uid);
            } else {
                let candidates = [
                    req_info.requested_by_username.as_deref(),
                    req_info
                        .requested_by_email
                        .as_deref()
                        .and_then(|e| e.split('@').next()),
                ];
                for candidate in candidates.into_iter().flatten() {
                    if let Some(user) = state.db.find_user_by_username(candidate)? {
                        matched_user_ids.push(user.id);
                        break;
                    }
                }
            }
        }

        let admin_ids = state.db.list_admin_user_ids()?;
        let admin_set: HashSet<&str> = admin_ids.iter().map(String::as_str).collect();

        let mut target_user_ids = if matched_user_ids.is_empty() {
            admin_ids.clone()
        } else {
            matched_user_ids.clone()
        };

        let mut seen = HashSet::new();
        target_user_ids.retain(|id| seen.insert(id.clone()));

        let notif_type = payload
            .notification_type
            .as_deref()
            .unwrap_or("")
            .to_ascii_uppercase();

        let media_type = payload
            .media
            .as_ref()
            .and_then(|m| m.media_type.as_deref())
            .and_then(RequestMediaKind::parse);
        let tmdb_id = payload.media.as_ref().and_then(|m| m.tmdb_id);
        let request_id_num = payload
            .request
            .as_ref()
            .and_then(|r| r.request_id.as_deref())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&id| id > 0);

        let link_path = match (media_type, tmdb_id) {
            (Some(mt), Some(id)) => format!("/requests/{}/{id}", mt.as_str()),
            _ if notif_type.contains("AVAILABLE") => "/".to_string(),
            _ => "/requests".to_string(),
        };

        state.requests.invalidate_all();
        if notif_type.contains("AVAILABLE") {
            state.media_home_cache.invalidate_all();
        }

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
            .unwrap_or("Seerr update");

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
            .unwrap_or("Check Requests or your Jellyfin library for the latest status.");

        let notified = target_user_ids.len();
        for uid in &target_user_ids {
            notify_user(
                &state,
                uid,
                NotificationKind::SeerrAvailable,
                title,
                body,
                &link_path,
                None,
            );
        }

        let detailed_event = WsServerEvent::RequestsUpdated {
            media_type,
            tmdb_id,
            request_id: request_id_num,
        };
        for uid in &matched_user_ids {
            if !admin_set.contains(uid.as_str()) {
                state.chat.send_to_user(uid, detailed_event.clone());
            }
        }
        state.chat.send_to_admins(detailed_event);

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
