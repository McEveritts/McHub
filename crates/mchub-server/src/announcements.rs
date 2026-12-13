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

    let push = build_announcement_push_content(&created);
    crate::webpush::dispatch_announcement(
        &state,
        &push.title,
        &push.body,
        push.link_path,
        &push.tag,
    );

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

const MAX_ANNOUNCEMENT_PUSH_TITLE_CHARS: usize = 160;
const MAX_ANNOUNCEMENT_PUSH_BODY_CHARS: usize = 240;
const MAX_ANNOUNCEMENT_PUSH_TAG_CHARS: usize = 64;
const ANNOUNCEMENT_PUSH_PATH: &str = "/";

#[derive(Clone, Debug, PartialEq, Eq)]
struct AnnouncementPushContent {
    title: String,
    body: String,
    link_path: &'static str,
    tag: String,
}

fn sanitize_push_text(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn truncate_push_text(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{}…", prefix.trim_end())
}

fn build_announcement_push_content(announcement: &Announcement) -> AnnouncementPushContent {
    let clean_title = sanitize_push_text(&announcement.title);
    let title = if clean_title.is_empty() {
        "Household announcement".to_string()
    } else if clean_title
        .get(..13)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("announcement:"))
    {
        truncate_push_text(&clean_title, MAX_ANNOUNCEMENT_PUSH_TITLE_CHARS)
    } else {
        truncate_push_text(
            &format!("Announcement: {clean_title}"),
            MAX_ANNOUNCEMENT_PUSH_TITLE_CHARS,
        )
    };

    let clean_body = sanitize_push_text(&announcement.body);
    let body = if clean_body.is_empty() {
        "New household announcement in McHub.".to_string()
    } else {
        truncate_push_text(&clean_body, MAX_ANNOUNCEMENT_PUSH_BODY_CHARS)
    };

    let safe_id: String = announcement
        .id
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_'))
        .take(MAX_ANNOUNCEMENT_PUSH_TAG_CHARS.saturating_sub("announcement:".len()))
        .collect();
    let tag = if safe_id.is_empty() {
        "announcement".to_string()
    } else {
        format!("announcement:{safe_id}")
    };

    AnnouncementPushContent {
        title,
        body,
        link_path: ANNOUNCEMENT_PUSH_PATH,
        tag,
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let prefix: String = text.chars().take(max_chars).collect();
    format!("{prefix}...")
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{AnnouncementTone, UserSummary};

    fn sample_announcement(id: &str, title: &str, body: &str) -> Announcement {
        Announcement {
            id: id.to_string(),
            title: title.to_string(),
            body: body.to_string(),
            tone: AnnouncementTone::Info,
            author: UserSummary {
                id: "secret-admin-id-42".to_string(),
                username: "admin.private@example.com".to_string(),
                display_name: "Private Admin Name".to_string(),
                is_admin: true,
                has_avatar: false,
                avatar_url: None,
            },
            active: true,
            expires_at: None,
            created_at: "2026-12-12T00:00:00Z".to_string(),
            dismissed: false,
        }
    }

    #[test]
    fn build_announcement_push_content_sanitizes_truncates_and_omits_author_pii() {
        let long_body = format!("Line 1\r\nLine 2\t{}", "movie night ".repeat(40));
        let ann = sample_announcement(
            "ann-1234-abcd",
            "Scheduled\nMaintenance\tTonight",
            &long_body,
        );
        let push = build_announcement_push_content(&ann);

        assert_eq!(push.title, "Announcement: Scheduled Maintenance Tonight");
        assert!(push.title.chars().count() <= MAX_ANNOUNCEMENT_PUSH_TITLE_CHARS);
        assert!(push.body.chars().count() <= MAX_ANNOUNCEMENT_PUSH_BODY_CHARS);
        assert!(push.body.ends_with('…'));
        assert!(!push.body.chars().any(char::is_control));
        assert!(!push.title.chars().any(char::is_control));
        assert_eq!(push.link_path, "/");
        assert_eq!(push.tag, "announcement:ann-1234-abcd");

        let combined = format!(
            "{} {} {} {}",
            push.title, push.body, push.link_path, push.tag
        );
        assert!(!combined.contains("admin.private@example.com"));
        assert!(!combined.contains("Private Admin Name"));
        assert!(!combined.contains("secret-admin-id-42"));
    }

    #[test]
    fn build_announcement_push_content_handles_empty_body_existing_prefix_and_dirty_tag() {
        let ann = sample_announcement(
            "../evil/id?foo=bar&x=12345678901234567890123456789012345678901234567890",
            "Announcement: Server upgraded",
            "   \n\t  ",
        );
        let push = build_announcement_push_content(&ann);

        assert_eq!(push.title, "Announcement: Server upgraded");
        assert_eq!(push.body, "New household announcement in McHub.");
        assert_eq!(push.link_path, "/");
        assert!(push.tag.starts_with("announcement:"));
        assert!(push.tag.len() <= MAX_ANNOUNCEMENT_PUSH_TAG_CHARS);
        assert!(push
            .tag
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b':' | b'-' | b'_')));
    }

    #[test]
    fn build_announcement_push_content_handles_unicode_truncation_cleanly() {
        let title = "🎬".repeat(160);
        let body = "🍿".repeat(300);
        let ann = sample_announcement("", &title, &body);
        let push = build_announcement_push_content(&ann);

        assert!(push.title.chars().count() <= MAX_ANNOUNCEMENT_PUSH_TITLE_CHARS);
        assert!(push.title.ends_with('…'));
        assert!(push.body.chars().count() <= MAX_ANNOUNCEMENT_PUSH_BODY_CHARS);
        assert!(push.body.ends_with('…'));
        assert_eq!(push.tag, "announcement");
    }
}
