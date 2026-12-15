use std::sync::Arc;

use axum::{
    extract::{Path, Query, State},
    http::HeaderMap,
    routing::{delete, get, put},
    Json, Router,
};
use mchub_models::{
    is_safe_device_id, is_valid_draft_scope, DeleteDraftQuery, SyncSnapshotResponse, SyncedDraft,
    UpdateWorkspaceStateRequest, UpsertDraftRequest, UserWorkspaceState, WsServerEvent,
    MAX_DEVICE_LABEL_CHARS, MAX_DRAFT_JSON_CHARS,
};

use crate::{
    auth::{self, AuthUser},
    error::{ApiError, ApiResult},
    state::AppState,
};

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(get_sync_snapshot))
        .route("/state", put(update_workspace_state))
        .route("/drafts", put(upsert_draft))
        .route("/drafts/{scope}", delete(delete_draft))
}

async fn get_sync_snapshot(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<Json<SyncSnapshotResponse>> {
    let db = state.db.clone();
    let chat = state.chat.clone();
    let uid = auth.session.user.id;
    let (workspace_state, drafts, devices) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let workspace_state = db.get_workspace_state(&uid)?;
            let drafts = db.list_user_drafts(&uid)?;
            let devices = chat.merged_devices(&db, &uid)?;
            Ok((workspace_state, drafts, devices))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(SyncSnapshotResponse {
        state: workspace_state,
        drafts,
        devices,
    }))
}

async fn update_workspace_state(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Json(mut req): Json<UpdateWorkspaceStateRequest>,
) -> ApiResult<Json<UserWorkspaceState>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let device_id = req.device_id.trim();
    if !is_safe_device_id(device_id) {
        return Err(ApiError::BadRequest(
            "Invalid device_id in workspace state update.".to_string(),
        ));
    }
    if let Some(prefs) = req.player_prefs {
        req.player_prefs = Some(prefs.sanitized());
    }

    let db = state.db.clone();
    let chat = state.chat.clone();
    let uid_for_db = auth.session.user.id.clone();
    let update_live_activity = req.last_path.is_some() || req.last_activity_summary.is_some();
    let client_seq = req.client_seq;
    let (updated, devices) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let outcome = db.update_workspace_state_tracked(&uid_for_db, &req)?;
        let updated = outcome.state;
        if update_live_activity {
            chat.update_live_device_by_id(
                &uid_for_db,
                &updated.last_device_id,
                &updated.last_device_label,
                req.form_factor,
                &updated.last_path,
                &updated.last_activity_summary,
                &updated.updated_at,
            );
        }
        // Skip the device-list fan-out when nothing other devices can see changed.
        let devices = outcome
            .device_presence_changed
            .then(|| chat.merged_devices(&db, &uid_for_db).ok())
            .flatten();
        Ok((updated, devices))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let uid = &auth.session.user.id;
    state.chat.send_to_user(
        uid,
        WsServerEvent::WorkspaceStateSynced {
            state: updated.clone(),
            origin_device_id: updated.last_device_id.clone(),
            origin_device_label: updated.last_device_label.clone(),
            origin_client_seq: client_seq,
        },
    );

    if let Some(devices) = devices {
        state
            .chat
            .send_to_user(uid, WsServerEvent::DevicesUpdated { devices });
    }

    Ok(Json(updated))
}

async fn upsert_draft(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Json(req): Json<UpsertDraftRequest>,
) -> ApiResult<Json<SyncedDraft>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    if !is_valid_draft_scope(req.scope.trim()) {
        return Err(ApiError::BadRequest("Invalid draft scope.".to_string()));
    }
    if !is_safe_device_id(req.device_id.trim()) {
        return Err(ApiError::BadRequest("Invalid device_id.".to_string()));
    }
    if req.payload_json.chars().count() > MAX_DRAFT_JSON_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Draft payload exceeds {MAX_DRAFT_JSON_CHARS} characters."
        )));
    }

    let db = state.db.clone();
    let uid_for_db = auth.session.user.id.clone();
    let draft = tokio::task::spawn_blocking(move || db.upsert_user_draft(&uid_for_db, &req))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.send_to_user(
        &auth.session.user.id,
        WsServerEvent::DraftSynced {
            draft: draft.clone(),
        },
    );

    Ok(Json(draft))
}

async fn delete_draft(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(scope): Path<String>,
    Query(query): Query<DeleteDraftQuery>,
) -> ApiResult<Json<serde_json::Value>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let scope = scope.trim().to_string();
    if !is_valid_draft_scope(&scope) {
        return Err(ApiError::BadRequest("Invalid draft scope.".to_string()));
    }

    let origin_device_id = match query
        .device_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => {
            if !is_safe_device_id(id) {
                return Err(ApiError::BadRequest("Invalid device_id.".to_string()));
            }
            id.to_string()
        }
        None => String::new(),
    };

    let origin_device_label = match query
        .device_label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(label) => label.chars().take(MAX_DEVICE_LABEL_CHARS).collect(),
        None => "Browser".to_string(),
    };

    let db = state.db.clone();
    let uid_for_db = auth.session.user.id.clone();
    let scope_for_db = scope.clone();
    let revision =
        tokio::task::spawn_blocking(move || db.delete_user_draft(&uid_for_db, &scope_for_db))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.send_to_user(
        &auth.session.user.id,
        WsServerEvent::DraftCleared {
            scope: scope.clone(),
            origin_device_id,
            origin_device_label,
            revision,
        },
    );

    Ok(Json(serde_json::json!({
        "ok": true,
        "scope": scope,
        "revision": revision,
    })))
}
