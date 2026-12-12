use std::collections::HashSet;
use std::sync::Arc;

use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::Response,
    routing::{get, post},
    Json, Router,
};
use mchub_models::{
    derive_issue_summary, extract_mentions, is_safe_media_id, CreateIssueCommentRequest,
    CreateIssueRequest, DuplicateCheckResponse, IssueComment, IssueDetailResponse,
    IssueListResponse, IssueSeverity, IssueStatus, IssueSummary, MediaKind, MergeIssueRequest,
    MergeIssueResponse, NotificationKind, Platform, PlaybackContextResponse, PlaybackSuggestion,
    RefreshMetadataResponse, ScreenshotUploadResponse, UpdateIssueRequest, VoteResponse,
    WsServerEvent, DEFAULT_ISSUE_PAGE_LIMIT, MAX_ADMIN_NOTE_CHARS, MAX_COMMENT_BODY_CHARS,
    MAX_ISSUE_DESCRIPTION_CHARS, MAX_ISSUE_PAGE_LIMIT, MAX_ISSUE_SUMMARY_CHARS,
    MAX_MEDIA_DETAIL_CHARS, MAX_MEDIA_TITLE_CHARS, MAX_PLATFORM_DETAIL_CHARS, MAX_SCREENSHOT_BYTES,
    MAX_SEARCH_QUERY_CHARS, MAX_SYMPTOM_CHARS,
};
use serde::Deserialize;

use crate::{
    attachments,
    auth::{self, AuthUser},
    db::IssueFilter,
    error::{ApiError, ApiResult},
    jellyfin,
    state::AppState,
    webhooks::{self, AlertEvent},
};

#[derive(Debug, Deserialize)]
struct ListIssuesQuery {
    status: Option<String>,
    media_kind: Option<String>,
    platform: Option<String>,
    severity: Option<String>,
    q: Option<String>,
    #[serde(default)]
    mine: bool,
    sort: Option<String>,
    limit: Option<i64>,
    offset: Option<i64>,
}

#[derive(Debug, Deserialize)]
struct DuplicateQuery {
    item_id: Option<String>,
    title: Option<String>,
    kind: Option<String>,
}

fn issue_for_broadcast(mut issue: IssueSummary) -> IssueSummary {
    issue.viewer_voted = false;
    issue
}

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(list_issues).post(create_issue))
        .route("/playback-context", get(playback_context))
        .route("/duplicates", get(check_duplicates))
        .route(
            "/{id}",
            get(get_issue).patch(update_issue).delete(delete_issue),
        )
        .route("/{id}/vote", post(vote_issue))
        .route("/{id}/comments", post(create_comment))
        .route("/{id}/merge", post(merge_issue))
        .route("/{id}/unmerge", post(unmerge_issue))
        .route("/{id}/refresh-metadata", post(refresh_metadata))
}

async fn list_issues(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(params): Query<ListIssuesQuery>,
) -> ApiResult<Json<IssueListResponse>> {
    let status = parse_optional_enum(params.status.as_deref(), IssueStatus::parse, "status")?;
    let media_kind =
        parse_optional_enum(params.media_kind.as_deref(), MediaKind::parse, "media_kind")?;
    let platform = parse_optional_enum(params.platform.as_deref(), Platform::parse, "platform")?;
    let severity =
        parse_optional_enum(params.severity.as_deref(), IssueSeverity::parse, "severity")?;

    let query = match params.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        Some(q) => {
            if let Err(retry_secs) = state.search_limiter.check_and_record(&auth.session.user.id) {
                return Err(ApiError::TooManyRequests(format!(
                    "Too many search requests. Wait {retry_secs}s and try again."
                )));
            }
            if q.chars().count() > MAX_SEARCH_QUERY_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Search query exceeds {MAX_SEARCH_QUERY_CHARS} characters."
                )));
            }
            Some(q.to_string())
        }
        None => None,
    };

    let sort = match params
        .sort
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        None | Some("newest") => "newest".to_string(),
        Some("votes") => "votes".to_string(),
        Some("updated") => "updated".to_string(),
        Some(other) => {
            return Err(ApiError::BadRequest(format!(
                "Invalid sort '{other}'. Expected 'newest', 'votes', or 'updated'."
            )));
        }
    };

    let limit = params
        .limit
        .unwrap_or(DEFAULT_ISSUE_PAGE_LIMIT)
        .clamp(1, MAX_ISSUE_PAGE_LIMIT);
    let offset = params.offset.unwrap_or(0).max(0);

    let filter = IssueFilter {
        status,
        media_kind,
        platform,
        severity,
        query,
        reporter_id: if params.mine {
            Some(auth.session.user.id.clone())
        } else {
            None
        },
        sort,
        limit,
        offset,
    };

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let (counts, issues, total_matching, has_more) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let counts = db.issue_counts()?;
            let (issues, total_matching, has_more) = db.list_issues(&filter, &uid)?;
            Ok((counts, issues, total_matching, has_more))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(IssueListResponse {
        counts,
        issues,
        total_matching,
        has_more,
    }))
}

fn parse_optional_enum<T, F>(raw: Option<&str>, parser: F, field: &str) -> ApiResult<Option<T>>
where
    F: Fn(&str) -> Option<T>,
{
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    parser(trimmed)
        .map(Some)
        .ok_or_else(|| ApiError::BadRequest(format!("Invalid {field} filter '{trimmed}'.")))
}

async fn create_issue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Json(req): Json<CreateIssueRequest>,
) -> ApiResult<(StatusCode, Json<IssueSummary>)> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::moderation::ensure_not_muted(&state, &auth.session.user).await?;

    if !auth.session.user.is_admin {
        if let Err(wait_secs) = state.issue_limiter.check_and_record(&auth.session.user.id) {
            return Err(ApiError::TooManyRequests(format!(
                "You've opened several issues recently — please wait {wait_secs}s before submitting another."
            )));
        }
    }

    let media_title = require_trimmed(&req.media_title, MAX_MEDIA_TITLE_CHARS, "media_title")?;
    let symptom = optional_trimmed(req.symptom.as_deref(), MAX_SYMPTOM_CHARS, "symptom")?;
    let has_specific_symptom = symptom
        .as_deref()
        .is_some_and(|s| !s.eq_ignore_ascii_case("other"));
    let description = if has_specific_symptom {
        optional_trimmed(
            Some(req.description.as_str()),
            MAX_ISSUE_DESCRIPTION_CHARS,
            "description",
        )?
        .unwrap_or_default()
    } else {
        require_trimmed(&req.description, MAX_ISSUE_DESCRIPTION_CHARS, "description")?
    };

    let media_item_id = match req
        .media_item_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(id) => {
            if !is_safe_media_id(id) {
                return Err(ApiError::BadRequest(
                    "media_item_id contains invalid characters.".to_string(),
                ));
            }
            Some(id.to_string())
        }
        None => None,
    };

    let media_detail = optional_trimmed(
        req.media_detail.as_deref(),
        MAX_MEDIA_DETAIL_CHARS,
        "media_detail",
    )?;
    let platform_details = optional_trimmed(
        req.platform_details.as_deref(),
        MAX_PLATFORM_DETAIL_CHARS,
        "platform_details",
    )?;
    let explicit_summary =
        optional_trimmed(req.summary.as_deref(), MAX_ISSUE_SUMMARY_CHARS, "summary")?;

    let summary = explicit_summary
        .unwrap_or_else(|| derive_issue_summary(&media_title, symptom.as_deref(), req.platform));

    let snapshot = req
        .snapshot_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .and_then(|tok| {
            state
                .snapshot_cache
                .take_for_user(tok, &auth.session.user.id)
        });

    let normalized = CreateIssueRequest {
        platform: req.platform,
        platform_details,
        media_kind: req.media_kind,
        media_item_id,
        media_title,
        media_detail,
        symptom,
        summary: Some(summary.clone()),
        description,
        severity: req.severity,
        snapshot_token: None,
    };

    let state_for_db = Arc::clone(&state);
    let uid = auth.session.user.id;
    let (issue, counts, kick_outbox) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let issue = state_for_db.db.create_issue_with_snapshot(
            &uid,
            &normalized,
            &summary,
            snapshot.as_ref(),
        )?;
        let counts = state_for_db.db.issue_counts()?;
        let alert = if issue.severity == IssueSeverity::Outage {
            if state_for_db.db.claim_outage_alert(&issue.id)? {
                Some(AlertEvent::OutageIssue(issue.clone()))
            } else {
                None
            }
        } else {
            Some(AlertEvent::NewIssue(issue.clone()))
        };
        let kick_outbox = if let Some(ref alert_event) = alert {
            match webhooks::enqueue_event_sync(&state_for_db, alert_event) {
                Ok(rows) => !rows.is_empty(),
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        kind = alert_event.kind_str(),
                        "Failed to enqueue alert into outbox"
                    );
                    false
                }
            }
        } else {
            false
        };
        Ok((issue, counts, kick_outbox))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::IssueCreated {
        issue: issue_for_broadcast(issue.clone()),
        counts,
    });

    if kick_outbox {
        webhooks::kick_outbox_worker(Arc::clone(&state));
    }

    Ok((StatusCode::CREATED, Json(issue)))
}

async fn playback_context(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
) -> ApiResult<Json<PlaybackContextResponse>> {
    let snap = match state.player.latest_snapshot_for_user(&auth.session.user.id) {
        Some(native_snap) => native_snap,
        None => match jellyfin::fetch_user_playback_snapshot(&state, &auth).await {
            Some(jf_snap) => jf_snap,
            None => return Ok(Json(PlaybackContextResponse { suggestion: None })),
        },
    };

    let device_parts: Vec<&str> = [snap.client_name.as_deref(), snap.device_name.as_deref()]
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    let device_label = if device_parts.is_empty() {
        snap.suggested_platform.label().to_string()
    } else {
        device_parts.join(" · ")
    };

    let suggestion = PlaybackSuggestion {
        media_kind: snap.media_kind,
        media_item_id: snap.media_item_id.clone(),
        media_title: snap.media_title.clone(),
        media_detail: snap.media_detail.clone(),
        device_label,
        platform: snap.suggested_platform,
        position_label: snap.position_label.clone(),
        is_active_now: !snap.is_paused,
        captured_at: snap.captured_at.clone(),
        snapshot_token: state.snapshot_cache.insert(&auth.session.user.id, snap),
    };

    Ok(Json(PlaybackContextResponse {
        suggestion: Some(suggestion),
    }))
}

async fn check_duplicates(
    State(state): State<Arc<AppState>>,
    auth: AuthUser,
    Query(query): Query<DuplicateQuery>,
) -> ApiResult<Json<DuplicateCheckResponse>> {
    let kind = parse_optional_enum(query.kind.as_deref(), MediaKind::parse, "kind")?;
    let item_id = query.item_id;
    let title = query.title.unwrap_or_default().trim().to_string();
    let db = state.db.clone();
    let uid = auth.session.user.id;
    let matches = tokio::task::spawn_blocking(move || {
        db.find_duplicate_issues(item_id.as_deref(), &title, kind, &uid)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(DuplicateCheckResponse { matches }))
}

async fn get_issue(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<IssueDetailResponse>> {
    if auth.session.user.is_admin {
        jellyfin::revalidate_session(&state, &mut auth, false).await?;
    }
    let is_admin = auth.session.user.is_admin;
    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let id_c = id.clone();
    let (issue, comments, playback_snapshot, merged_into_summary) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let issue = db
                .get_issue(&id_c, &uid)?
                .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;
            let comments = db.list_issue_comments(&id_c)?;
            let playback_snapshot = if is_admin && issue.has_playback_snapshot {
                db.get_issue_playback_snapshot(&id_c)?
            } else {
                None
            };
            let merged_into_summary = match issue.merged_into_id.as_deref() {
                Some(tid) => db.get_issue_summary_title(tid)?,
                None => None,
            };
            Ok((issue, comments, playback_snapshot, merged_into_summary))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let jellyfin_admin_url = if is_admin {
        issue
            .media_item_id
            .as_deref()
            .filter(|mid| is_safe_media_id(mid))
            .and_then(|mid| {
                state.config.effective_jellyfin_public_url().map(|base| {
                    format!(
                        "{}/web/index.html#!/details?id={mid}",
                        base.trim_end_matches('/')
                    )
                })
            })
    } else {
        None
    };

    let can_refresh_metadata = is_admin && issue.media_item_id.is_some();

    Ok(Json(IssueDetailResponse {
        issue,
        comments,
        playback_snapshot,
        jellyfin_admin_url,
        can_refresh_metadata,
        merged_into_summary,
    }))
}

async fn update_issue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
    Json(req): Json<UpdateIssueRequest>,
) -> ApiResult<Json<IssueSummary>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let id_c = id.clone();
    let uid = auth.session.user.id.clone();
    let existing = tokio::task::spawn_blocking(move || db.get_issue(&id_c, &uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;

    if auth.session.user.is_admin {
        jellyfin::revalidate_session(&state, &mut auth, false).await?;
    }
    let is_admin = auth.session.user.is_admin;
    let is_reporter = existing.reporter.id == auth.session.user.id;

    if !is_admin && !is_reporter {
        return Err(ApiError::Forbidden(
            "You do not have permission to update this issue.".to_string(),
        ));
    }

    if let Some(target_id) = existing.merged_into_id {
        let db = state.db.clone();
        let conflict = tokio::task::spawn_blocking(move || {
            db.merged_target_conflict(&target_id, "change status or details")
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
        return Err(conflict);
    }

    if !is_admin {
        if req.admin_note.is_some() {
            return Err(ApiError::Forbidden(
                "Only administrators can set an admin note.".to_string(),
            ));
        }
        if let Some(new_sev) = req.severity {
            if new_sev != existing.severity {
                if existing.status != IssueStatus::Open {
                    return Err(ApiError::Forbidden(
                        "Severity can only be changed while the issue is open.".to_string(),
                    ));
                }
                if let Err(wait_secs) = state
                    .issue_severity_limiter
                    .check_and_record(&auth.session.user.id)
                {
                    return Err(ApiError::TooManyRequests(format!(
                        "Too many severity changes — please wait {wait_secs}s before updating severity again."
                    )));
                }
            }
        }
        if let Some(new_status) = req.status {
            if new_status != existing.status {
                let allowed = matches!(
                    existing.status,
                    IssueStatus::Open | IssueStatus::Investigating
                ) && new_status == IssueStatus::Resolved;
                if !allowed {
                    return Err(ApiError::Forbidden(
                        "You can only mark your own open or investigating issue as resolved."
                            .to_string(),
                    ));
                }
            }
        }
    }

    let admin_note_owned: Option<Option<String>> = match req.admin_note {
        None => None,
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Some(None)
            } else {
                if trimmed.chars().count() > MAX_ADMIN_NOTE_CHARS {
                    return Err(ApiError::BadRequest(format!(
                        "Admin note exceeds {MAX_ADMIN_NOTE_CHARS} characters."
                    )));
                }
                Some(Some(trimmed.to_string()))
            }
        }
    };

    let status_changed = req.status.filter(|&s| s != existing.status);
    let note_changed = match &admin_note_owned {
        Some(Some(new_note)) => existing.admin_note.as_deref() != Some(new_note.as_str()),
        Some(None) => existing.admin_note.is_some(),
        None => false,
    };

    let status_note_body = match (status_changed, note_changed, &admin_note_owned) {
        (Some(new_status), true, Some(Some(note))) => Some(format!(
            "Status changed from {} to {} — {}",
            existing.status.label(),
            new_status.label(),
            note
        )),
        (Some(new_status), _, _) => Some(format!(
            "Status changed from {} to {}",
            existing.status.label(),
            new_status.label()
        )),
        (None, true, Some(Some(note))) => Some(format!("Admin note updated: {note}")),
        (None, true, Some(None)) => Some("Admin note cleared".to_string()),
        _ => None,
    };

    let state_for_db = Arc::clone(&state);
    let actor = auth.session.user;
    let req_status = req.status;
    let req_severity = req.severity;
    let prev_severity = existing.severity;
    let (updated, status_note_comment, counts, dispatch_outage) =
        tokio::task::spawn_blocking(move || -> ApiResult<Option<_>> {
            let admin_note_ref: Option<Option<&str>> =
                admin_note_owned.as_ref().map(|inner| inner.as_deref());
            let Some((updated, status_note_comment)) = state_for_db.db.update_issue(
                &id,
                &actor.id,
                &actor.display_name,
                req_status,
                req_severity,
                admin_note_ref,
                status_note_body.as_deref(),
            )?
            else {
                return Ok(None);
            };

            if status_changed.is_some() || note_changed {
                let title = if let Some(new_status) = status_changed {
                    format!("{} moved to {}", updated.media_title, new_status.label())
                } else {
                    format!("Update on {}", updated.media_title)
                };
                let note = status_note_body.as_deref().unwrap_or(&updated.summary);
                let link = format!("/issues?id={}", updated.id);
                for uid in state_for_db.db.issue_watcher_ids(&id)? {
                    if uid != actor.id {
                        crate::notifications::notify_user(
                            &state_for_db,
                            &uid,
                            NotificationKind::IssueStatus,
                            &title,
                            note,
                            &link,
                            Some(&actor.id),
                        );
                    }
                }
            }

            if is_admin {
                let _ = state_for_db.db.record_audit(
                    Some(&actor),
                    "issue_updated",
                    "issue",
                    &updated.id,
                    &format!(
                        "Updated [{}] -> {} ({})",
                        updated.summary,
                        updated.status.label(),
                        updated.severity.label()
                    ),
                    None,
                );
            }

            let kick_outbox = if updated.severity == IssueSeverity::Outage
                && prev_severity != IssueSeverity::Outage
                && state_for_db.db.claim_outage_alert(&updated.id)?
            {
                let event = AlertEvent::OutageIssue(updated.clone());
                match webhooks::enqueue_event_sync(&state_for_db, &event) {
                    Ok(rows) => !rows.is_empty(),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            kind = event.kind_str(),
                            "Failed to enqueue outage alert into outbox"
                        );
                        false
                    }
                }
            } else {
                false
            };
            let counts = state_for_db.db.issue_counts()?;
            Ok(Some((updated, status_note_comment, counts, kick_outbox)))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;

    if dispatch_outage {
        webhooks::kick_outbox_worker(Arc::clone(&state));
    }

    state.chat.broadcast(WsServerEvent::IssueUpdated {
        issue: issue_for_broadcast(updated.clone()),
        counts,
    });

    if let Some(comment) = status_note_comment {
        state.chat.broadcast(WsServerEvent::IssueCommentCreated {
            issue_id: updated.id.clone(),
            comment,
            comment_count: updated.comment_count,
        });
    }

    Ok(Json(updated))
}

async fn delete_issue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let id_c = id.clone();
    let uid = auth.session.user.id.clone();
    let existing = tokio::task::spawn_blocking(move || db.get_issue(&id_c, &uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;

    let is_reporter_open =
        existing.reporter.id == auth.session.user.id && existing.status == IssueStatus::Open;
    if !is_reporter_open {
        crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    }

    let db = state.db.clone();
    let cfg = state.config.clone();
    let actor = auth.session.user.clone();
    let id_c = id.clone();
    let (reopened_issues, counts) =
        tokio::task::spawn_blocking(move || -> ApiResult<Option<(Vec<IssueSummary>, _)>> {
            let Some(res) = db.delete_issue_with_cleanup(&id_c, Some(&actor))? else {
                return Ok(None);
            };
            if let Some(ref rel_path) = res.screenshot_path {
                attachments::delete_issue_screenshot_file(&cfg, rel_path);
            }
            let mut reopened = Vec::with_capacity(res.reopened_source_ids.len());
            for src_id in &res.reopened_source_ids {
                if let Some(issue) = db.get_issue(src_id, &actor.id)? {
                    reopened.push(issue);
                }
            }
            let counts = db.issue_counts()?;
            Ok(Some((reopened, counts)))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;

    state.chat.broadcast(WsServerEvent::IssueDeleted {
        id: existing.id.clone(),
        counts: counts.clone(),
    });
    for reopened in reopened_issues {
        state.chat.broadcast(WsServerEvent::IssueUpdated {
            issue: issue_for_broadcast(reopened),
            counts: counts.clone(),
        });
    }

    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn vote_issue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<VoteResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let threshold = state.config.alert_vote_threshold;
    let has_channels = !state.config.configured_alert_channels().is_empty();
    let state_for_db = Arc::clone(&state);
    let uid = auth.session.user.id.clone();
    let (target_id, vote, counts, kick_outbox) =
        tokio::task::spawn_blocking(move || -> ApiResult<Option<_>> {
            let Some(target_id) = state_for_db.db.resolve_canonical_issue_id(&id)? else {
                return Ok(None);
            };
            let vote = state_for_db.db.toggle_issue_vote(&target_id, &uid)?;
            let counts = state_for_db.db.issue_counts()?;
            let kick_outbox = if vote.viewer_voted
                && vote.vote_count >= threshold
                && state_for_db.db.claim_vote_threshold_alert(
                    &target_id,
                    threshold,
                    has_channels,
                )?
                && has_channels
            {
                if let Some(issue) = state_for_db.db.get_issue(&target_id, &uid).ok().flatten() {
                    let event = AlertEvent::VoteThreshold { issue, threshold };
                    match webhooks::enqueue_event_sync(&state_for_db, &event) {
                        Ok(rows) => !rows.is_empty(),
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                kind = event.kind_str(),
                                "Failed to enqueue vote threshold alert into outbox"
                            );
                            false
                        }
                    }
                } else {
                    false
                }
            } else {
                false
            };
            Ok(Some((target_id, vote, counts, kick_outbox)))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;

    state.chat.broadcast(WsServerEvent::IssueVoted {
        issue_id: target_id,
        vote_count: vote.vote_count,
        actor_id: auth.session.user.id,
        actor_voted: vote.viewer_voted,
        counts,
    });
    if kick_outbox {
        webhooks::kick_outbox_worker(Arc::clone(&state));
    }
    Ok(Json(vote))
}

pub async fn upload_screenshot(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<ScreenshotUploadResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::moderation::ensure_not_muted(&state, &auth.session.user).await?;

    let db = state.db.clone();
    let id_c = id.clone();
    let uid = auth.session.user.id.clone();
    let existing = tokio::task::spawn_blocking(move || db.get_issue(&id_c, &uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;

    if auth.session.user.is_admin {
        jellyfin::revalidate_session(&state, &mut auth, false).await?;
    }

    if !auth.session.user.is_admin && existing.reporter.id != auth.session.user.id {
        return Err(ApiError::Forbidden(
            "Only the reporter or an administrator can attach a screenshot.".to_string(),
        ));
    }

    if let Some(target_id) = existing.merged_into_id {
        let db = state.db.clone();
        let conflict = tokio::task::spawn_blocking(move || {
            db.merged_target_conflict(&target_id, "change screenshots")
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
        return Err(conflict);
    }

    if !auth.session.user.is_admin {
        if existing.status != IssueStatus::Open {
            return Err(ApiError::Forbidden(
                "Screenshots can only be updated while the issue is open.".to_string(),
            ));
        }
        if let Err(wait_secs) = state
            .screenshot_limiter
            .check_and_record(&auth.session.user.id)
        {
            return Err(ApiError::TooManyRequests(format!(
                "Too many screenshot uploads — please wait {wait_secs}s before uploading another."
            )));
        }
    }

    if body.len() > MAX_SCREENSHOT_BYTES {
        return Err(ApiError::PayloadTooLarge(format!(
            "Screenshot exceeds {} MiB limit.",
            MAX_SCREENSHOT_BYTES / (1024 * 1024)
        )));
    }

    let db = state.db.clone();
    let cfg = state.config.clone();
    let uid = auth.session.user.id.clone();
    let id_c = id.clone();
    let (issue, counts, content_type, byte_len) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let sanitized = attachments::sanitize_screenshot(&body)?;
            let stored_name = attachments::save_issue_screenshot(&cfg, &id_c, &sanitized)?;
            let previous = match db.set_issue_screenshot(
                &id_c,
                &stored_name,
                sanitized.content_type,
                sanitized.bytes.len() as i64,
            ) {
                Ok(prev) => prev,
                Err(err) => {
                    attachments::delete_issue_screenshot_file(&cfg, &stored_name);
                    return Err(err);
                }
            };
            if let Some(ref old_name) = previous {
                if old_name != &stored_name {
                    attachments::delete_issue_screenshot_file(&cfg, old_name);
                }
            }
            let issue = db
                .get_issue(&id_c, &uid)?
                .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;
            let counts = db.issue_counts()?;
            Ok((
                issue,
                counts,
                sanitized.content_type.to_string(),
                sanitized.bytes.len(),
            ))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::IssueUpdated {
        issue: issue_for_broadcast(issue.clone()),
        counts,
    });

    Ok(Json(ScreenshotUploadResponse {
        issue,
        content_type,
        bytes: byte_len,
    }))
}

pub async fn get_screenshot(
    State(state): State<Arc<AppState>>,
    _auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let db = state.db.clone();
    let cfg = state.config.clone();
    let (mime, data) = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        let Some((stored_name, mime, _bytes)) = db.get_issue_screenshot_meta(&id)? else {
            return Err(ApiError::NotFound(
                "No screenshot attached to this issue.".into(),
            ));
        };
        let data = attachments::read_issue_screenshot(&cfg, &stored_name)?;
        Ok((mime, data))
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    let mime_val = HeaderValue::from_str(&mime)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));

    let mut resp = Response::new(axum::body::Body::from(data));
    *resp.status_mut() = StatusCode::OK;
    let headers = resp.headers_mut();
    headers.insert(header::CONTENT_TYPE, mime_val);
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("default-src 'none'; sandbox"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("inline"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=300"),
    );
    Ok(resp)
}

pub async fn delete_screenshot(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<serde_json::Value>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let id_c = id.clone();
    let uid = auth.session.user.id.clone();
    let existing = tokio::task::spawn_blocking(move || db.get_issue(&id_c, &uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;

    if auth.session.user.is_admin {
        jellyfin::revalidate_session(&state, &mut auth, false).await?;
    }

    if !auth.session.user.is_admin && existing.reporter.id != auth.session.user.id {
        return Err(ApiError::Forbidden(
            "You do not have permission to remove this screenshot.".to_string(),
        ));
    }
    if let Some(target_id) = existing.merged_into_id {
        let db = state.db.clone();
        let conflict = tokio::task::spawn_blocking(move || {
            db.merged_target_conflict(&target_id, "change screenshots")
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
        return Err(conflict);
    }
    if !auth.session.user.is_admin && existing.status != IssueStatus::Open {
        return Err(ApiError::Forbidden(
            "Screenshots can only be removed while the issue is open.".to_string(),
        ));
    }

    let db = state.db.clone();
    let cfg = state.config.clone();
    let user = auth.session.user.clone();
    let summary = existing.summary.clone();
    let id_c = id.clone();
    let updated = tokio::task::spawn_blocking(move || -> ApiResult<_> {
        if let Some(old_name) = db.clear_issue_screenshot(&id_c)? {
            attachments::delete_issue_screenshot_file(&cfg, &old_name);
            if user.is_admin {
                let _ = db.record_audit(
                    Some(&user),
                    "screenshot_deleted",
                    "issue",
                    &id_c,
                    &format!("Removed screenshot from [{summary}]"),
                    None,
                );
            }
            if let Some(issue) = db.get_issue(&id_c, &user.id)? {
                let counts = db.issue_counts()?;
                return Ok(Some((issue, counts)));
            }
        }
        Ok(None)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if let Some((issue, counts)) = updated {
        state.chat.broadcast(WsServerEvent::IssueUpdated {
            issue: issue_for_broadcast(issue),
            counts,
        });
    }

    Ok(Json(serde_json::json!({ "ok": true })))
}

async fn merge_issue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
    Json(req): Json<MergeIssueRequest>,
) -> ApiResult<Json<MergeIssueResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;

    let target_id = req.target_issue_id.trim().to_string();
    if target_id.is_empty() {
        return Err(ApiError::BadRequest("target_issue_id is required.".into()));
    }

    let threshold = state.config.alert_vote_threshold;
    let has_channels = !state.config.configured_alert_channels().is_empty();
    let state_for_db = Arc::clone(&state);
    let actor = auth.session.user;
    let note = req.note;
    let (merged, counts, dispatch_threshold) =
        tokio::task::spawn_blocking(move || -> ApiResult<_> {
            let (merged, source_watchers) =
                state_for_db
                    .db
                    .merge_issue(&id, &target_id, &actor, note.as_deref())?;

            let link = format!("/issues?id={}", merged.target.id);
            let title = format!("Your report was merged into {}", merged.target.media_title);
            let body = format!(
                "\"{}\"{} — you'll get notified automatically when the main ticket updates.",
                merged.target.summary,
                note.as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|n| format!(" ({n})"))
                    .unwrap_or_default()
            );
            for uid in source_watchers {
                if uid != actor.id {
                    crate::notifications::notify_user(
                        &state_for_db,
                        &uid,
                        NotificationKind::IssueStatus,
                        &title,
                        &body,
                        &link,
                        Some(&actor.id),
                    );
                }
            }

            let _ = state_for_db.db.record_audit(
                Some(&actor),
                "issue_merged",
                "issue",
                &merged.source.id,
                &format!(
                    "Merged [{}] into [{}] (+{} vote(s))",
                    merged.source.summary, merged.target.summary, merged.votes_added
                ),
                None,
            );

            let dispatch_threshold = if merged.target.vote_count >= threshold
                && state_for_db.db.claim_vote_threshold_alert(
                    &merged.target.id,
                    threshold,
                    has_channels,
                )?
                && has_channels
            {
                let event = AlertEvent::VoteThreshold {
                    issue: merged.target.clone(),
                    threshold,
                };
                match webhooks::enqueue_event_sync(&state_for_db, &event) {
                    Ok(rows) => !rows.is_empty(),
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            kind = event.kind_str(),
                            "Failed to enqueue vote threshold alert into outbox"
                        );
                        false
                    }
                }
            } else {
                false
            };
            let counts = state_for_db.db.issue_counts()?;
            Ok((merged, counts, dispatch_threshold))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if dispatch_threshold {
        webhooks::kick_outbox_worker(Arc::clone(&state));
    }

    state.chat.broadcast(WsServerEvent::IssueMerged {
        source: issue_for_broadcast(merged.source.clone()),
        target: issue_for_broadcast(merged.target.clone()),
        counts,
    });

    Ok(Json(merged))
}

async fn unmerge_issue(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<IssueSummary>> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let id_c = id.clone();
    let (reopened, comment, counts) =
        tokio::task::spawn_blocking(move || db.unmerge_issue(&id_c, &actor))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.broadcast(WsServerEvent::IssueUpdated {
        issue: issue_for_broadcast(reopened.clone()),
        counts,
    });
    state.chat.broadcast(WsServerEvent::IssueCommentCreated {
        issue_id: reopened.id.clone(),
        comment,
        comment_count: reopened.comment_count,
    });

    Ok(Json(reopened))
}

async fn refresh_metadata(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    mut auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<RefreshMetadataResponse>> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;

    let db = state.db.clone();
    let uid = auth.session.user.id.clone();
    let issue = tokio::task::spawn_blocking(move || db.get_issue(&id, &uid))
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??
        .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;
    let item_id = issue.media_item_id.ok_or_else(|| {
        ApiError::BadRequest("This ticket does not reference a Jellyfin item ID.".into())
    })?;

    let resp = jellyfin::refresh_item_metadata(&state, &auth, &item_id).await?;
    let db = state.db.clone();
    let actor = auth.session.user;
    let issue_id = issue.id;
    let media_title = issue.media_title;
    tokio::task::spawn_blocking(move || {
        let _ = db.record_audit(
            Some(&actor),
            "metadata_refreshed",
            "issue",
            &issue_id,
            &format!("Triggered Jellyfin metadata refresh for {media_title} ({item_id})"),
            None,
        );
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?;

    Ok(Json(resp))
}

async fn create_comment(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
    auth: AuthUser,
    Path(id): Path<String>,
    Json(req): Json<CreateIssueCommentRequest>,
) -> ApiResult<(StatusCode, Json<IssueComment>)> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    crate::moderation::ensure_not_muted(&state, &auth.session.user).await?;

    let state_for_db = Arc::clone(&state);
    let actor_id = auth.session.user.id;
    let actor_display_name = auth.session.user.display_name;
    let raw_body = req.body;
    let comment = tokio::task::spawn_blocking(move || -> ApiResult<IssueComment> {
        let issue = state_for_db
            .db
            .get_issue(&id, &actor_id)?
            .ok_or_else(|| ApiError::NotFound("Issue not found.".to_string()))?;

        if let Some(ref target_id) = issue.merged_into_id {
            return Err(state_for_db
                .db
                .merged_target_conflict(target_id, "comment")?);
        }

        let body = require_trimmed(&raw_body, MAX_COMMENT_BODY_CHARS, "body")?;

        let comment = state_for_db
            .db
            .insert_issue_comment(&id, &actor_id, &body, false)?;

        let comment_count = state_for_db
            .db
            .get_issue(&id, &actor_id)?
            .map(|updated| updated.comment_count)
            .unwrap_or(issue.comment_count + 1);

        state_for_db
            .chat
            .broadcast(WsServerEvent::IssueCommentCreated {
                issue_id: id.clone(),
                comment: comment.clone(),
                comment_count,
            });

        let link = format!("/issues?id={id}");
        let mut notified: HashSet<String> = HashSet::new();
        notified.insert(actor_id.clone());

        let comment_title = format!("New comment on {}", issue.summary);
        for uid in state_for_db.db.issue_watcher_ids(&id)? {
            if notified.insert(uid.clone()) {
                crate::notifications::notify_user(
                    &state_for_db,
                    &uid,
                    NotificationKind::IssueComment,
                    &comment_title,
                    &body,
                    &link,
                    Some(&actor_id),
                );
            }
        }

        let mentions = extract_mentions(&body);
        if !mentions.is_empty() {
            let mention_title = format!(
                "{actor_display_name} mentioned you on {}",
                issue.media_title
            );
            for target in state_for_db.db.find_users_by_usernames(&mentions)? {
                if notified.insert(target.id.clone()) {
                    crate::notifications::notify_user(
                        &state_for_db,
                        &target.id,
                        NotificationKind::Mention,
                        &mention_title,
                        &body,
                        &link,
                        Some(&actor_id),
                    );
                }
            }
        }

        Ok(comment)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok((StatusCode::CREATED, Json(comment)))
}

fn require_trimmed(raw: &str, max_chars: usize, field: &str) -> ApiResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(ApiError::BadRequest(format!("{field} cannot be empty.")));
    }
    if trimmed.chars().count() > max_chars {
        return Err(ApiError::BadRequest(format!(
            "{field} exceeds {max_chars} characters."
        )));
    }
    Ok(trimmed.to_string())
}

fn optional_trimmed(raw: Option<&str>, max_chars: usize, field: &str) -> ApiResult<Option<String>> {
    let Some(trimmed) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if trimmed.chars().count() > max_chars {
        return Err(ApiError::BadRequest(format!(
            "{field} exceeds {max_chars} characters."
        )));
    }
    Ok(Some(trimmed.to_string()))
}
