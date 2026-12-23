use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::Utc;
use mchub_models::{AccountExportEnvelope, DeleteAccountDataRequest, DeleteAccountDataResponse};

use crate::{
    auth::{self, AuthUser, SESSION_COOKIE_NAME},
    error::{ApiError, ApiResult},
    state::AppState,
};

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/export", get(export_account_data))
        .route("/delete", post(delete_account_data))
}

fn sanitize_export_filename_username(raw: &str) -> String {
    let mut out = String::new();
    let mut last_dash = false;
    for ch in raw.trim().chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
            last_dash = false;
        } else if (ch == '-' || ch.is_whitespace() || ch == '.') && !out.is_empty() && !last_dash {
            out.push('-');
            last_dash = true;
        }
        if out.len() >= 48 {
            break;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "member".to_string()
    } else {
        trimmed.to_string()
    }
}

async fn export_account_data(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    if let Err(retry_secs) = state
        .account_export_limiter
        .check_and_record(&auth.session.user.id)
    {
        return Err(ApiError::TooManyRequests(format!(
            "You can download your data up to 3 times per hour. Wait {retry_secs}s and try again."
        )));
    }

    let db = state.db.clone();
    let user_id = auth.session.user.id.clone();
    let current_hash = auth.session.token_hash.clone();
    let export =
        tokio::task::spawn_blocking(move || -> ApiResult<Option<AccountExportEnvelope>> {
            let Some(base) = db.export_user_data(&user_id, &current_hash)? else {
                return Ok(None);
            };
            let push_subs = db.list_web_push_subscriptions(&user_id)?;
            let web_push_devices = crate::push_devices::summaries_from_stored(&push_subs);
            Ok(Some(AccountExportEnvelope {
                base,
                web_push_devices,
            }))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Account not found.".into()))?;

    let body = serde_json::to_vec_pretty(&export)
        .map_err(|e| ApiError::Internal(format!("Failed to serialize account export: {e}")))?;

    let safe_user = sanitize_export_filename_username(&auth.session.user.username);
    let date_str = Utc::now().format("%Y-%m-%d");
    let filename = format!("mchub-export-{safe_user}-{date_str}.json");
    let disposition = format!("attachment; filename=\"{filename}\"");

    let mut resp = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .header(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_str(&disposition).map_err(|e| {
                ApiError::Internal(format!("Invalid export Content-Disposition header: {e}"))
            })?,
        )
        .header(header::CACHE_CONTROL, "no-store")
        .body(axum::body::Body::from(body))
        .map_err(|e| ApiError::Internal(format!("Failed to build export response: {e}")))?;
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

async fn delete_account_data(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    Json(req): Json<DeleteAccountDataRequest>,
) -> ApiResult<Response> {
    let peer = remote.0;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, peer)?;
    crate::jellyfin::revalidate_session(&state, &mut auth, false).await?;

    let ip = auth::client_ip_key(&state.config, &headers, peer);
    if let Err(retry_secs) = state
        .account_delete_limiter
        .check_and_record(&ip, &auth.session.user.username)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many account deletion attempts. Please wait {retry_secs}s and try again."
        )));
    }

    let typed_username = req.confirm_username.trim();
    if typed_username.is_empty()
        || !typed_username.eq_ignore_ascii_case(&auth.session.user.username)
    {
        return Err(ApiError::BadRequest(
            "Typed username does not match your account.".into(),
        ));
    }

    if req.password.is_empty() || req.password.len() > 512 {
        return Err(ApiError::BadRequest("Password is required.".into()));
    }

    // Re-verify password directly against Jellyfin (or demo credentials in demo mode).
    let verified =
        match crate::jellyfin::authenticate(&state, &auth.session.user.username, &req.password)
            .await
        {
            Ok(v) => v,
            Err(ApiError::Unauthorized(_)) => {
                return Err(ApiError::Unauthorized(
                    "Incorrect password. Check your media account password and try again.".into(),
                ));
            }
            Err(other) => return Err(other),
        };

    if verified.user_id != auth.session.user.id {
        crate::player::spawn_teardown_then_logout(
            &state,
            Vec::new(),
            vec![crate::player::DeferredJfLogout {
                token: verified.access_token,
                device_id: verified.device_id,
            }],
        );
        return Err(ApiError::Forbidden(
            "Verified credentials do not match the signed-in account.".into(),
        ));
    }

    // Best-effort logout of the temporary verification token we just minted.
    let mut logouts = vec![crate::player::DeferredJfLogout {
        token: verified.access_token,
        device_id: verified.device_id,
    }];

    let user_id = auth.session.user.id.clone();
    let st = Arc::clone(&state);
    let user_id_for_db = user_id.clone();
    let deleted = tokio::task::spawn_blocking(move || {
        let deleted = st.db.delete_user_mchub_data(&user_id_for_db);
        // In here so it also happens when the request is dropped halfway.
        st.tube.for_you.forget(&user_id_for_db);
        deleted
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    // Invalidate caches and close every WebSocket for this user immediately (code 4001).
    let mut handles = state.player.drain_user(&user_id);
    let mut seerr_logouts = Vec::new();
    for row in deleted.sessions {
        state.session_validation_cache.invalidate(&row.token_hash);
        state.session_last_seen_throttle.invalidate(&row.token_hash);
        state.requests.invalidate_session(&row.token_hash);
        if state.config.jellyseerr_url.is_some() {
            if let Some(cookies) = row
                .seerr_cookies_enc
                .as_deref()
                .and_then(|enc| state.crypto.decrypt_str(enc).ok())
                .filter(|s| !s.trim().is_empty())
            {
                seerr_logouts.push(cookies);
            }
        }
        state.chat.disconnect_session(&user_id, &row.token_hash);
        handles.extend(state.player.drain_session(&row.token_hash));
        if let Ok(jf_token) = state.crypto.decrypt_str(&row.jf_token_enc) {
            logouts.push(crate::player::DeferredJfLogout {
                token: jf_token,
                device_id: row.jf_device_id,
            });
        }
    }
    if !seerr_logouts.is_empty() {
        let state_clone = Arc::clone(&state);
        tokio::spawn(async move {
            for cookies in seerr_logouts {
                crate::requests::client::logout_best_effort(&state_clone, &cookies).await;
            }
        });
    }
    state.tube.auth_cache.evict_user(&user_id);
    state.chat.disconnect_user_sessions(&user_id);
    state.syncplay.disconnect_user(&user_id);
    state
        .tube
        .leave_all_parties_and_broadcast(&state.chat, &user_id);
    state.media_home_cache.invalidate_user(&user_id);

    if deleted.anonymized_chat_count
        + deleted.anonymized_comment_count
        + deleted.anonymized_issue_count
        > 0
    {
        state
            .chat
            .broadcast(mchub_models::WsServerEvent::UserContentAnonymized {
                user_id,
                former_member: deleted.former_member,
                removed_body: crate::db::MESSAGE_REMOVED_BODY.to_string(),
                resolved_issue_ids: deleted.resolved_issue_ids,
            });
    }

    // Stop player handles strictly before notifying Jellyfin to release McHub's device tokens
    // without blocking the HTTP response (Jellyfin account itself is untouched).
    crate::player::spawn_teardown_then_logout(&state, handles, logouts);

    let secure_attr = if auth::request_is_secure_for_peer(&state.config, &headers, peer) {
        "; Secure"
    } else {
        ""
    };
    let clear_cookie =
        format!("{SESSION_COOKIE_NAME}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure_attr}");

    let mut resp = (StatusCode::OK, Json(DeleteAccountDataResponse { ok: true })).into_response();
    resp.headers_mut().insert(
        header::SET_COOKIE,
        HeaderValue::from_str(&clear_cookie)
            .map_err(|e| ApiError::Internal(format!("Invalid clear cookie header: {e}")))?,
    );
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}
