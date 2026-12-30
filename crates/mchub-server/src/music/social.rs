//! Social Music routes: collaborative playlists, Listen Together parties, Friends activity,
//! and the weekly Friends Mix.
//!
//! All endpoints run against the real SQLite store and in-memory [`MusicPartyHub`] in both
//! demo mode and production mode. Playlist permissions go strictly through
//! [`crate::music::playlists::require_playlist_role`], and per-user `share_listening` opt-in
//! (default `false`) is enforced live on every read and WebSocket notification.

use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use crate::music::library;
use crate::music::party::{normalize_party_code, MusicPartyHub};
use crate::music::playlists::{require_playlist_role, PlaylistRole};
use crate::music::store;
use crate::music::MusicAuthUser;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use chrono::{Datelike, Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{
    is_valid_music_entity_id, MusicFriendActivity, MusicPartyControlAction,
    MusicPartyControlRequest, MusicPartyCreateRequest, MusicPartyRoom, MusicPlaylistInviteResponse,
    MusicPlaylistItem, MusicPlaylistKind, MusicPlaylistMember, MusicPlaylistPage,
    MusicPlaylistSource, MusicPlaylistSummary, MusicPrefs, MusicQueueEntry, MusicTrack,
    UserSummary, WsServerEvent, MUSIC_QUEUE_MAX_ITEMS,
};
use rand::rngs::SysRng;
use rand::TryRng;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

const INVITE_ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
const INVITE_CODE_LEN: usize = 12;
const DEFAULT_INVITE_TTL_HOURS: u32 = 168; // 7 days
const MAX_INVITE_TTL_HOURS: u32 = 8_760; // 365 days
const LISTENING_NOW_WINDOW_MINS: i64 = 10;
const RECENT_ACTIVITY_WINDOW_DAYS: i64 = 30;
const FRIENDS_MIX_PRIMARY_WINDOW_DAYS: i64 = 7;
const FRIENDS_MIX_FALLBACK_WINDOW_DAYS: i64 = 30;
const FRIENDS_MIX_MAX_TRACKS: usize = 25;
const FRIENDS_MIX_MIN_PRIMARY_TRACKS: usize = 10;

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/playlists/{id}/invite",
            get(get_playlist_invite_handler)
                .post(create_or_rotate_invite_handler)
                .delete(revoke_invite_handler),
        )
        .route("/playlists/join/{code}", post(join_playlist_handler))
        .route("/playlists/{id}/members", get(playlist_members_handler))
        .route(
            "/playlists/{id}/members/{user_id}",
            patch(update_member_role_handler).delete(remove_or_leave_member_handler),
        )
        .route(
            "/parties",
            get(list_parties_handler).post(create_party_handler),
        )
        .route("/parties/{code}", get(get_party_handler))
        .route("/parties/{code}/join", post(join_party_handler))
        .route("/parties/{code}/leave", post(leave_party_handler))
        .route("/parties/{code}/control", post(control_party_handler))
        .route("/friends/activity", get(friends_activity_handler))
        .route("/friends/playlist", get(friends_playlist_handler))
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize)]
struct CreateInviteRequest {
    /// When `false` and an active unexpired invite already exists, returns it without rotating.
    /// Defaults to `true` so `POST /playlists/{id}/invite` creates or rotates the code.
    #[serde(default = "default_true")]
    rotate: bool,
    /// Optional TTL in hours (`1..=8760`). Defaults to 168 hours (7 days) unless `never_expires`.
    #[serde(default)]
    expires_in_hours: Option<u32>,
    /// Explicitly create a non-expiring invite code.
    #[serde(default)]
    never_expires: bool,
}

impl Default for CreateInviteRequest {
    fn default() -> Self {
        Self {
            rotate: true,
            expires_in_hours: None,
            never_expires: false,
        }
    }
}

struct PlaylistBroadcast {
    playlist_id: String,
    revision: i64,
    recipients: Vec<String>,
    library_revision: Option<i64>,
}

struct InviteLookupRow {
    playlist_id: String,
    owner_id: String,
    kind: String,
    title: String,
    description: String,
    art_url: Option<String>,
    collaborative: i64,
    invite_expires_at: Option<String>,
    revision: i64,
    created_at: String,
    updated_at: String,
    owner_name: String,
}

#[derive(Debug, Deserialize)]
struct UpdateMemberRoleRequest {
    role: String,
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn build_user_summary(
    id: String,
    username: String,
    display_name: String,
    is_admin: bool,
    primary_image_tag: Option<String>,
) -> UserSummary {
    let has_avatar = primary_image_tag
        .as_deref()
        .map(str::trim)
        .is_some_and(|t| !t.is_empty());
    let avatar_url = has_avatar.then(|| format!("/api/hub/users/{id}/avatar"));
    UserSummary {
        id,
        username,
        display_name,
        is_admin,
        has_avatar,
        avatar_url,
    }
}

/// Parses `music_prefs.prefs_json` and returns whether the user has explicitly opted in to
/// sharing listening activity.
///
/// Sharing is strictly OPT-IN: users with no `music_prefs` row, a row missing the
/// `share_listening` field, or malformed JSON are NOT sharing (`false`).
fn prefs_allows_sharing(prefs_json: Option<&str>) -> bool {
    match prefs_json {
        None => false,
        Some(raw) => serde_json::from_str::<MusicPrefs>(raw)
            .map(|p| p.share_listening)
            .unwrap_or(false),
    }
}

fn viewer_allows_explicit(conn: &Connection, user_id: &str) -> ApiResult<bool> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT prefs_json FROM music_prefs WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(raw
        .as_deref()
        .and_then(|s| serde_json::from_str::<MusicPrefs>(s).ok())
        .map(|p| p.allow_explicit)
        .unwrap_or(true))
}

fn normalize_invite_code(raw: &str) -> Option<String> {
    let code = raw.trim().to_ascii_uppercase();
    let valid = (6..=32).contains(&code.len())
        && code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    valid.then_some(code)
}

fn generate_invite_code(conn: &Connection) -> ApiResult<String> {
    let mut bytes = [0u8; INVITE_CODE_LEN];
    for _ in 0..32 {
        SysRng.try_fill_bytes(&mut bytes).map_err(|e| {
            ApiError::Internal(format!("OS RNG failure generating invite code: {e}"))
        })?;
        let code: String = bytes
            .iter()
            .map(|b| INVITE_ALPHABET[usize::from(b & 0x1f)] as char)
            .collect();
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM music_playlists WHERE invite_code = ?1)",
                params![&code],
                |r| r.get(0),
            )
            .unwrap_or(false);
        if !exists {
            return Ok(code);
        }
    }
    Err(ApiError::Internal(
        "Failed to allocate a unique playlist invite code".into(),
    ))
}

fn is_timestamp_expired(raw: &str, now: chrono::DateTime<Utc>) -> bool {
    chrono::DateTime::parse_from_rfc3339(raw.trim())
        .map(|dt| dt.with_timezone(&Utc) <= now)
        .unwrap_or(true)
}

/// Returns `true` when `banned_row` represents an active (permanent or unexpired) ban.
fn is_actively_banned(
    has_ban: bool,
    banned_until: Option<&str>,
    now: chrono::DateTime<Utc>,
) -> bool {
    if !has_ban {
        return false;
    }
    match banned_until {
        None => true,
        Some(until) => !is_timestamp_expired(until, now),
    }
}

fn playlist_recipient_user_ids(conn: &Connection, playlist_id: &str) -> ApiResult<Vec<String>> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    if let Some(owner_id) = conn
        .query_row(
            "SELECT user_id FROM music_playlists WHERE id = ?1",
            params![playlist_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    {
        if seen.insert(owner_id.clone()) {
            out.push(owner_id);
        }
    }
    let mut stmt =
        conn.prepare("SELECT user_id FROM music_playlist_members WHERE playlist_id = ?1")?;
    let rows = stmt.query_map(params![playlist_id], |r| r.get::<_, String>(0))?;
    for row in rows {
        let uid = row?;
        if seen.insert(uid.clone()) {
            out.push(uid);
        }
    }
    Ok(out)
}

fn broadcast_playlist_changed(
    state: &Arc<AppState>,
    recipients: &[String],
    playlist_id: &str,
    revision: i64,
) {
    let mut notified = HashSet::with_capacity(recipients.len());
    for uid in recipients {
        if notified.insert(uid.as_str()) {
            state.chat.send_to_user(
                uid,
                WsServerEvent::MusicPlaylistChanged {
                    playlist_id: playlist_id.to_string(),
                    revision,
                },
            );
        }
    }
}

/// Loads the songs `track_ids` for `viewer_id`, keyed by id, with covers the page may show.
fn load_tracks_by_id(
    conn: &Connection,
    crypto: &Crypto,
    viewer_id: &str,
    track_ids: &[String],
) -> ApiResult<HashMap<String, MusicTrack>> {
    Ok(
        library::hydrate_tracks_by_ids(conn, crypto, viewer_id, track_ids)?
            .into_iter()
            .map(|t| (t.track_ref.clone(), t))
            .collect(),
    )
}

// =============================================================================================
// Collaborative Playlists
// =============================================================================================

async fn get_playlist_invite_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<MusicPlaylistInviteResponse>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::NotFound("Playlist not found".into()));
    }
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let resp = tokio::task::spawn_blocking(move || -> ApiResult<MusicPlaylistInviteResponse> {
        let conn = db.conn()?;
        require_playlist_role(&conn, &uid, &id, PlaylistRole::Owner)?;
        let (collaborative, invite_code, expires_at): (i64, Option<String>, Option<String>) = conn
            .query_row(
                "SELECT collaborative, invite_code, invite_expires_at FROM music_playlists WHERE id = ?1",
                params![&id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        let Some(code) = invite_code.filter(|c| !c.is_empty()) else {
            return Err(ApiError::NotFound(
                "No active invite link for this playlist".into(),
            ));
        };
        if collaborative == 0
            || expires_at
                .as_deref()
                .is_some_and(|exp| is_timestamp_expired(exp, Utc::now()))
        {
            return Err(ApiError::NotFound(
                "No active invite link for this playlist".into(),
            ));
        }
        Ok(MusicPlaylistInviteResponse {
            playlist_id: id,
            join_path: format!("/music/join/{code}"),
            invite_code: code,
            expires_at,
        })
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(resp))
}

async fn create_or_rotate_invite_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    body: Bytes,
) -> ApiResult<Json<MusicPlaylistInviteResponse>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::NotFound("Playlist not found".into()));
    }
    let req: CreateInviteRequest = if body.is_empty() {
        CreateInviteRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|e| ApiError::BadRequest(format!("Invalid invite request JSON: {e}")))?
    };
    if req.never_expires && req.expires_in_hours.is_some() {
        return Err(ApiError::BadRequest(
            "Cannot set both expires_in_hours and never_expires".into(),
        ));
    }
    if let Some(hours) = req.expires_in_hours {
        if hours == 0 || hours > MAX_INVITE_TTL_HOURS {
            return Err(ApiError::BadRequest(format!(
                "expires_in_hours must be between 1 and {MAX_INVITE_TTL_HOURS}"
            )));
        }
    }

    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let playlist_id = id.clone();
    let (resp, broadcast_info) = tokio::task::spawn_blocking(
        move || -> ApiResult<(MusicPlaylistInviteResponse, Option<PlaylistBroadcast>)> {
            let mut conn = db.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_playlist_role(&tx, &uid, &playlist_id, PlaylistRole::Owner)?;

            let (kind, collaborative, existing_code, existing_exp, created_at): (
                String,
                i64,
                Option<String>,
                Option<String>,
                String,
            ) = tx.query_row(
                "SELECT kind, collaborative, invite_code, invite_expires_at, created_at
                 FROM music_playlists WHERE id = ?1",
                params![&playlist_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
            if kind != "user" {
                return Err(ApiError::BadRequest(
                    "Only user playlists can be collaborative".into(),
                ));
            }

            let now = Utc::now();
            if !req.rotate && collaborative != 0 {
                if let Some(code) = existing_code.filter(|c| !c.is_empty()) {
                    let active = existing_exp
                        .as_deref()
                        .is_none_or(|exp| !is_timestamp_expired(exp, now));
                    if active {
                        let resp = MusicPlaylistInviteResponse {
                            playlist_id: playlist_id.clone(),
                            join_path: format!("/music/join/{code}"),
                            invite_code: code,
                            expires_at: existing_exp,
                        };
                        tx.commit()?;
                        return Ok((resp, None));
                    }
                }
            }

            let code = generate_invite_code(&tx)?;
            let expires_at = if req.never_expires {
                None
            } else {
                let hours = i64::from(req.expires_in_hours.unwrap_or(DEFAULT_INVITE_TTL_HOURS));
                Some(
                    (now + ChronoDuration::hours(hours))
                        .to_rfc3339_opts(SecondsFormat::Millis, true),
                )
            };
            let now_s = now.to_rfc3339_opts(SecondsFormat::Millis, true);

            let revision: i64 = tx.query_row(
                "UPDATE music_playlists
                 SET collaborative = 1,
                     invite_code = ?2,
                     invite_expires_at = ?3,
                     revision = revision + 1,
                     updated_at = ?4
                 WHERE id = ?1
                 RETURNING revision",
                params![&playlist_id, &code, &expires_at, &now_s],
                |r| r.get(0),
            )?;

            // Ensure owner row is present in music_playlist_members.
            tx.execute(
                "INSERT OR IGNORE INTO music_playlist_members (playlist_id, user_id, role, joined_at)
                 VALUES (?1, ?2, 'owner', ?3)",
                params![&playlist_id, &uid, &created_at],
            )?;

            let recipients = playlist_recipient_user_ids(&tx, &playlist_id)?;
            tx.commit()?;

            let resp = MusicPlaylistInviteResponse {
                playlist_id: playlist_id.clone(),
                join_path: format!("/music/join/{code}"),
                invite_code: code,
                expires_at,
            };
            let broadcast = PlaylistBroadcast {
                playlist_id,
                revision,
                recipients,
                library_revision: None,
            };
            Ok((resp, Some(broadcast)))
        },
    )
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if let Some(info) = broadcast_info {
        broadcast_playlist_changed(&state, &info.recipients, &info.playlist_id, info.revision);
    }
    Ok(Json(resp))
}

async fn revoke_invite_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::NotFound("Playlist not found".into()));
    }
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let playlist_id = id.clone();
    let (revision, recipients) =
        tokio::task::spawn_blocking(move || -> ApiResult<(i64, Vec<String>)> {
            let mut conn = db.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_playlist_role(&tx, &uid, &playlist_id, PlaylistRole::Owner)?;
            let now_s = now_iso();
            let revision: i64 = tx.query_row(
                "UPDATE music_playlists
                 SET invite_code = NULL,
                     invite_expires_at = NULL,
                     revision = revision + 1,
                     updated_at = ?2
                 WHERE id = ?1
                 RETURNING revision",
                params![&playlist_id, &now_s],
                |r| r.get(0),
            )?;
            let recipients = playlist_recipient_user_ids(&tx, &playlist_id)?;
            tx.commit()?;
            Ok((revision, recipients))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    broadcast_playlist_changed(&state, &recipients, &id, revision);
    Ok(Json(json!({
        "revoked": true,
        "playlist_id": id,
        "revision": revision,
    })))
}

async fn join_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(raw_code): Path<String>,
) -> ApiResult<Json<MusicPlaylistSummary>> {
    // Rate-limit invite attempts BEFORE touching SQLite to block brute-force guessing.
    state
        .music
        .party
        .check_and_record_playlist_invite(&auth.user_id)?;

    let code = normalize_invite_code(&raw_code)
        .ok_or_else(|| ApiError::NotFound("Invite link is invalid or expired".into()))?;

    let crypto = state.crypto.clone();
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let (summary, broadcast_info) = tokio::task::spawn_blocking(
        move || -> ApiResult<(MusicPlaylistSummary, Option<PlaylistBroadcast>)> {
            let mut conn = db.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

            let row = tx
                .query_row(
                    "SELECT p.id, p.user_id, p.kind, p.title, p.description, p.art_url,
                            p.collaborative, p.invite_expires_at, p.revision, p.created_at,
                            p.updated_at, u.display_name
                     FROM music_playlists p
                     JOIN users u ON u.id = p.user_id
                     WHERE p.invite_code = ?1",
                    params![&code],
                    |r| {
                        Ok(InviteLookupRow {
                            playlist_id: r.get(0)?,
                            owner_id: r.get(1)?,
                            kind: r.get(2)?,
                            title: r.get(3)?,
                            description: r.get(4)?,
                            art_url: r.get(5)?,
                            collaborative: r.get(6)?,
                            invite_expires_at: r.get(7)?,
                            revision: r.get(8)?,
                            created_at: r.get(9)?,
                            updated_at: r.get(10)?,
                            owner_name: r.get(11)?,
                        })
                    },
                )
                .optional()?;

            let Some(InviteLookupRow {
                playlist_id,
                owner_id,
                kind,
                title,
                description,
                art_url,
                collaborative,
                invite_expires_at,
                mut revision,
                created_at,
                mut updated_at,
                owner_name,
            }) = row
            else {
                return Err(ApiError::NotFound(
                    "Invite link is invalid or expired".into(),
                ));
            };

            if collaborative == 0 || kind != "user" {
                return Err(ApiError::NotFound(
                    "Invite link is invalid or expired".into(),
                ));
            }
            if let Some(ref exp) = invite_expires_at {
                if is_timestamp_expired(exp, Utc::now()) {
                    return Err(ApiError::with_code(
                        StatusCode::GONE,
                        "invite_expired",
                        "This invite link has expired",
                    ));
                }
            }

            let existing_role: Option<String> = tx
                .query_row(
                    "SELECT role FROM music_playlist_members WHERE playlist_id = ?1 AND user_id = ?2",
                    params![&playlist_id, &uid],
                    |r| r.get(0),
                )
                .optional()?;

            let mut broadcast_info = None;
            let can_edit = if owner_id == uid {
                true
            } else if let Some(ref role) = existing_role {
                role != "viewer"
            } else {
                let now_s = now_iso();
                tx.execute(
                    "INSERT OR IGNORE INTO music_playlist_members (playlist_id, user_id, role, joined_at)
                     VALUES (?1, ?2, 'owner', ?3)",
                    params![&playlist_id, &owner_id, &created_at],
                )?;
                tx.execute(
                    "INSERT INTO music_playlist_members (playlist_id, user_id, role, joined_at)
                     VALUES (?1, ?2, 'editor', ?3)",
                    params![&playlist_id, &uid, &now_s],
                )?;
                revision = tx.query_row(
                    "UPDATE music_playlists
                     SET revision = revision + 1, updated_at = ?2
                     WHERE id = ?1
                     RETURNING revision",
                    params![&playlist_id, &now_s],
                    |r| r.get(0),
                )?;
                updated_at = now_s;
                let lib_rev = store::bump_library_revision(&tx, &uid)?;
                let recipients = playlist_recipient_user_ids(&tx, &playlist_id)?;
                broadcast_info = Some(PlaylistBroadcast {
                    playlist_id: playlist_id.clone(),
                    revision,
                    recipients,
                    library_revision: Some(lib_rev),
                });
                true
            };

            let (track_count, duration_ms): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(COALESCE(t.duration_ms, 0)), 0)
                 FROM music_playlist_items i
                 JOIN music_tracks t ON t.id = i.track_id
                 WHERE i.playlist_id = ?1",
                params![&playlist_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let pinned: bool = tx.query_row(
                "SELECT EXISTS(
                    SELECT 1 FROM music_pins
                    WHERE user_id = ?1 AND kind = 'playlist' AND target_id = ?2
                 )",
                params![&uid, &playlist_id],
                |r| r.get(0),
            )?;
            tx.commit()?;

            let summary = MusicPlaylistSummary {
                id: playlist_id,
                source: MusicPlaylistSource::Local,
                kind: MusicPlaylistKind::parse(&kind),
                title,
                description,
                owner: Some(owner_name),
                art: library::build_music_art(&crypto, art_url.as_deref()),
                cover_arts: Vec::new(),
                track_count: track_count.max(0) as u32,
                duration_ms: Some(duration_ms.max(0) as u64),
                folder_id: None,
                pinned,
                collaborative: true,
                can_edit,
                is_owner: owner_id == uid,
                revision,
                updated_at: Some(updated_at),
            };
            Ok((summary, broadcast_info))
        },
    )
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    if let Some(info) = broadcast_info {
        broadcast_playlist_changed(&state, &info.recipients, &info.playlist_id, info.revision);
        if let Some(lib_rev) = info.library_revision {
            state.chat.send_to_user(
                &auth.user_id,
                WsServerEvent::MusicLibraryChanged { revision: lib_rev },
            );
        }
    }
    Ok(Json(summary))
}

async fn playlist_members_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Vec<MusicPlaylistMember>>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::NotFound("Playlist not found".into()));
    }
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let members = tokio::task::spawn_blocking(move || -> ApiResult<Vec<MusicPlaylistMember>> {
        let conn = db.conn()?;
        require_playlist_role(&conn, &uid, &id, PlaylistRole::Viewer)?;

        // Always fetch the owner so owner appears first even if no explicit member row exists.
        let (owner_user, owner_created_at): (UserSummary, String) = conn.query_row(
            "SELECT u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag, p.created_at
             FROM music_playlists p
             JOIN users u ON u.id = p.user_id
             WHERE p.id = ?1",
            params![&id],
            |r| {
                Ok((
                    build_user_summary(
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get::<_, i64>(3)? != 0,
                        r.get(4)?,
                    ),
                    r.get(5)?,
                ))
            },
        )?;

        let mut stmt = conn.prepare(
            "SELECT m.role, m.joined_at, u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag
             FROM music_playlist_members m
             JOIN users u ON u.id = m.user_id
             WHERE m.playlist_id = ?1
             ORDER BY
                 CASE m.role WHEN 'owner' THEN 0 WHEN 'editor' THEN 1 ELSE 2 END ASC,
                 m.joined_at ASC,
                 u.username ASC",
        )?;
        let rows = stmt.query_map(params![&id], |r| {
            Ok(MusicPlaylistMember {
                role: r.get(0)?,
                joined_at: r.get(1)?,
                user: build_user_summary(
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get::<_, i64>(5)? != 0,
                    r.get(6)?,
                ),
            })
        })?;

        let mut owner_joined_at = owner_created_at;
        let mut others = Vec::new();
        for row in rows {
            let member = row?;
            if member.user.id == owner_user.id {
                owner_joined_at = member.joined_at;
            } else {
                others.push(member);
            }
        }

        let mut out = Vec::with_capacity(others.len() + 1);
        out.push(MusicPlaylistMember {
            user: owner_user,
            role: "owner".to_string(),
            joined_at: owner_joined_at,
        });
        out.extend(others);
        Ok(out)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(members))
}

/// Ends the invite link. Everyone who opens it becomes an editor, so it must not outlive the
/// moment its owner takes that away from someone.
fn revoke_invite_tx(conn: &Connection, playlist_id: &str) -> ApiResult<()> {
    conn.execute(
        "UPDATE music_playlists SET invite_code = NULL, invite_expires_at = NULL WHERE id = ?1",
        params![playlist_id],
    )?;
    Ok(())
}

async fn update_member_role_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path((id, target_user_id)): Path<(String, String)>,
    Json(req): Json<UpdateMemberRoleRequest>,
) -> ApiResult<Json<MusicPlaylistMember>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::NotFound("Playlist not found".into()));
    }
    let normalized_role = req.role.trim().to_ascii_lowercase();
    if !matches!(normalized_role.as_str(), "editor" | "viewer") {
        return Err(ApiError::BadRequest(
            "Member role must be 'editor' or 'viewer'".into(),
        ));
    }

    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let playlist_id = id.clone();
    let (member, revision, recipients) = tokio::task::spawn_blocking(
        move || -> ApiResult<(MusicPlaylistMember, i64, Vec<String>)> {
            let mut conn = db.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            require_playlist_role(&tx, &uid, &playlist_id, PlaylistRole::Owner)?;

            let owner_id: String = tx.query_row(
                "SELECT user_id FROM music_playlists WHERE id = ?1",
                params![&playlist_id],
                |r| r.get(0),
            )?;
            if target_user_id == owner_id {
                return Err(ApiError::BadRequest(
                    "Cannot change the playlist owner's role".into(),
                ));
            }

            let changed = tx.execute(
                "UPDATE music_playlist_members SET role = ?3 WHERE playlist_id = ?1 AND user_id = ?2",
                params![&playlist_id, &target_user_id, &normalized_role],
            )?;
            if changed == 0 {
                return Err(ApiError::NotFound("Member not found in playlist".into()));
            }
            if normalized_role == "viewer" {
                revoke_invite_tx(&tx, &playlist_id)?;
            }

            let now_s = now_iso();
            let revision: i64 = tx.query_row(
                "UPDATE music_playlists
                 SET revision = revision + 1, updated_at = ?2
                 WHERE id = ?1
                 RETURNING revision",
                params![&playlist_id, &now_s],
                |r| r.get(0),
            )?;

            let member = tx.query_row(
                "SELECT m.role, m.joined_at, u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag
                 FROM music_playlist_members m
                 JOIN users u ON u.id = m.user_id
                 WHERE m.playlist_id = ?1 AND m.user_id = ?2",
                params![&playlist_id, &target_user_id],
                |r| {
                    Ok(MusicPlaylistMember {
                        role: r.get(0)?,
                        joined_at: r.get(1)?,
                        user: build_user_summary(
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get::<_, i64>(5)? != 0,
                            r.get(6)?,
                        ),
                    })
                },
            )?;
            let recipients = playlist_recipient_user_ids(&tx, &playlist_id)?;
            tx.commit()?;
            Ok((member, revision, recipients))
        },
    )
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    broadcast_playlist_changed(&state, &recipients, &id, revision);
    Ok(Json(member))
}

async fn remove_or_leave_member_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path((id, target_user_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::NotFound("Playlist not found".into()));
    }
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let playlist_id = id.clone();
    let target_for_tx = target_user_id.clone();

    let (revision, target_lib_rev, recipients) =
        tokio::task::spawn_blocking(move || -> ApiResult<(i64, i64, Vec<String>)> {
            let mut conn = db.conn()?;
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let caller_role = require_playlist_role(&tx, &uid, &playlist_id, PlaylistRole::Viewer)?;

            let owner_id: String = tx.query_row(
                "SELECT user_id FROM music_playlists WHERE id = ?1",
                params![&playlist_id],
                |r| r.get(0),
            )?;

            if target_for_tx == uid {
                if caller_role == PlaylistRole::Owner || target_for_tx == owner_id {
                    return Err(ApiError::BadRequest(
                        "Playlist owner cannot leave their own playlist".into(),
                    ));
                }
            } else {
                require_playlist_role(&tx, &uid, &playlist_id, PlaylistRole::Owner)?;
                if target_for_tx == owner_id {
                    return Err(ApiError::BadRequest(
                        "Cannot remove the playlist owner".into(),
                    ));
                }
                revoke_invite_tx(&tx, &playlist_id)?;
            }

            let deleted = tx.execute(
                "DELETE FROM music_playlist_members WHERE playlist_id = ?1 AND user_id = ?2",
                params![&playlist_id, &target_for_tx],
            )?;
            if deleted == 0 {
                return Err(ApiError::NotFound("Member not found in playlist".into()));
            }

            let now_s = now_iso();
            let revision: i64 = tx.query_row(
                "UPDATE music_playlists
                 SET revision = revision + 1, updated_at = ?2
                 WHERE id = ?1
                 RETURNING revision",
                params![&playlist_id, &now_s],
                |r| r.get(0),
            )?;
            let target_lib_rev = store::bump_library_revision(&tx, &target_for_tx)?;
            let mut recipients = playlist_recipient_user_ids(&tx, &playlist_id)?;
            if !recipients.iter().any(|u| u == &target_for_tx) {
                recipients.push(target_for_tx);
            }
            tx.commit()?;
            Ok((revision, target_lib_rev, recipients))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    broadcast_playlist_changed(&state, &recipients, &id, revision);
    state.chat.send_to_user(
        &target_user_id,
        WsServerEvent::MusicLibraryChanged {
            revision: target_lib_rev,
        },
    );
    Ok(Json(json!({
        "removed": true,
        "playlist_id": id,
        "user_id": target_user_id,
        "revision": revision,
    })))
}

// =============================================================================================
// Listen Together Parties
// =============================================================================================

async fn list_parties_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<Vec<MusicPartyRoom>>> {
    Ok(Json(state.music.party.list_rooms_for_user(&auth.user_id)))
}

/// Fills in the songs of a room from their shared records, so that the others do not see the names
/// one person has given them. A list that fits in no room is refused.
async fn describe_room_songs(
    state: &Arc<AppState>,
    entries: &mut [MusicQueueEntry],
) -> ApiResult<()> {
    if entries.len() > MUSIC_QUEUE_MAX_ITEMS {
        return Err(ApiError::BadRequest(format!(
            "Queue cannot exceed {MUSIC_QUEUE_MAX_ITEMS} tracks"
        )));
    }
    let ids: Vec<String> = entries
        .iter()
        .map(|e| e.track.track_ref.clone())
        .filter(|r| r.starts_with("trk_"))
        .collect();
    if ids.is_empty() {
        return Ok(());
    }
    let (db, crypto) = (state.db.clone(), state.crypto.clone());
    let songs = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        load_tracks_by_id(&conn, &crypto, store::SHARED_VIEWER, &ids)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    for entry in entries {
        if let Some(song) = songs.get(&entry.track.track_ref) {
            entry.track = song.clone();
        }
    }
    Ok(())
}

async fn create_party_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Json(mut req): Json<MusicPartyCreateRequest>,
) -> ApiResult<(StatusCode, Json<MusicPartyRoom>)> {
    describe_room_songs(&state, &mut req.queue).await?;
    let room = state.music.party.create_room(&auth.user, &req)?;
    MusicPartyHub::broadcast_room_state(&state.chat, &room);
    Ok((StatusCode::CREATED, Json(room)))
}

async fn get_party_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(raw_code): Path<String>,
) -> ApiResult<Json<MusicPartyRoom>> {
    state.music.party.check_party_code_guess(&auth.user_id)?;
    let Some(code) = normalize_party_code(&raw_code) else {
        state.music.party.record_party_code_miss(&auth.user_id);
        return Err(ApiError::NotFound("Listen Together room not found".into()));
    };
    match state.music.party.get_room(&code) {
        Some(room) => Ok(Json(room)),
        None => {
            state.music.party.record_party_code_miss(&auth.user_id);
            Err(ApiError::NotFound("Listen Together room not found".into()))
        }
    }
}

async fn join_party_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(raw_code): Path<String>,
) -> ApiResult<Json<MusicPartyRoom>> {
    state.music.party.check_party_code_guess(&auth.user_id)?;
    let Some(code) = normalize_party_code(&raw_code) else {
        state.music.party.record_party_code_miss(&auth.user_id);
        return Err(ApiError::NotFound("Listen Together room not found".into()));
    };
    match state.music.party.join_room(&code, &auth.user) {
        Ok((room, joined_as_new)) => {
            if joined_as_new {
                MusicPartyHub::broadcast_room_state(&state.chat, &room);
            }
            Ok(Json(room))
        }
        Err(err @ ApiError::NotFound(_)) => {
            state.music.party.record_party_code_miss(&auth.user_id);
            Err(err)
        }
        Err(err) => Err(err),
    }
}

async fn leave_party_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(raw_code): Path<String>,
) -> ApiResult<Json<Value>> {
    let code = normalize_party_code(&raw_code)
        .ok_or_else(|| ApiError::NotFound("Listen Together room not found".into()))?;
    let room = state.music.party.leave_room(&code, &auth.user_id);
    if let Some(room) = room.as_ref() {
        MusicPartyHub::broadcast_room_state_to(&state.chat, room, &[auth.user_id.as_str()]);
    }
    Ok(Json(json!({ "left": true, "room": room })))
}

async fn control_party_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(raw_code): Path<String>,
    Json(mut req): Json<MusicPartyControlRequest>,
) -> ApiResult<Json<MusicPartyRoom>> {
    let code = normalize_party_code(&raw_code)
        .ok_or_else(|| ApiError::NotFound("Listen Together room not found".into()))?;

    if req.action == MusicPartyControlAction::QueueAdd {
        req.entries.extend(req.entry.take());
        describe_room_songs(&state, &mut req.entries).await?;
    }

    let (room, changed) = state
        .music
        .party
        .apply_control_checked(&code, &auth.user_id, &req)?;
    if changed {
        MusicPartyHub::broadcast_room_state(&state.chat, &room);
    }
    Ok(Json(room))
}

// =============================================================================================
// Friends Activity & Weekly Friends Mix
// =============================================================================================

/// Loads recent listening activity for household members who have explicitly opted in
/// (`share_listening == true`), have Music access (`tube_enabled == 1`), and are not
/// actively banned. Viewing does not require the viewer to share their own listening.
pub fn load_friends_activity(
    conn: &Connection,
    crypto: &Crypto,
    viewer_id: &str,
) -> ApiResult<Vec<MusicFriendActivity>> {
    let now = Utc::now();
    let cutoff = (now - ChronoDuration::days(RECENT_ACTIVITY_WINDOW_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);

    let mut stmt = conn.prepare(
        "SELECT u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag,
                mp.prefs_json, p.track_id, p.played_at,
                b.user_id IS NOT NULL, b.banned_until
         FROM users u
         LEFT JOIN music_prefs mp ON mp.user_id = u.id
         LEFT JOIN user_bans b ON b.user_id = u.id
         JOIN music_plays p ON p.id = (
             SELECT p2.id
             FROM music_plays p2
             WHERE p2.user_id = u.id AND p2.played_at >= ?2
             ORDER BY p2.played_at DESC, p2.id DESC
             LIMIT 1
         )
         WHERE u.id <> ?1
           AND u.id NOT IN ('system-mchub-bot', 'system-former-member')
           AND COALESCE(u.tube_enabled, 1) = 1
         ORDER BY p.played_at DESC, p.id DESC
         LIMIT 64",
    )?;

    let mut candidates: Vec<(UserSummary, String, String)> = Vec::new();
    let rows = stmt.query_map(params![viewer_id, &cutoff], |r| {
        Ok((
            build_user_summary(
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get(4)?,
            ),
            r.get::<_, Option<String>>(5)?,
            r.get::<_, String>(6)?,
            r.get::<_, String>(7)?,
            r.get::<_, i64>(8)? != 0,
            r.get::<_, Option<String>>(9)?,
        ))
    })?;
    for row in rows {
        let (user, prefs_json, track_id, played_at, has_ban, banned_until) = row?;
        if !is_actively_banned(has_ban, banned_until.as_deref(), now)
            && prefs_allows_sharing(prefs_json.as_deref())
        {
            candidates.push((user, track_id, played_at));
        }
    }

    if candidates.is_empty() {
        return Ok(Vec::new());
    }

    let track_ids: Vec<String> = candidates.iter().map(|(_, tid, _)| tid.clone()).collect();
    let tracks_map = load_tracks_by_id(conn, crypto, viewer_id, &track_ids)?;

    let allow_explicit = viewer_allows_explicit(conn, viewer_id)?;
    let mut out: Vec<MusicFriendActivity> = Vec::with_capacity(candidates.len());
    for (user, track_id, played_at) in candidates {
        let Some(track) = tracks_map.get(&track_id).cloned() else {
            continue;
        };
        if track.explicit && !allow_explicit {
            continue;
        }
        let listening_now = chrono::DateTime::parse_from_rfc3339(&played_at)
            .ok()
            .is_some_and(|dt| {
                let age = now - dt.with_timezone(&Utc);
                age < ChronoDuration::minutes(LISTENING_NOW_WINDOW_MINS)
                    && age > ChronoDuration::minutes(-2)
            });
        out.push(MusicFriendActivity {
            user,
            track,
            played_at,
            listening_now,
        });
    }

    out.sort_by(|a, b| {
        b.listening_now
            .cmp(&a.listening_now)
            .then_with(|| b.played_at.cmp(&a.played_at))
            .then_with(|| a.user.username.cmp(&b.user.username))
    });
    Ok(out)
}

async fn friends_activity_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<Vec<MusicFriendActivity>>> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let crypto = state.crypto.clone();
    let items = tokio::task::spawn_blocking(move || -> ApiResult<Vec<MusicFriendActivity>> {
        let conn = db.conn()?;
        load_friends_activity(&conn, &crypto, &uid)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(items))
}

#[derive(Default)]
struct FriendTrackContrib {
    plays: u64,
    completed: u64,
    latest_played_at: String,
}

#[derive(Default)]
struct TrackFriendsAgg {
    by_friend: HashMap<String, FriendTrackContrib>,
    latest_played_at: String,
}

fn deterministic_week_tie_hash(week_key: &str, track_id: &str) -> u64 {
    // FNV-1a 64-bit deterministic hash so weekly ordering stays stable within a week
    // and rotates gently from week to week.
    let mut h: u64 = 0xcbf29ce484222325;
    for b in week_key
        .bytes()
        .chain(std::iter::once(b':'))
        .chain(track_id.bytes())
    {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

fn format_contributors_description(names: &[String]) -> String {
    match names {
        [] => "Updated weekly from what your household friends have been listening to.".to_string(),
        [a] => format!("Updated weekly from what {a} has been playing."),
        [a, b] => format!("Updated weekly from what {a} and {b} have been playing."),
        [a, b, rest @ ..] => {
            if rest.len() == 1 {
                format!(
                    "Updated weekly from what {a}, {b}, and {} have been playing.",
                    rest[0]
                )
            } else {
                format!(
                    "Updated weekly from what {a}, {b}, and {} other friends have been playing.",
                    rest.len()
                )
            }
        }
    }
}

fn load_friend_plays_in_window(
    conn: &Connection,
    friend_ids: &[String],
    cutoff_iso: &str,
    allow_explicit: bool,
    hidden_tracks: &HashSet<String>,
) -> ApiResult<HashMap<String, TrackFriendsAgg>> {
    let mut agg: HashMap<String, TrackFriendsAgg> = HashMap::new();
    for chunk in friend_ids.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let explicit_clause = if allow_explicit {
            ""
        } else {
            " AND t.explicit = 0"
        };
        let sql = format!(
            "SELECT p.track_id, p.user_id, COUNT(*) AS plays,
                    SUM(CASE WHEN p.completed <> 0 THEN 1 ELSE 0 END) AS completed,
                    MAX(p.played_at) AS latest_played_at
             FROM music_plays p
             JOIN music_tracks t ON t.id = p.track_id
             WHERE p.played_at >= ?1
               AND t.unavailable_at IS NULL
               {explicit_clause}
               AND p.user_id IN ({placeholders})
             GROUP BY p.track_id, p.user_id"
        );
        let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
        bind.push(rusqlite::types::Value::Text(cutoff_iso.to_string()));
        for fid in chunk {
            bind.push(rusqlite::types::Value::Text(fid.clone()));
        }
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?.max(0) as u64,
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get::<_, String>(4)?,
            ))
        })?;
        for row in rows {
            let (track_id, friend_id, plays, completed, latest_played_at) = row?;
            if hidden_tracks.contains(&track_id) {
                continue;
            }
            let entry = agg.entry(track_id).or_default();
            if latest_played_at > entry.latest_played_at {
                entry.latest_played_at = latest_played_at.clone();
            }
            entry.by_friend.insert(
                friend_id,
                FriendTrackContrib {
                    plays,
                    completed,
                    latest_played_at,
                },
            );
        }
    }
    Ok(agg)
}

/// Builds the deterministic weekly Friends Mix (`mix:friends`) strictly from plays of
/// household members who have explicitly opted in (`share_listening == true`), have Music
/// access (`tube_enabled == 1`), and are not actively banned.
pub fn load_friends_playlist(
    conn: &Connection,
    crypto: &Crypto,
    viewer_id: &str,
) -> ApiResult<MusicPlaylistPage> {
    let now = Utc::now();
    let iso_week = now.iso_week();
    let week_key = format!("{}-W{:02}", iso_week.year(), iso_week.week());
    let week_revision = i64::from(iso_week.year()) * 100 + i64::from(iso_week.week());

    // 1. Collect household members who actively share listening (opt-in checked live).
    let mut friend_stmt = conn.prepare(
        "SELECT u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag,
                mp.prefs_json, b.user_id IS NOT NULL, b.banned_until
         FROM users u
         LEFT JOIN music_prefs mp ON mp.user_id = u.id
         LEFT JOIN user_bans b ON b.user_id = u.id
         WHERE u.id <> ?1
           AND u.id NOT IN ('system-mchub-bot', 'system-former-member')
           AND COALESCE(u.tube_enabled, 1) = 1",
    )?;
    let mut friends_by_id: HashMap<String, UserSummary> = HashMap::new();
    let friend_rows = friend_stmt.query_map(params![viewer_id], |r| {
        Ok((
            build_user_summary(
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, i64>(3)? != 0,
                r.get(4)?,
            ),
            r.get::<_, Option<String>>(5)?,
            r.get::<_, i64>(6)? != 0,
            r.get::<_, Option<String>>(7)?,
        ))
    })?;
    for row in friend_rows {
        let (user, prefs_json, has_ban, banned_until) = row?;
        if !is_actively_banned(has_ban, banned_until.as_deref(), now)
            && prefs_allows_sharing(prefs_json.as_deref())
        {
            friends_by_id.insert(user.id.clone(), user);
        }
    }

    if friends_by_id.is_empty() {
        return Ok(MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: "mix:friends".to_string(),
                source: MusicPlaylistSource::Local,
                kind: MusicPlaylistKind::Mix,
                title: "Friends Mix".to_string(),
                description: format_contributors_description(&[]),
                owner: Some("Friends".to_string()),
                art: None,
                cover_arts: Vec::new(),
                track_count: 0,
                duration_ms: Some(0),
                folder_id: None,
                pinned: false,
                collaborative: false,
                can_edit: false,
                is_owner: false,
                revision: week_revision,
                updated_at: Some(now.to_rfc3339_opts(SecondsFormat::Millis, true)),
            },
            items: Vec::new(),
            next_cursor: None,
            rules: None,
        });
    }

    // 2. Respect viewer's explicit filter and hidden tracks.
    let allow_explicit = viewer_allows_explicit(conn, viewer_id)?;
    let mut hidden_tracks: HashSet<String> = HashSet::new();
    {
        let mut hstmt = conn
            .prepare("SELECT track_id FROM music_track_user WHERE user_id = ?1 AND hidden = 1")?;
        let hrows = hstmt.query_map(params![viewer_id], |r| r.get::<_, String>(0))?;
        for row in hrows {
            hidden_tracks.insert(row?);
        }
    }

    // 3. Aggregate plays strictly from sharing friends (7-day weekly window, expanding to
    //    30 days only when fewer than 10 tracks exist in the last 7 days).
    let friend_ids: Vec<String> = friends_by_id.keys().cloned().collect();
    let cutoff_7d = (now - ChronoDuration::days(FRIENDS_MIX_PRIMARY_WINDOW_DAYS))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    let mut agg = load_friend_plays_in_window(
        conn,
        &friend_ids,
        &cutoff_7d,
        allow_explicit,
        &hidden_tracks,
    )?;
    if agg.len() < FRIENDS_MIX_MIN_PRIMARY_TRACKS {
        let cutoff_30d = (now - ChronoDuration::days(FRIENDS_MIX_FALLBACK_WINDOW_DAYS))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        agg = load_friend_plays_in_window(
            conn,
            &friend_ids,
            &cutoff_30d,
            allow_explicit,
            &hidden_tracks,
        )?;
    }

    if agg.is_empty() {
        return Ok(MusicPlaylistPage {
            playlist: MusicPlaylistSummary {
                id: "mix:friends".to_string(),
                source: MusicPlaylistSource::Local,
                kind: MusicPlaylistKind::Mix,
                title: "Friends Mix".to_string(),
                description: format_contributors_description(&[]),
                owner: Some("Friends".to_string()),
                art: None,
                cover_arts: Vec::new(),
                track_count: 0,
                duration_ms: Some(0),
                folder_id: None,
                pinned: false,
                collaborative: false,
                can_edit: false,
                is_owner: false,
                revision: week_revision,
                updated_at: Some(now.to_rfc3339_opts(SecondsFormat::Millis, true)),
            },
            items: Vec::new(),
            next_cursor: None,
            rules: None,
        });
    }

    // 4. Rank tracks by cross-friend popularity, capped play count, completion, and weekly tie hash.
    struct RankedTrack {
        track_id: String,
        primary_friend_id: String,
        latest_played_at: String,
        score: u64,
        tie_hash: u64,
    }

    let mut ranked: Vec<RankedTrack> = Vec::with_capacity(agg.len());
    for (track_id, info) in agg {
        let friend_count = info.by_friend.len() as u64;
        let capped_plays: u64 = info.by_friend.values().map(|c| c.plays.min(5)).sum();
        let completed_bonus: u64 = info.by_friend.values().map(|c| c.completed.min(3)).sum();
        let score = friend_count * 12 + capped_plays * 2 + completed_bonus;

        // Primary attributed friend: highest plays on this track, then latest play, then user id.
        let primary_friend_id = info
            .by_friend
            .iter()
            .max_by(|(aid, a), (bid, b)| {
                a.plays
                    .cmp(&b.plays)
                    .then_with(|| a.latest_played_at.cmp(&b.latest_played_at))
                    .then_with(|| bid.cmp(aid))
            })
            .map(|(fid, _)| fid.clone())
            .unwrap_or_default();
        if primary_friend_id.is_empty() {
            continue;
        }
        let tie_hash = deterministic_week_tie_hash(&week_key, &track_id);
        ranked.push(RankedTrack {
            track_id,
            primary_friend_id,
            latest_played_at: info.latest_played_at,
            score,
            tie_hash,
        });
    }

    ranked.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.latest_played_at.cmp(&a.latest_played_at))
            .then_with(|| a.tie_hash.cmp(&b.tie_hash))
            .then_with(|| a.track_id.cmp(&b.track_id))
    });

    // Apply gentle per-friend diversity when multiple friends contributed so one heavy
    // listener does not push everyone else out of the top 25.
    let distinct_primaries: HashSet<&str> = ranked
        .iter()
        .map(|r| r.primary_friend_id.as_str())
        .collect();
    let selected: Vec<RankedTrack> = if distinct_primaries.len() <= 1 {
        ranked.into_iter().take(FRIENDS_MIX_MAX_TRACKS).collect()
    } else {
        let soft_cap = (FRIENDS_MIX_MAX_TRACKS / distinct_primaries.len()).max(5);
        let mut per_friend_counts: HashMap<String, usize> = HashMap::new();
        let mut chosen = Vec::with_capacity(FRIENDS_MIX_MAX_TRACKS);
        let mut overflow = Vec::new();
        for item in ranked {
            let count = per_friend_counts
                .entry(item.primary_friend_id.clone())
                .or_insert(0);
            if chosen.len() < FRIENDS_MIX_MAX_TRACKS && *count < soft_cap {
                *count += 1;
                chosen.push(item);
            } else {
                overflow.push(item);
            }
        }
        for item in overflow {
            if chosen.len() >= FRIENDS_MIX_MAX_TRACKS {
                break;
            }
            chosen.push(item);
        }
        chosen
    };

    let selected_ids: Vec<String> = selected.iter().map(|r| r.track_id.clone()).collect();
    let tracks_map = load_tracks_by_id(conn, crypto, viewer_id, &selected_ids)?;

    let mut items: Vec<MusicPlaylistItem> = Vec::with_capacity(selected.len());
    let mut contributor_names: Vec<String> = Vec::new();
    let mut seen_contributors: HashSet<String> = HashSet::new();
    let mut latest_ts: Option<String> = None;

    for entry in selected {
        let Some(track) = tracks_map.get(&entry.track_id).cloned() else {
            continue;
        };
        let added_by = friends_by_id.get(&entry.primary_friend_id).cloned();
        if let Some(ref friend) = added_by {
            if seen_contributors.insert(friend.id.clone()) {
                contributor_names.push(friend.display_name.clone());
            }
        }
        if latest_ts
            .as_deref()
            .is_none_or(|cur| entry.latest_played_at.as_str() > cur)
        {
            latest_ts = Some(entry.latest_played_at.clone());
        }
        items.push(MusicPlaylistItem {
            item_id: format!("friends_{week_key}_{}", entry.track_id),
            track,
            added_by,
            added_at: Some(entry.latest_played_at),
        });
    }

    let duration_ms: u64 = items.iter().filter_map(|i| i.track.duration_ms).sum();
    let art = items.iter().find_map(|i| i.track.art.clone());
    let summary = MusicPlaylistSummary {
        id: "mix:friends".to_string(),
        source: MusicPlaylistSource::Local,
        kind: MusicPlaylistKind::Mix,
        title: "Friends Mix".to_string(),
        description: format_contributors_description(&contributor_names),
        owner: Some("Friends".to_string()),
        art,
        cover_arts: Vec::new(),
        track_count: items.len() as u32,
        duration_ms: Some(duration_ms),
        folder_id: None,
        pinned: false,
        collaborative: false,
        can_edit: false,
        is_owner: false,
        revision: week_revision,
        updated_at: latest_ts.or_else(|| Some(now.to_rfc3339_opts(SecondsFormat::Millis, true))),
    };

    Ok(MusicPlaylistPage {
        playlist: summary,
        items,
        next_cursor: None,
        rules: None,
    })
}

async fn friends_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<MusicPlaylistPage>> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let crypto = state.crypto.clone();
    let page = tokio::task::spawn_blocking(move || -> ApiResult<MusicPlaylistPage> {
        let conn = db.conn()?;
        load_friends_playlist(&conn, &crypto, &uid)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    Ok(Json(page))
}

/// Playback calls this once a play has been counted, so friends' activity can update in real
/// time. Reads SQLite: call it from a blocking thread.
///
/// Respects `music_prefs.share_listening` and `users.tube_enabled` strictly: if the listener
/// opted out of sharing (or lacks music access), zero WebSocket events are emitted so timing
/// side-channels cannot leak private listening sessions.
pub fn on_play_recorded(state: &Arc<AppState>, user_id: &str) {
    if !state.music.is_enabled() {
        return;
    }
    let Ok(conn) = state.db.conn() else {
        tracing::warn!("on_play_recorded failed to acquire SQLite connection");
        return;
    };

    let now = Utc::now();
    let listener_row: Option<(i64, Option<String>, bool, Option<String>)> = conn
        .query_row(
            "SELECT COALESCE(u.tube_enabled, 1), mp.prefs_json,
                    b.user_id IS NOT NULL, b.banned_until
             FROM users u
             LEFT JOIN music_prefs mp ON mp.user_id = u.id
             LEFT JOIN user_bans b ON b.user_id = u.id
             WHERE u.id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get::<_, i64>(2)? != 0, r.get(3)?)),
        )
        .optional()
        .ok()
        .flatten();

    let Some((tube_enabled, prefs_json, has_ban, banned_until)) = listener_row else {
        return;
    };
    if tube_enabled == 0
        || is_actively_banned(has_ban, banned_until.as_deref(), now)
        || !prefs_allows_sharing(prefs_json.as_deref())
    {
        return;
    }

    let other_online_ids: Vec<String> = state
        .chat
        .online_users()
        .into_iter()
        .filter(|u| u.id != user_id)
        .map(|u| u.id)
        .collect();
    if other_online_ids.is_empty() {
        return;
    }

    for chunk in other_online_ids.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT id FROM users WHERE COALESCE(tube_enabled, 1) = 1 AND id IN ({placeholders})"
        );
        let Ok(mut stmt) = conn.prepare(&sql) else {
            return;
        };
        let Ok(rows) = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            r.get::<_, String>(0)
        }) else {
            return;
        };
        for uid in rows.flatten() {
            state
                .chat
                .send_to_user(&uid, WsServerEvent::MusicActivityChanged);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::build_router;
    use crate::config::Config;
    use crate::music::party::{PARTY_CODE_MAX_FAILS, PLAYLIST_INVITE_MAX_ATTEMPTS};
    use crate::music::store::{TrackMintInput, TrackSourceInput, TrackSourceKind};
    use axum::http::{header, HeaderValue};
    use futures::StreamExt;
    use mchub_models::{
        music_chat_media_id, music_media_item_href, LoginRequest, MediaKind, MediaRef,
        SessionResponse,
    };
    use mchub_models::{MusicAlbumRef, MusicArtistRef};
    use reqwest::StatusCode as ReqStatus;
    use std::net::SocketAddr;
    use std::time::Duration;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

    type WsStream = tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >;

    struct TestServer {
        addr: SocketAddr,
        origin: String,
        state: Arc<AppState>,
        _temp: tempfile::TempDir,
    }

    impl TestServer {
        fn url(&self, path: &str) -> String {
            format!("{}{path}", self.origin)
        }
    }

    async fn spawn_server(demo_mode: bool, music_enabled: bool) -> TestServer {
        let temp = tempfile::tempdir().expect("create tempdir");
        let data_dir = temp.path().join("data");
        let dist_dir = temp.path().join("dist");
        std::fs::create_dir_all(&data_dir).expect("create data_dir");
        std::fs::create_dir_all(&dist_dir).expect("create dist_dir");
        std::fs::write(dist_dir.join("index.html"), "<!doctype html><html></html>")
            .expect("write index.html");

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind listener");
        let addr = listener.local_addr().expect("local addr");
        let origin = format!("http://{addr}");

        let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
        config.public_origin = Some(origin.clone());
        config.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
        config.demo_mode = demo_mode;
        config.music.enabled = music_enabled;

        let state = AppState::new(config).expect("init AppState");
        let router = build_router(Arc::clone(&state));
        tokio::spawn(async move {
            axum::serve(
                listener,
                router.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .expect("serve test router");
        });

        TestServer {
            addr,
            origin,
            state,
            _temp: temp,
        }
    }

    fn http() -> reqwest::Client {
        reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("reqwest client")
    }

    fn extract_cookie(headers: &reqwest::header::HeaderMap) -> Option<String> {
        headers
            .get_all(reqwest::header::SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|s| s.split(';').next())
            .map(str::trim)
            .find(|first| first.starts_with("mchub_session="))
            .map(str::to_string)
    }

    async fn login(srv: &TestServer, username: &str, password: &str) -> (String, SessionResponse) {
        let resp = http()
            .post(srv.url("/api/hub/auth/login"))
            .header("Origin", &srv.origin)
            .json(&LoginRequest {
                username: username.to_string(),
                password: password.to_string(),
            })
            .send()
            .await
            .expect("login request");
        assert_eq!(resp.status(), ReqStatus::OK, "login failed for {username}");
        let cookie = extract_cookie(resp.headers()).expect("session cookie");
        let session: SessionResponse = resp.json().await.expect("session json");
        (cookie, session)
    }

    async fn connect_ws(srv: &TestServer, cookie: &str) -> WsStream {
        let ws_url = format!("ws://{}/api/hub/ws", srv.addr);
        let mut req = ws_url.into_client_request().expect("ws request");
        req.headers_mut()
            .insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
        req.headers_mut()
            .insert(header::ORIGIN, HeaderValue::from_str(&srv.origin).unwrap());
        let (ws, _) = tokio_tungstenite::connect_async(req)
            .await
            .expect("connect ws");
        ws
    }

    async fn wait_for_ws_event<F>(ws: &mut WsStream, mut pred: F) -> WsServerEvent
    where
        F: FnMut(&WsServerEvent) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let Ok(Some(Ok(msg))) = tokio::time::timeout(remaining, ws.next()).await else {
                break;
            };
            if let WsMsg::Text(txt) = msg {
                if let Ok(ev) = serde_json::from_str::<WsServerEvent>(&txt) {
                    if pred(&ev) {
                        return ev;
                    }
                }
            }
        }
        panic!("timed out waiting for expected WebSocket event");
    }

    async fn assert_no_ws_event<F>(ws: &mut WsStream, wait_ms: u64, mut forbidden: F)
    where
        F: FnMut(&WsServerEvent) -> bool,
    {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, ws.next()).await {
                Ok(Some(Ok(WsMsg::Text(txt)))) => {
                    if let Ok(ev) = serde_json::from_str::<WsServerEvent>(&txt) {
                        assert!(
                            !forbidden(&ev),
                            "received unexpected WebSocket event: {ev:?}"
                        );
                    }
                }
                Ok(Some(Ok(_))) => {}
                _ => break,
            }
        }
    }

    fn sample_entry(entry_id: &str, track_ref: &str, title: &str) -> MusicQueueEntry {
        MusicQueueEntry {
            entry_id: entry_id.into(),
            track: MusicTrack {
                track_ref: track_ref.into(),
                title: title.into(),
                duration_ms: Some(180_000),
                ..Default::default()
            },
            source: "test".into(),
        }
    }

    #[tokio::test]
    async fn too_many_songs_for_a_room_are_refused_before_they_are_loaded() {
        let srv = spawn_server(true, true).await;
        let (cookie, _) = login(&srv, "alex", "demo").await;
        let one = sample_entry("q1", "trk_demo_001", "Beacon Over West Pier");
        for (count, expected) in [
            (MUSIC_QUEUE_MAX_ITEMS, ReqStatus::NOT_FOUND),
            (MUSIC_QUEUE_MAX_ITEMS + 1, ReqStatus::BAD_REQUEST),
        ] {
            // There is no such room, which only shows once the songs are loaded.
            let resp = http()
                .post(srv.url("/api/hub/music/parties/ABCDEF/control"))
                .header("Cookie", &cookie)
                .header("Origin", &srv.origin)
                .json(&json!({ "action": "queue_add", "entries": vec![one.clone(); count] }))
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), expected);
        }
    }

    #[tokio::test]
    async fn three_user_listen_together_ws_sync_controls_handoff_and_teardown() {
        let srv = spawn_server(true, true).await;
        let client = http();

        let (admin_cookie, admin_sess) = login(&srv, "admin", "admin").await;
        let (alex_cookie, alex_sess) = login(&srv, "alex", "demo").await;
        let (sam_cookie, sam_sess) = login(&srv, "sam", "demo").await;

        let mut admin_ws = connect_ws(&srv, &admin_cookie).await;
        let mut alex_ws = connect_ws(&srv, &alex_cookie).await;
        let mut sam_ws = connect_ws(&srv, &sam_cookie).await;
        // Let all 3 WS connections register in ChatHub.
        tokio::time::sleep(Duration::from_millis(80)).await;

        // 1. Admin creates a Listen Together room with a 2-song queue.
        let create_resp = client
            .post(srv.url("/api/hub/music/parties"))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPartyCreateRequest {
                queue: vec![
                    sample_entry("q1", "trk_demo_001", "Beacon Over West Pier"),
                    sample_entry("q2", "trk_demo_002", "Harbor Static"),
                ],
                current_index: 0,
                position_ms: 5_000,
                shared_controls: false,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(create_resp.status(), ReqStatus::CREATED);
        let room: MusicPartyRoom = create_resp.json().await.unwrap();
        assert_eq!(room.host_user_id, admin_sess.user.id);
        assert!(room.is_paused);
        assert_eq!(room.revision, 1);

        wait_for_ws_event(&mut admin_ws, |ev| {
            matches!(ev, WsServerEvent::MusicPartyUpdated { code, revision: 1, .. } if code == &room.code)
        })
        .await;

        // Non-participants cannot enumerate private rooms via GET /parties.
        let alex_rooms: Vec<MusicPartyRoom> = client
            .get(srv.url("/api/hub/music/parties"))
            .header("Cookie", &alex_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(alex_rooms.is_empty());

        // Non-participant cannot send controls.
        let stranger_ctrl = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/control", room.code)))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "action": "play" }))
            .send()
            .await
            .unwrap();
        assert_eq!(stranger_ctrl.status(), ReqStatus::FORBIDDEN);

        // 2. Alex joins -> both Admin and Alex receive WS update; Sam does not.
        let join_alex = client
            .post(srv.url(&format!(
                "/api/hub/music/parties/{}/join",
                room.code.to_lowercase()
            )))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(join_alex.status(), ReqStatus::OK);
        let after_alex: MusicPartyRoom = join_alex.json().await.unwrap();
        assert_eq!(after_alex.participants.len(), 2);

        for ws in [&mut admin_ws, &mut alex_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPartyUpdated { code, revision, .. } if code == &room.code && *revision == after_alex.revision)
            })
            .await;
        }
        assert_no_ws_event(
            &mut sam_ws,
            120,
            |ev| matches!(ev, WsServerEvent::MusicPartyUpdated { code, .. } if code == &room.code),
        )
        .await;

        // Guest Alex cannot control while shared_controls == false.
        let denied = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/control", room.code)))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "action": "play" }))
            .send()
            .await
            .unwrap();
        assert_eq!(denied.status(), ReqStatus::FORBIDDEN);

        // 3. Admin plays -> both receive update, then time elapses before Sam joins late.
        let play_resp = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/control", room.code)))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "action": "play", "position_ms": 12_000 }))
            .send()
            .await
            .unwrap();
        assert_eq!(play_resp.status(), ReqStatus::OK);
        let playing: MusicPartyRoom = play_resp.json().await.unwrap();
        assert!(!playing.is_paused);
        assert_eq!(playing.position_ms, 12_000);

        for ws in [&mut admin_ws, &mut alex_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPartyUpdated { code, revision, .. } if code == &room.code && *revision == playing.revision)
            })
            .await;
        }

        // Wait 120ms so Sam's late join clearly projects forward past 12_000ms.
        tokio::time::sleep(Duration::from_millis(120)).await;
        let join_sam = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/join", room.code)))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(join_sam.status(), ReqStatus::OK);
        let after_sam: MusicPartyRoom = join_sam.json().await.unwrap();
        assert_eq!(after_sam.participants.len(), 3);
        assert!(
            after_sam.position_ms >= 12_080,
            "late joiner should land in sync, got {}ms",
            after_sam.position_ms
        );

        // All 3 participants receive the join broadcast.
        for ws in [&mut admin_ws, &mut alex_ws, &mut sam_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPartyUpdated { code, revision, .. } if code == &room.code && *revision == after_sam.revision)
            })
            .await;
        }

        // Idempotent reconnect by Sam does not bump revision.
        let rejoin_sam: MusicPartyRoom = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/join", room.code)))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(rejoin_sam.revision, after_sam.revision);

        // 4. Host enables shared_controls; Alex adds a song & reorders; all 3 WS receive it.
        let toggle_resp = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/control", room.code)))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "action": "toggle_shared_controls", "shared_controls": true }))
            .send()
            .await
            .unwrap();
        assert_eq!(toggle_resp.status(), ReqStatus::OK);

        // Alex still cannot toggle shared_controls (host-only).
        let alex_toggle = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/control", room.code)))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "action": "toggle_shared_controls", "shared_controls": false }))
            .send()
            .await
            .unwrap();
        assert_eq!(alex_toggle.status(), ReqStatus::FORBIDDEN);

        // Alex adds a track to the shared queue (with sparse local track_ref -> hydrated from DB!).
        let add_resp = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/control", room.code)))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({
                "action": "queue_add",
                "entry": {
                    "entry_id": "q3",
                    "track": { "ref": "trk_demo_003", "title": "" },
                    "source": "library"
                }
            }))
            .send()
            .await
            .unwrap();
        assert_eq!(add_resp.status(), ReqStatus::OK);
        let after_add: MusicPartyRoom = add_resp.json().await.unwrap();
        assert_eq!(after_add.queue.len(), 3);
        assert_ne!(after_add.queue[2].track.title, "Untitled Track");

        for ws in [&mut admin_ws, &mut alex_ws, &mut sam_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPartyUpdated { code, revision, .. } if code == &room.code && *revision == after_add.revision)
            })
            .await;
        }

        // 5. Admin leaves -> host transfers cleanly to Alex; all 3 WS notified.
        let leave_resp = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/leave", room.code)))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(leave_resp.status(), ReqStatus::OK);
        let leave_json: Value = leave_resp.json().await.unwrap();
        assert_eq!(leave_json["left"], true);
        let handoff_room: MusicPartyRoom =
            serde_json::from_value(leave_json["room"].clone()).unwrap();
        assert_eq!(handoff_room.host_user_id, alex_sess.user.id);
        assert_eq!(handoff_room.participants.len(), 2);

        for ws in [&mut admin_ws, &mut alex_ws, &mut sam_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPartyUpdated { code, revision, .. } if code == &room.code && *revision == handoff_room.revision)
            })
            .await;
        }

        // 6. Alex signs out -> removed cleanly, host transfers to Sam, Sam's WS receives update.
        let logout_resp = client
            .post(srv.url("/api/hub/auth/logout"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(logout_resp.status(), ReqStatus::OK);

        let ev = wait_for_ws_event(&mut sam_ws, |ev| {
            if let WsServerEvent::MusicPartyUpdated {
                code, room_json, ..
            } = ev
            {
                if code == &room.code {
                    if let Ok(r) = serde_json::from_str::<MusicPartyRoom>(room_json) {
                        return r.host_user_id == sam_sess.user.id && r.participants.len() == 1;
                    }
                }
            }
            false
        })
        .await;
        assert!(matches!(ev, WsServerEvent::MusicPartyUpdated { .. }));

        // 7. Admin bans Sam -> Sam is evicted cleanly and room pauses with 0 participants.
        let ban_resp = client
            .post(srv.url("/api/hub/admin/bans"))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({
                "user_id": sam_sess.user.id,
                "reason": "Party teardown test"
            }))
            .send()
            .await
            .unwrap();
        assert!(
            ban_resp.status().is_success(),
            "ban failed: {}",
            ban_resp.status()
        );

        let final_room = srv.state.music.party.get_room(&room.code).unwrap();
        assert!(final_room.participants.is_empty());
        assert!(final_room.is_paused);

        let banned_rejoin = client
            .post(srv.url(&format!("/api/hub/music/parties/{}/join", room.code)))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert!(
            banned_rejoin.status() == ReqStatus::UNAUTHORIZED
                || banned_rejoin.status() == ReqStatus::FORBIDDEN,
            "banned user must not rejoin party, got {}",
            banned_rejoin.status()
        );
    }

    #[tokio::test]
    async fn collaborative_playlist_invites_roles_permissions_and_ws_updates() {
        let srv = spawn_server(true, true).await;
        let client = http();

        let (admin_cookie, admin_sess) = login(&srv, "admin", "admin").await;
        let (alex_cookie, alex_sess) = login(&srv, "alex", "demo").await;
        let (sam_cookie, sam_sess) = login(&srv, "sam", "demo").await;

        let mut admin_ws = connect_ws(&srv, &admin_cookie).await;
        let mut alex_ws = connect_ws(&srv, &alex_cookie).await;
        let mut sam_ws = connect_ws(&srv, &sam_cookie).await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        let pl_id = "pl_demo-admin_coding";
        let smart_id = "pl_demo-admin_smart_favs";

        // Smart playlist cannot become collaborative.
        let smart_resp = client
            .post(srv.url(&format!("/api/hub/music/playlists/{smart_id}/invite")))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(smart_resp.status(), ReqStatus::BAD_REQUEST);

        // Stranger (Alex) gets 404 on every playlist social endpoint (cannot probe playlist IDs).
        for (method, path, body) in [
            (
                reqwest::Method::GET,
                format!("/api/hub/music/playlists/{pl_id}/members"),
                None,
            ),
            (
                reqwest::Method::GET,
                format!("/api/hub/music/playlists/{pl_id}/invite"),
                None,
            ),
            (
                reqwest::Method::POST,
                format!("/api/hub/music/playlists/{pl_id}/invite"),
                None,
            ),
            (
                reqwest::Method::DELETE,
                format!("/api/hub/music/playlists/{pl_id}/invite"),
                None,
            ),
            (
                reqwest::Method::PATCH,
                format!(
                    "/api/hub/music/playlists/{pl_id}/members/{}",
                    admin_sess.user.id
                ),
                Some(json!({ "role": "viewer" })),
            ),
            (
                reqwest::Method::DELETE,
                format!(
                    "/api/hub/music/playlists/{pl_id}/members/{}",
                    admin_sess.user.id
                ),
                None,
            ),
        ] {
            let mut req = client
                .request(method, srv.url(&path))
                .header("Cookie", &alex_cookie)
                .header("Origin", &srv.origin);
            if let Some(b) = body {
                req = req.json(&b);
            }
            let r = req.send().await.unwrap();
            assert_eq!(r.status(), ReqStatus::NOT_FOUND, "expected 404 on {path}");
        }

        // Owner has no invite yet -> GET /invite is 404.
        let no_inv = client
            .get(srv.url(&format!("/api/hub/music/playlists/{pl_id}/invite")))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(no_inv.status(), ReqStatus::NOT_FOUND);

        // Owner creates invite (empty body -> default 7d expiry, 12-char code).
        let inv1: MusicPlaylistInviteResponse = client
            .post(srv.url(&format!("/api/hub/music/playlists/{pl_id}/invite")))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(inv1.playlist_id, pl_id);
        assert_eq!(inv1.invite_code.len(), INVITE_CODE_LEN);
        assert_eq!(inv1.join_path, format!("/music/join/{}", inv1.invite_code));
        assert!(inv1.expires_at.is_some());

        // GET /invite returns the same active invite without rotating.
        let got_inv: MusicPlaylistInviteResponse = client
            .get(srv.url(&format!("/api/hub/music/playlists/{pl_id}/invite")))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(got_inv, inv1);

        // Alex joins with code -> Admin & Alex receive MusicPlaylistChanged; Alex receives MusicLibraryChanged.
        let joined_alex: MusicPlaylistSummary = client
            .post(srv.url(&format!(
                "/api/hub/music/playlists/join/{}",
                inv1.invite_code.to_lowercase()
            )))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(joined_alex.id, pl_id);
        assert!(joined_alex.collaborative);
        assert!(joined_alex.can_edit);

        for ws in [&mut admin_ws, &mut alex_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPlaylistChanged { playlist_id, revision } if playlist_id == pl_id && *revision == joined_alex.revision)
            })
            .await;
        }

        // Editor (Alex) can list members, but gets 403 on owner-only endpoints.
        let members: Vec<MusicPlaylistMember> = client
            .get(srv.url(&format!("/api/hub/music/playlists/{pl_id}/members")))
            .header("Cookie", &alex_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].user.id, admin_sess.user.id);
        assert_eq!(members[0].role, "owner");
        assert_eq!(members[1].user.id, alex_sess.user.id);
        assert_eq!(members[1].role, "editor");

        for (method, path, body) in [
            (
                reqwest::Method::GET,
                format!("/api/hub/music/playlists/{pl_id}/invite"),
                None,
            ),
            (
                reqwest::Method::POST,
                format!("/api/hub/music/playlists/{pl_id}/invite"),
                None,
            ),
            (
                reqwest::Method::DELETE,
                format!("/api/hub/music/playlists/{pl_id}/invite"),
                None,
            ),
            (
                reqwest::Method::PATCH,
                format!(
                    "/api/hub/music/playlists/{pl_id}/members/{}",
                    admin_sess.user.id
                ),
                Some(json!({ "role": "viewer" })),
            ),
            (
                reqwest::Method::DELETE,
                format!(
                    "/api/hub/music/playlists/{pl_id}/members/{}",
                    admin_sess.user.id
                ),
                None,
            ),
        ] {
            let mut req = client
                .request(method, srv.url(&path))
                .header("Cookie", &alex_cookie)
                .header("Origin", &srv.origin);
            if let Some(b) = body {
                req = req.json(&b);
            }
            let r = req.send().await.unwrap();
            assert_eq!(
                r.status(),
                ReqStatus::FORBIDDEN,
                "editor must get 403 on {path}"
            );
        }

        // Owner rotates invite with 24h TTL -> old code immediately stops working.
        let inv2: MusicPlaylistInviteResponse = client
            .post(srv.url(&format!("/api/hub/music/playlists/{pl_id}/invite")))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "rotate": true, "expires_in_hours": 24 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_ne!(inv2.invite_code, inv1.invite_code);

        let old_code_resp = client
            .post(srv.url(&format!(
                "/api/hub/music/playlists/join/{}",
                inv1.invite_code
            )))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(old_code_resp.status(), ReqStatus::NOT_FOUND);

        // Sam joins with rotated code -> all 3 members receive MusicPlaylistChanged.
        let joined_sam: MusicPlaylistSummary = client
            .post(srv.url(&format!(
                "/api/hub/music/playlists/join/{}",
                inv2.invite_code
            )))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        for ws in [&mut admin_ws, &mut alex_ws, &mut sam_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPlaylistChanged { playlist_id, revision } if playlist_id == pl_id && *revision == joined_sam.revision)
            })
            .await;
        }

        // Owner demotes Sam to viewer; verify role change via require_playlist_role & WS.
        let patch_resp = client
            .patch(srv.url(&format!(
                "/api/hub/music/playlists/{pl_id}/members/{}",
                sam_sess.user.id
            )))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "role": "viewer" }))
            .send()
            .await
            .unwrap();
        assert_eq!(patch_resp.status(), ReqStatus::OK);
        let updated_sam: MusicPlaylistMember = patch_resp.json().await.unwrap();
        assert_eq!(updated_sam.role, "viewer");
        {
            let conn = srv.state.db.conn().unwrap();
            assert_eq!(
                require_playlist_role(&conn, &sam_sess.user.id, pl_id, PlaylistRole::Viewer)
                    .unwrap(),
                PlaylistRole::Viewer
            );
            assert!(matches!(
                require_playlist_role(&conn, &sam_sess.user.id, pl_id, PlaylistRole::Editor),
                Err(ApiError::Forbidden(_))
            ));
        }

        // The demotion withdrew the link Sam had used; the owner creates a new one.
        let inv3: MusicPlaylistInviteResponse = client
            .post(srv.url(&format!("/api/hub/music/playlists/{pl_id}/invite")))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "expires_in_hours": 24 }))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_ne!(inv3.invite_code, inv2.invite_code);

        // Expired invite returns 410 invite_expired and hides GET /invite.
        {
            let conn = srv.state.db.conn().unwrap();
            let expired = (Utc::now() - ChronoDuration::hours(2))
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            conn.execute(
                "UPDATE music_playlists SET invite_expires_at = ?2 WHERE id = ?1",
                params![pl_id, &expired],
            )
            .unwrap();
        }
        assert_eq!(
            client
                .get(srv.url(&format!("/api/hub/music/playlists/{pl_id}/invite")))
                .header("Cookie", &admin_cookie)
                .send()
                .await
                .unwrap()
                .status(),
            ReqStatus::NOT_FOUND
        );
        let exp_join = client
            .post(srv.url(&format!(
                "/api/hub/music/playlists/join/{}",
                inv3.invite_code
            )))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(exp_join.status(), ReqStatus::GONE);
        let exp_body: Value = exp_join.json().await.unwrap();
        assert_eq!(exp_body["code"], "invite_expired");

        // Owner revokes invite cleanly.
        let revoke = client
            .delete(srv.url(&format!("/api/hub/music/playlists/{pl_id}/invite")))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(revoke.status(), ReqStatus::OK);

        // Sam leaves playlist; all 3 notified; Sam loses access immediately.
        let sam_leave = client
            .delete(srv.url(&format!(
                "/api/hub/music/playlists/{pl_id}/members/{}",
                sam_sess.user.id
            )))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(sam_leave.status(), ReqStatus::OK);
        let sam_leave_json: Value = sam_leave.json().await.unwrap();
        let leave_rev = sam_leave_json["revision"].as_i64().unwrap();
        for ws in [&mut admin_ws, &mut alex_ws, &mut sam_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPlaylistChanged { playlist_id, revision } if playlist_id == pl_id && *revision == leave_rev)
            })
            .await;
        }
        assert_eq!(
            client
                .get(srv.url(&format!("/api/hub/music/playlists/{pl_id}/members")))
                .header("Cookie", &sam_cookie)
                .send()
                .await
                .unwrap()
                .status(),
            ReqStatus::NOT_FOUND
        );

        // Owner cannot leave own playlist.
        let owner_leave = client
            .delete(srv.url(&format!(
                "/api/hub/music/playlists/{pl_id}/members/{}",
                admin_sess.user.id
            )))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(owner_leave.status(), ReqStatus::BAD_REQUEST);

        // Owner removes Alex; both notified; Alex loses access immediately.
        let remove_alex = client
            .delete(srv.url(&format!(
                "/api/hub/music/playlists/{pl_id}/members/{}",
                alex_sess.user.id
            )))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(remove_alex.status(), ReqStatus::OK);
        let link: Option<String> = srv
            .state
            .db
            .conn()
            .unwrap()
            .query_row(
                "SELECT invite_code FROM music_playlists WHERE id = ?1",
                params![&pl_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(link, None, "the old link must not let Alex back in");
        let rm_rev = remove_alex.json::<Value>().await.unwrap()["revision"]
            .as_i64()
            .unwrap();
        for ws in [&mut admin_ws, &mut alex_ws] {
            wait_for_ws_event(ws, |ev| {
                matches!(ev, WsServerEvent::MusicPlaylistChanged { playlist_id, revision } if playlist_id == pl_id && *revision == rm_rev)
            })
            .await;
        }
        assert_eq!(
            client
                .get(srv.url(&format!("/api/hub/music/playlists/{pl_id}/members")))
                .header("Cookie", &alex_cookie)
                .send()
                .await
                .unwrap()
                .status(),
            ReqStatus::NOT_FOUND
        );
    }

    #[tokio::test]
    async fn invite_and_party_code_guessing_is_rate_limited() {
        let srv = spawn_server(true, true).await;
        let client = http();
        let (alex_cookie, _) = login(&srv, "alex", "demo").await;
        let (sam_cookie, _) = login(&srv, "sam", "demo").await;

        // 1. Playlist invite guessing hits 429 after PLAYLIST_INVITE_MAX_ATTEMPTS.
        for i in 0..PLAYLIST_INVITE_MAX_ATTEMPTS {
            let r = client
                .post(srv.url(&format!("/api/hub/music/playlists/join/BADCODE{i:05}")))
                .header("Cookie", &alex_cookie)
                .header("Origin", &srv.origin)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), ReqStatus::NOT_FOUND, "attempt {i}");
        }
        // Even a valid code (`ROAD26`) is blocked for Alex once throttled.
        let throttled = client
            .post(srv.url("/api/hub/music/playlists/join/ROAD26"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(throttled.status(), ReqStatus::TOO_MANY_REQUESTS);

        // Sam is isolated from Alex's limiter and can still join `ROAD26`.
        let sam_ok = client
            .post(srv.url("/api/hub/music/playlists/join/ROAD26"))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(sam_ok.status(), ReqStatus::OK);

        // 2. Party code guessing hits 429 after PARTY_CODE_MAX_FAILS.
        for i in 0..PARTY_CODE_MAX_FAILS {
            let code = format!("ZZZ{:03}", i + 100);
            let r = client
                .get(srv.url(&format!("/api/hub/music/parties/{code}")))
                .header("Cookie", &alex_cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(r.status(), ReqStatus::NOT_FOUND, "party guess {i}");
        }
        let party_throttled = client
            .post(srv.url("/api/hub/music/parties/ZZZ999/join"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(party_throttled.status(), ReqStatus::TOO_MANY_REQUESTS);
    }

    #[tokio::test]
    async fn friends_privacy_opt_out_leaks_nothing_anywhere() {
        let srv = spawn_server(true, true).await;
        let client = http();

        let (admin_cookie, admin_sess) = login(&srv, "admin", "admin").await;
        let (alex_cookie, alex_sess) = login(&srv, "alex", "demo").await;
        let (sam_cookie, sam_sess) = login(&srv, "sam", "demo").await;

        let mut admin_ws = connect_ws(&srv, &admin_cookie).await;
        let mut alex_ws = connect_ws(&srv, &alex_cookie).await;
        let mut sam_ws = connect_ws(&srv, &sam_cookie).await;
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Mint a unique track played EXCLUSIVELY by Alex (20 seconds ago, 5 plays).
        let secret_tid = srv
            .state
            .music
            .store
            .resolve_or_mint(&TrackMintInput {
                preferred_id: Some("trk_alex_secret_only".into()),
                title: "Alex Private Demo Song".into(),
                artists: vec![MusicArtistRef {
                    id: Some("art_secret_1".into()),
                    name: "Secret Artist".into(),
                }],
                duration_ms: Some(195_000),
                sources: vec![TrackSourceInput {
                    video_id: "SecretVid01".into(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(195_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        {
            let conn = srv.state.db.conn().unwrap();
            for i in 0..5i64 {
                let played_at = (Utc::now() - ChronoDuration::seconds(20 + i * 5))
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                conn.execute(
                    "INSERT INTO music_plays (user_id, track_id, played_at, ms_played, completed)
                     VALUES (?1, ?2, ?3, 195000, 1)",
                    params![&alex_sess.user.id, &secret_tid, &played_at],
                )
                .unwrap();
            }
        }

        // Before opt-out: Alex appears in Friends activity (listening_now) & Friends playlist.
        let act_before: Vec<MusicFriendActivity> = client
            .get(srv.url("/api/hub/music/friends/activity"))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            !act_before.iter().any(|a| a.user.id == admin_sess.user.id),
            "viewer must never appear in their own friends activity"
        );
        let alex_act = act_before
            .iter()
            .find(|a| a.user.id == alex_sess.user.id)
            .expect("Alex should appear before opt-out");
        assert!(alex_act.listening_now);
        assert_eq!(alex_act.track.track_ref, secret_tid);

        let pl_before: MusicPlaylistPage = client
            .get(srv.url("/api/hub/music/friends/playlist"))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(pl_before
            .items
            .iter()
            .any(|i| i.track.track_ref == secret_tid));
        assert!(pl_before.items.iter().any(|i| i
            .added_by
            .as_ref()
            .is_some_and(|u| u.id == alex_sess.user.id)));

        // Before opt-out: on_play_recorded notifies Admin & Sam, NOT Alex.
        on_play_recorded(&srv.state, &alex_sess.user.id);
        wait_for_ws_event(&mut admin_ws, |ev| {
            matches!(ev, WsServerEvent::MusicActivityChanged)
        })
        .await;
        wait_for_ws_event(&mut sam_ws, |ev| {
            matches!(ev, WsServerEvent::MusicActivityChanged)
        })
        .await;
        assert_no_ws_event(&mut alex_ws, 120, |ev| {
            matches!(ev, WsServerEvent::MusicActivityChanged)
        })
        .await;

        // Alex opts out via music_prefs (share_listening = false).
        {
            let conn = srv.state.db.conn().unwrap();
            let prefs = MusicPrefs {
                share_listening: false,
                ..MusicPrefs::default()
            };
            conn.execute(
                "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at)
                 VALUES (?1, ?2, 2, ?3)
                 ON CONFLICT(user_id) DO UPDATE SET
                     prefs_json = excluded.prefs_json,
                     revision = excluded.revision,
                     updated_at = excluded.updated_at",
                params![
                    &alex_sess.user.id,
                    serde_json::to_string(&prefs).unwrap(),
                    now_iso()
                ],
            )
            .unwrap();
        }

        // Immediately after opt-out: ZERO trace of Alex in activity, playlist, description, or WS.
        let act_after: Vec<MusicFriendActivity> = client
            .get(srv.url("/api/hub/music/friends/activity"))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            !act_after.iter().any(|a| a.user.id == alex_sess.user.id),
            "opted-out user must not appear in friends/activity"
        );
        assert!(
            !act_after.iter().any(|a| a.track.track_ref == secret_tid),
            "opted-out user's private track must not leak in friends/activity"
        );

        let pl_after: MusicPlaylistPage = client
            .get(srv.url("/api/hub/music/friends/playlist"))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            !pl_after
                .items
                .iter()
                .any(|i| i.track.track_ref == secret_tid),
            "opted-out user's exclusive track must not leak into friends/playlist"
        );
        assert!(
            !pl_after.items.iter().any(|i| i
                .added_by
                .as_ref()
                .is_some_and(|u| u.id == alex_sess.user.id)),
            "opted-out user must not appear in added_by"
        );
        assert!(
            !pl_after.playlist.description.contains("Alex"),
            "opted-out user must not be named in playlist description: {}",
            pl_after.playlist.description
        );

        // on_play_recorded for opted-out user emits ZERO WS notifications (no timing leak).
        on_play_recorded(&srv.state, &alex_sess.user.id);
        assert_no_ws_event(&mut admin_ws, 150, |ev| {
            matches!(ev, WsServerEvent::MusicActivityChanged)
        })
        .await;
        assert_no_ws_event(&mut sam_ws, 150, |ev| {
            matches!(ev, WsServerEvent::MusicActivityChanged)
        })
        .await;

        // Corrupt prefs_json on Sam fails closed (hides Sam everywhere too).
        {
            let conn = srv.state.db.conn().unwrap();
            conn.execute(
                "UPDATE music_prefs SET prefs_json = '{corrupt' WHERE user_id = ?1",
                params![&sam_sess.user.id],
            )
            .unwrap();
        }
        let act_empty: Vec<MusicFriendActivity> = client
            .get(srv.url("/api/hub/music/friends/activity"))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(act_empty.is_empty());

        let pl_empty: MusicPlaylistPage = client
            .get(srv.url("/api/hub/music/friends/playlist"))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(pl_empty.items.is_empty());
        assert_eq!(pl_empty.playlist.track_count, 0);
        assert_eq!(pl_empty.playlist.duration_ms, Some(0));
    }

    #[tokio::test]
    async fn real_social_code_runs_in_non_demo_mode_and_chat_music_share_works() {
        let srv = spawn_server(false, true).await;
        let client = http();

        // Seed two non-demo users, sessions, a track, a play, and a playlist directly in SQLite.
        let now = now_iso();
        {
            let conn = srv.state.db.conn().unwrap();
            for (uid, uname, dname) in [("u_alice", "alice", "Alice"), ("u_bob", "bob", "Bob")] {
                conn.execute(
                    "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 0, 'avatar-tag-1', ?4, ?4)",
                    params![uid, uname, dname, &now],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO music_playlists (id, user_id, kind, title, description, collaborative, revision, created_at, updated_at)
                 VALUES ('pl_live_1', 'u_alice', 'user', 'Live Road Mix', '', 0, 1, ?1, ?1)",
                params![&now],
            )
            .unwrap();
        }

        let tid = srv
            .state
            .music
            .store
            .resolve_or_mint(&TrackMintInput {
                preferred_id: Some("trk_live_0001".into()),
                title: "Neon Highway".into(),
                artists: vec![MusicArtistRef {
                    id: Some("art_live_1".into()),
                    name: "Signal Wave".into(),
                }],
                album: Some(MusicAlbumRef {
                    id: Some("alb_live_1".into()),
                    name: "Night Drive".into(),
                }),
                duration_ms: Some(215_000),
                sources: vec![TrackSourceInput {
                    video_id: "LiveVid0001".into(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(215_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();

        {
            let conn = srv.state.db.conn().unwrap();
            conn.execute(
                "INSERT INTO music_plays (user_id, track_id, played_at, ms_played, completed)
                 VALUES ('u_bob', ?1, ?2, 215000, 1)",
                params![&tid, &now],
            )
            .unwrap();
        }

        let alice_tok = "tok_alice_live_0123456789abcdef";
        let bob_tok = "tok_bob_live_0123456789abcdef00";
        let exp = (Utc::now() + ChronoDuration::days(1)).to_rfc3339_opts(SecondsFormat::Secs, true);
        let auth_enc = srv.state.crypto.encrypt_str("dummy-jf-token").unwrap();
        for (uid, tok) in [("u_alice", alice_tok), ("u_bob", bob_tok)] {
            let hash = crate::crypto::Crypto::hash_token(tok);
            srv.state
                .db
                .create_session(
                    &hash,
                    uid,
                    &auth_enc,
                    "test-device-1",
                    None,
                    None,
                    None,
                    None,
                    &exp,
                    Some("test-agent"),
                    None,
                )
                .unwrap();
        }
        let alice_cookie = format!("mchub_session={alice_tok}");
        let bob_cookie = format!("mchub_session={bob_tok}");

        let mut alice_ws = connect_ws(&srv, &alice_cookie).await;
        tokio::time::sleep(Duration::from_millis(60)).await;

        // 1. Default user (Bob has NO music_prefs row) is OPT-IN and MUST leak nothing anywhere.
        let act_default: Vec<MusicFriendActivity> = client
            .get(srv.url("/api/hub/music/friends/activity"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(
            act_default.is_empty(),
            "default user without prefs row must not appear in friends/activity"
        );
        let mix_default: MusicPlaylistPage = client
            .get(srv.url("/api/hub/music/friends/playlist"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(mix_default.items.is_empty());
        assert_eq!(mix_default.playlist.track_count, 0);
        assert_eq!(mix_default.playlist.duration_ms, Some(0));
        assert!(mix_default.playlist.art.is_none());
        assert!(!mix_default.playlist.description.contains("Bob"));
        on_play_recorded(&srv.state, "u_bob");
        assert_no_ws_event(&mut alice_ws, 120, |ev| {
            matches!(ev, WsServerEvent::MusicActivityChanged)
        })
        .await;

        // 2. A music_prefs row WITHOUT the `share_listening` field also defaults to NOT sharing.
        {
            let conn = srv.state.db.conn().unwrap();
            conn.execute(
                "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at)
                 VALUES ('u_bob', '{}', 1, ?1)",
                params![&now],
            )
            .unwrap();
        }
        let act_missing_field: Vec<MusicFriendActivity> = client
            .get(srv.url("/api/hub/music/friends/activity"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(act_missing_field.is_empty());
        let mix_missing_field: MusicPlaylistPage = client
            .get(srv.url("/api/hub/music/friends/playlist"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(mix_missing_field.items.is_empty());

        // 3. Bob opts IN (`share_listening: true`). Alice has STILL not opted in, yet Alice can
        //    see Bob's listening because viewing friends does not depend on sharing.
        {
            let conn = srv.state.db.conn().unwrap();
            let bob_prefs = MusicPrefs {
                share_listening: true,
                ..MusicPrefs::default()
            };
            conn.execute(
                "UPDATE music_prefs SET prefs_json = ?1, revision = 2, updated_at = ?2
                 WHERE user_id = 'u_bob'",
                params![serde_json::to_string(&bob_prefs).unwrap(), &now],
            )
            .unwrap();
        }

        let activity: Vec<MusicFriendActivity> = client
            .get(srv.url("/api/hub/music/friends/activity"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(activity.len(), 1);
        assert_eq!(activity[0].user.username, "bob");
        assert!(activity[0].user.has_avatar);
        assert_eq!(
            activity[0].user.avatar_url.as_deref(),
            Some("/api/hub/users/u_bob/avatar")
        );
        assert!(activity[0].listening_now);
        assert_eq!(activity[0].track.track_ref, tid);

        let mix: MusicPlaylistPage = client
            .get(srv.url("/api/hub/music/friends/playlist"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(mix.items.len(), 1);
        assert_eq!(mix.playlist.track_count, 1);
        assert_eq!(mix.items[0].track.track_ref, tid);
        assert_eq!(
            mix.items[0].added_by.as_ref().map(|u| u.id.as_str()),
            Some("u_bob")
        );
        assert!(mix.playlist.description.contains("Bob"));

        on_play_recorded(&srv.state, "u_bob");
        wait_for_ws_event(&mut alice_ws, |ev| {
            matches!(ev, WsServerEvent::MusicActivityChanged)
        })
        .await;

        // 4. Bob turns sharing OFF again -> immediately disappears from every surface including
        //    the already-generated Friends playlist, counts, artwork, description, and WS events.
        {
            let conn = srv.state.db.conn().unwrap();
            let bob_off = MusicPrefs {
                share_listening: false,
                ..MusicPrefs::default()
            };
            conn.execute(
                "UPDATE music_prefs SET prefs_json = ?1, revision = 3, updated_at = ?2
                 WHERE user_id = 'u_bob'",
                params![serde_json::to_string(&bob_off).unwrap(), &now],
            )
            .unwrap();
        }
        let act_off: Vec<MusicFriendActivity> = client
            .get(srv.url("/api/hub/music/friends/activity"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(act_off.is_empty());
        let mix_off: MusicPlaylistPage = client
            .get(srv.url("/api/hub/music/friends/playlist"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(mix_off.items.is_empty());
        assert_eq!(mix_off.playlist.track_count, 0);
        assert_eq!(mix_off.playlist.duration_ms, Some(0));
        assert!(mix_off.playlist.art.is_none());
        assert!(!mix_off.playlist.description.contains("Bob"));
        on_play_recorded(&srv.state, "u_bob");
        assert_no_ws_event(&mut alice_ws, 120, |ev| {
            matches!(ev, WsServerEvent::MusicActivityChanged)
        })
        .await;

        // Missing Origin header on social mutation is rejected by CSRF middleware (403).
        let csrf_fail = client
            .post(srv.url("/api/hub/music/playlists/pl_live_1/invite"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(csrf_fail.status(), ReqStatus::FORBIDDEN);

        // Collaborative invite & join work in non-demo mode.
        let inv: MusicPlaylistInviteResponse = client
            .post(srv.url("/api/hub/music/playlists/pl_live_1/invite"))
            .header("Cookie", &alice_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let joined: MusicPlaylistSummary = client
            .post(srv.url(&format!(
                "/api/hub/music/playlists/join/{}",
                inv.invite_code
            )))
            .header("Cookie", &bob_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(joined.id, "pl_live_1");

        // Sharing song, album, artist, playlist & lyric quote to Chat with MediaKind::Music works.
        let chan_resp: mchub_models::ChannelsResponse = client
            .get(srv.url("/api/hub/chat/channels"))
            .header("Cookie", &alice_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let chan_slug = &chan_resp.channels[0].slug;

        for (kind, raw_id, title, body) in [
            (
                "track",
                tid.as_str(),
                "Neon Highway",
                "\"Headlights cutting through the rain\" — Neon Highway",
            ),
            (
                "track",
                "yt:LiveVid0001",
                "Neon Highway",
                "Check this track!",
            ),
            (
                "album",
                "alb_live_1",
                "Night Drive",
                "Full album recommendation",
            ),
            ("artist", "art_live_1", "Signal Wave", "Great artist"),
            (
                "playlist",
                "pl_live_1",
                "Live Road Mix",
                "Join our road mix!",
            ),
        ] {
            let media_id = music_chat_media_id(kind, raw_id).expect("colon-free media id");
            assert!(music_media_item_href(&media_id).is_some());
            let post_resp = client
                .post(srv.url(&format!("/api/hub/chat/channels/{chan_slug}/messages")))
                .header("Cookie", &alice_cookie)
                .header("Origin", &srv.origin)
                .json(&json!({
                    "body": body,
                    "media_ref": MediaRef {
                        item_id: Some(media_id.clone()),
                        title: title.to_string(),
                        kind: MediaKind::Music,
                        subtitle: Some("Signal Wave".to_string()),
                        year: Some(2026),
                        tmdb_id: None,
                    }
                }))
                .send()
                .await
                .unwrap();
            assert_eq!(
                post_resp.status(),
                ReqStatus::CREATED,
                "chat music share failed for {kind}:{raw_id}"
            );
            let msg: mchub_models::ChatMessage = post_resp.json().await.unwrap();
            let attached = msg.media_ref.expect("media_ref persisted");
            assert_eq!(attached.kind, MediaKind::Music);
            assert_eq!(attached.item_id.as_deref(), Some(media_id.as_str()));
        }
    }

    #[tokio::test]
    async fn party_track_ended_and_disconnect_grace_period() {
        let srv = spawn_server(true, true).await;
        let client = http();

        let (alice_cookie, alice_sess) = login(&srv, "admin", "admin").await;
        let (bob_cookie, bob_sess) = login(&srv, "alex", "demo").await;

        let mut ws_alice = connect_ws(&srv, &alice_cookie).await;
        let mut ws_bob = connect_ws(&srv, &bob_cookie).await;
        tokio::time::sleep(Duration::from_millis(60)).await;

        async fn wait_party_rev(
            ws: &mut WsStream,
            expected_code: &str,
            expected_rev: u64,
        ) -> MusicPartyRoom {
            let ev = wait_for_ws_event(ws, |ev| {
                matches!(
                    ev,
                    WsServerEvent::MusicPartyUpdated { code, revision, .. }
                        if code == expected_code && *revision >= expected_rev
                )
            })
            .await;
            match ev {
                WsServerEvent::MusicPartyUpdated { room_json, .. } => {
                    serde_json::from_str::<MusicPartyRoom>(&room_json).expect("party room json")
                }
                other => panic!("unexpected ws event: {other:?}"),
            }
        }

        // Alice starts a host-only room with two songs (100s and 120s).
        let create_resp = client
            .post(srv.url("/api/hub/music/parties"))
            .header("Cookie", &alice_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPartyCreateRequest {
                queue: vec![
                    MusicQueueEntry {
                        entry_id: "e1".into(),
                        track: MusicTrack {
                            track_ref: "trk_demo_001".into(),
                            title: "Track One".into(),
                            duration_ms: Some(100_000),
                            ..Default::default()
                        },
                        source: "test".into(),
                    },
                    MusicQueueEntry {
                        entry_id: "e2".into(),
                        track: MusicTrack {
                            track_ref: "trk_demo_002".into(),
                            title: "Track Two".into(),
                            duration_ms: Some(120_000),
                            ..Default::default()
                        },
                        source: "test".into(),
                    },
                ],
                current_index: 0,
                position_ms: 95_000,
                shared_controls: false,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(create_resp.status(), ReqStatus::CREATED);
        let room: MusicPartyRoom = create_resp.json().await.unwrap();
        let code = room.code.clone();

        // Bob joins and Alice starts playback at 95s (5s before end).
        let join_resp = client
            .post(srv.url(&format!("/api/hub/music/parties/{code}/join")))
            .header("Cookie", &bob_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(join_resp.status(), ReqStatus::OK);

        let play_resp = client
            .post(srv.url(&format!("/api/hub/music/parties/{code}/control")))
            .header("Cookie", &alice_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPartyControlRequest {
                action: MusicPartyControlAction::Play,
                position_ms: Some(95_000),
                ..Default::default()
            })
            .send()
            .await
            .unwrap();
        assert_eq!(play_resp.status(), ReqStatus::OK);
        let playing: MusicPartyRoom = play_resp.json().await.unwrap();
        let _ = wait_party_rev(&mut ws_alice, &code, playing.revision).await;
        let _ = wait_party_rev(&mut ws_bob, &code, playing.revision).await;

        // Guest Bob (without shared_controls) sends TrackEnded for e1 -> advances once!
        let end_bob = client
            .post(srv.url(&format!("/api/hub/music/parties/{code}/control")))
            .header("Cookie", &bob_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPartyControlRequest {
                action: MusicPartyControlAction::TrackEnded,
                entry_id: Some("e1".into()),
                ..Default::default()
            })
            .send()
            .await
            .unwrap();
        assert_eq!(end_bob.status(), ReqStatus::OK);
        let after_bob: MusicPartyRoom = end_bob.json().await.unwrap();
        assert_eq!(after_bob.current_index, 1);
        assert_eq!(after_bob.revision, playing.revision + 1);

        // Host Alice also sends TrackEnded for e1 -> idempotent, revision unchanged!
        let end_alice = client
            .post(srv.url(&format!("/api/hub/music/parties/{code}/control")))
            .header("Cookie", &alice_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPartyControlRequest {
                action: MusicPartyControlAction::TrackEnded,
                entry_id: Some("e1".into()),
                ..Default::default()
            })
            .send()
            .await
            .unwrap();
        assert_eq!(end_alice.status(), ReqStatus::OK);
        let after_alice: MusicPartyRoom = end_alice.json().await.unwrap();
        assert_eq!(after_alice.current_index, 1);
        assert_eq!(after_alice.revision, after_bob.revision);

        let a_ev = wait_party_rev(&mut ws_alice, &code, after_bob.revision).await;
        let b_ev = wait_party_rev(&mut ws_bob, &code, after_bob.revision).await;
        assert_eq!(a_ev.current_index, 1);
        assert_eq!(b_ev.current_index, 1);

        // Brief connection drop: closing Alice's WS does NOT immediately remove her from the
        // Music room (60s grace), so reconnecting keeps her host role!
        drop(ws_alice);
        tokio::time::sleep(Duration::from_millis(80)).await;
        let still_host = srv.state.music.party.get_room(&code).unwrap();
        assert_eq!(still_host.host_user_id, alice_sess.user.id);
        assert_eq!(still_host.participants.len(), 2);

        // Testable disconnect grace helper: if Alice reconnects before grace expires, she keeps host.
        let ws_alice_re = connect_ws(&srv, &alice_cookie).await;
        tokio::time::sleep(Duration::from_millis(60)).await;
        let grace_handle = crate::chat::schedule_music_party_disconnect_leave(
            Arc::clone(&srv.state),
            alice_sess.user.id.clone(),
            Duration::from_millis(80),
        )
        .expect("tokio runtime active");
        grace_handle.await.unwrap();
        let kept_host = srv.state.music.party.get_room(&code).unwrap();
        assert_eq!(kept_host.host_user_id, alice_sess.user.id);

        // Reconnecting cancels any prior grace timer so a second brief disconnect gets a full
        // fresh grace window and cannot be prematurely evicted by the first drop's timer.
        drop(ws_alice_re);
        tokio::time::sleep(Duration::from_millis(60)).await;
        let first_timer = crate::chat::schedule_music_party_disconnect_leave(
            Arc::clone(&srv.state),
            alice_sess.user.id.clone(),
            Duration::from_millis(200),
        )
        .expect("tokio runtime active");
        // Alice reconnects at 40ms -> cancels `first_timer`.
        tokio::time::sleep(Duration::from_millis(40)).await;
        let ws_alice_re2 = connect_ws(&srv, &alice_cookie).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        // Second disconnect happens at 80ms; at 260ms (well past `first_timer`'s 200ms),
        // Alice MUST still be host because `first_timer` was cancelled on reconnect!
        drop(ws_alice_re2);
        tokio::time::sleep(Duration::from_millis(180)).await;
        let _ = first_timer.await;
        let still_host_after_second_drop = srv.state.music.party.get_room(&code).unwrap();
        assert_eq!(
            still_host_after_second_drop.host_user_id,
            alice_sess.user.id
        );

        // Now let a short test grace elapse -> Alice is removed and Bob becomes host with a live WS broadcast!
        let grace_expire = crate::chat::schedule_music_party_disconnect_leave(
            Arc::clone(&srv.state),
            alice_sess.user.id.clone(),
            Duration::from_millis(80),
        )
        .expect("tokio runtime active");
        grace_expire.await.unwrap();

        let handoff = wait_party_rev(&mut ws_bob, &code, after_bob.revision + 1).await;
        assert_eq!(handoff.host_user_id, bob_sess.user.id);
        assert_eq!(handoff.participants.len(), 1);
    }
}
