//! Web Push Device Management endpoints (`/api/hub/push-devices/*`).

use std::sync::Arc;

use axum::{
    extract::{Path, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{delete, get},
    Json, Router,
};
use mchub_models::{PushDeviceSummary, PushDevicesResponse, RevokePushDeviceResponse};
use subtle::ConstantTimeEq;

use crate::{
    auth::{self, derive_device_label, AuthUser},
    db::StoredWebPushSubscription,
    error::{ApiError, ApiResult},
    state::AppState,
};

/// Optional request header carrying the lowercase SHA-256 hex digest of the current browser's
/// push subscription endpoint so the server can mark `is_current: true` without ever transmitting
/// or returning the raw push endpoint URL or internal `endpoint_hash`.
const CURRENT_PUSH_ENDPOINT_HASH_HEADER: &str = "x-mchub-push-endpoint-hash";
const MAX_PUSH_DEVICE_ID_LEN: usize = 128;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(list_push_devices))
        .route("/{id}", delete(revoke_push_device))
}

fn parse_current_endpoint_hash(headers: &HeaderMap) -> Option<String> {
    let raw = headers
        .get(CURRENT_PUSH_ENDPOINT_HASH_HEADER)
        .and_then(|v| v.to_str().ok())?
        .trim();
    if raw.len() != 64 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some(raw.to_ascii_lowercase())
}

fn summaries_from_stored_with_current(
    rows: &[StoredWebPushSubscription],
    current_endpoint_hash: Option<&str>,
) -> Vec<PushDeviceSummary> {
    rows.iter()
        .map(|row| {
            let is_current = current_endpoint_hash.is_some_and(|hash| {
                row.endpoint_hash.len() == hash.len()
                    && bool::from(row.endpoint_hash.as_bytes().ct_eq(hash.as_bytes()))
            });
            PushDeviceSummary {
                id: row.id.clone(),
                device_label: derive_device_label(row.user_agent.as_deref()),
                created_at: row.created_at.clone(),
                last_used_at: row.last_used_at.clone(),
                is_current,
            }
        })
        .collect()
}

pub fn summaries_from_stored(rows: &[StoredWebPushSubscription]) -> Vec<PushDeviceSummary> {
    summaries_from_stored_with_current(rows, None)
}

async fn list_push_devices(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let current_hash = parse_current_endpoint_hash(&headers);
    let db = state.db.clone();
    let user_id = auth.session.user.id.clone();
    let subs = tokio::task::spawn_blocking(move || db.list_web_push_subscriptions(&user_id))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let mut devices = summaries_from_stored_with_current(&subs, current_hash.as_deref());
    // Keep the current device first while preserving newest-first database order for all others.
    devices.sort_by_key(|device| !device.is_current);

    let mut resp = (
        StatusCode::OK,
        Json(PushDevicesResponse {
            enabled: state.web_push.is_some(),
            devices,
        }),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn revoke_push_device(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    if let Err(retry_secs) = state
        .push_sub_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many push device changes. Wait {retry_secs}s and try again."
        )));
    }

    let id = id.trim().to_string();
    if id.is_empty() || id.len() > MAX_PUSH_DEVICE_ID_LEN {
        return Err(ApiError::NotFound("Push device not found.".into()));
    }

    let db = state.db.clone();
    let user_id = auth.session.user.id.clone();
    let target_id = id.clone();
    let remaining_count = tokio::task::spawn_blocking(move || -> ApiResult<usize> {
        let subs = db.list_web_push_subscriptions(&user_id)?;
        let sub = subs
            .into_iter()
            .find(|row| row.id == target_id)
            .ok_or_else(|| ApiError::NotFound("Push device not found.".into()))?;
        db.delete_web_push_subscription_for_user(&user_id, &sub.endpoint_hash)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let mut resp = (
        StatusCode::OK,
        Json(RevokePushDeviceResponse {
            ok: true,
            revoked_id: id,
            remaining_count,
        }),
    )
        .into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_sub(id: &str, endpoint_hash: &str, ua: Option<&str>) -> StoredWebPushSubscription {
        StoredWebPushSubscription {
            id: id.to_string(),
            user_id: "user-1".to_string(),
            endpoint_hash: endpoint_hash.to_string(),
            endpoint_enc: b"enc-endpoint".to_vec(),
            p256dh_enc: b"enc-p256dh".to_vec(),
            auth_enc: b"enc-auth".to_vec(),
            user_agent: ua.map(ToString::to_string),
            created_at: "2026-01-01T12:00:00Z".to_string(),
            last_used_at: Some("2026-01-02T12:00:00Z".to_string()),
        }
    }

    #[test]
    fn parse_current_endpoint_hash_validates_sha256_hex() {
        let mut headers = HeaderMap::new();
        assert_eq!(parse_current_endpoint_hash(&headers), None);

        headers.insert(
            CURRENT_PUSH_ENDPOINT_HASH_HEADER,
            HeaderValue::from_static("too-short"),
        );
        assert_eq!(parse_current_endpoint_hash(&headers), None);

        let non_hex = "z".repeat(64);
        headers.insert(
            CURRENT_PUSH_ENDPOINT_HASH_HEADER,
            HeaderValue::from_str(&non_hex).unwrap(),
        );
        assert_eq!(parse_current_endpoint_hash(&headers), None);

        let upper_hex = "AB".repeat(32);
        headers.insert(
            CURRENT_PUSH_ENDPOINT_HASH_HEADER,
            HeaderValue::from_str(&upper_hex).unwrap(),
        );
        assert_eq!(parse_current_endpoint_hash(&headers), Some("ab".repeat(32)));
    }

    #[test]
    fn summaries_from_stored_sanitizes_and_marks_current() {
        let h1 = "a".repeat(64);
        let h2 = "b".repeat(64);
        let rows = vec![
            sample_sub(
                "dev-1",
                &h1,
                Some("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 Version/18.0 Mobile/15E148 Safari/604.1"),
            ),
            sample_sub("dev-2", &h2, None),
        ];

        let without_current = summaries_from_stored(&rows);
        assert_eq!(without_current.len(), 2);
        assert_eq!(without_current[0].device_label, "Safari on iPhone");
        assert!(!without_current[0].is_current);
        assert_eq!(without_current[1].device_label, "Web browser");
        assert!(!without_current[1].is_current);

        let with_current = summaries_from_stored_with_current(&rows, Some(&h2));
        assert!(!with_current[0].is_current);
        assert!(with_current[1].is_current);
    }
}
