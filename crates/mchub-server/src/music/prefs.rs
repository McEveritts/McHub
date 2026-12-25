//! Per-user Music preferences routes (`/api/hub/music/prefs`).

use crate::error::{ApiError, ApiResult};
use crate::music::MusicAuthUser;
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use chrono::{SecondsFormat, Utc};
use mchub_models::{MusicPrefs, MusicPrefsEnvelope, WsServerEvent};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Maximum raw JSON payload accepted by `PUT /api/hub/music/prefs`.
pub const MUSIC_MAX_PREFS_BYTES: usize = 32 * 1024;
/// Maximum number of per-section view/sort entries stored in `MusicPrefs.section_prefs`.
pub const MUSIC_MAX_SECTION_PREFS: usize = 24;
const MAX_SECTION_KEY_CHARS: usize = 48;
const MAX_EQ_PRESET_CHARS: usize = 64;

pub fn router() -> Router<Arc<AppState>> {
    Router::new().route("/prefs", get(get_prefs_handler).put(put_prefs_handler))
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn clean_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

fn is_valid_section_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_SECTION_KEY_CHARS
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn sanitize_prefs(mut prefs: MusicPrefs) -> ApiResult<MusicPrefs> {
    prefs.clamp_in_place();
    prefs.eq_preset = clean_text(&prefs.eq_preset, MAX_EQ_PRESET_CHARS);
    if prefs.eq_preset.is_empty() {
        prefs.eq_preset = "flat".to_string();
    }
    if prefs.section_prefs.len() > MUSIC_MAX_SECTION_PREFS {
        return Err(ApiError::BadRequest(format!(
            "Too many section preference entries (max {MUSIC_MAX_SECTION_PREFS})"
        )));
    }
    let mut cleaned = BTreeMap::new();
    for (k, v) in prefs.section_prefs {
        let key = k.trim();
        if !is_valid_section_key(key) {
            return Err(ApiError::BadRequest(format!(
                "Invalid section preference key '{key}'"
            )));
        }
        cleaned.insert(key.to_string(), v);
    }
    prefs.section_prefs = cleaned;
    Ok(prefs)
}

/// Applies the fields named in `changes` to `stored` and leaves every other field alone, so a
/// device that slept through a change elsewhere cannot write its old copy back (for example turn
/// listening sharing on again). Sections in `section_prefs` merge one by one; `null` resets a field.
fn merge_prefs(stored: &MusicPrefs, changes: Map<String, Value>) -> ApiResult<MusicPrefs> {
    let mut merged = match serde_json::to_value(stored)? {
        Value::Object(map) => map,
        _ => Map::new(),
    };
    for (key, value) in changes {
        match (merged.get_mut(&key), value) {
            (Some(Value::Object(sections)), Value::Object(changed)) if key == "section_prefs" => {
                for (section, pref) in changed {
                    if pref.is_null() {
                        sections.remove(&section);
                    } else {
                        sections.insert(section, pref);
                    }
                }
            }
            (_, Value::Null) => {
                merged.remove(&key);
            }
            (_, value) => {
                merged.insert(key, value);
            }
        }
    }
    let parsed: MusicPrefs = serde_json::from_value(Value::Object(merged))
        .map_err(|e| ApiError::BadRequest(format!("Invalid preferences fields: {e}")))?;
    sanitize_prefs(parsed)
}

fn decode_stored_prefs(raw_json: &str) -> MusicPrefs {
    let mut prefs: MusicPrefs = serde_json::from_str(raw_json).unwrap_or_default();
    prefs.clamp_in_place();
    prefs.eq_preset = clean_text(&prefs.eq_preset, MAX_EQ_PRESET_CHARS);
    if prefs.eq_preset.is_empty() {
        prefs.eq_preset = "flat".to_string();
    }
    prefs
}

/// Loads `user_id`'s stored Music preferences from SQLite (or defaults when unset).
/// Note: missing `share_listening` always decodes as `false` (opt-in privacy default),
/// and missing `add_favorites_to_library` decodes as `true`.
pub fn load_prefs_envelope(conn: &Connection, user_id: &str) -> ApiResult<MusicPrefsEnvelope> {
    let row: Option<(String, i64, String)> = conn
        .query_row(
            "SELECT prefs_json, revision, updated_at FROM music_prefs WHERE user_id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match row {
        Some((json, revision, updated_at)) => Ok(MusicPrefsEnvelope {
            prefs: decode_stored_prefs(&json),
            revision,
            updated_at: Some(updated_at),
        }),
        None => Ok(MusicPrefsEnvelope::default()),
    }
}

/// Returns whether favouriting a song/album/artist should also add it to `user_id`'s library.
/// Defaults to `true` (matching Apple Music).
pub fn user_add_favorites_to_library(conn: &Connection, user_id: &str) -> ApiResult<bool> {
    Ok(load_prefs_envelope(conn, user_id)?
        .prefs
        .add_favorites_to_library)
}

async fn get_prefs_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<MusicPrefsEnvelope>> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let env = tokio::task::spawn_blocking(move || {
        let conn = db.conn()?;
        load_prefs_envelope(&conn, &uid)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;
    Ok(Json(env))
}

/// `PUT /api/hub/music/prefs`: accepts `MusicPrefs` fields, bare or as `{ "prefs": { ... } }`.
/// Only the fields in the body change (see [`merge_prefs`]).
async fn put_prefs_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    body: Bytes,
) -> ApiResult<Json<MusicPrefsEnvelope>> {
    if body.len() > MUSIC_MAX_PREFS_BYTES {
        return Err(ApiError::PayloadTooLarge(
            "Music preferences payload is too large".into(),
        ));
    }
    let raw_value: Value = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("Invalid preferences JSON: {e}")))?;
    let changes = match raw_value {
        Value::Object(mut map) => match map.remove("prefs") {
            Some(Value::Object(inner)) => inner,
            Some(other) => {
                map.insert("prefs".to_string(), other);
                map
            }
            None => map,
        },
        _ => {
            return Err(ApiError::BadRequest(
                "Preferences body must be a JSON object".into(),
            ))
        }
    };

    let online_other_ids: Vec<String> = state
        .chat
        .online_users()
        .into_iter()
        .map(|u| u.id)
        .filter(|id| id != &auth.user_id)
        .collect();
    let music_enabled = state.music.is_enabled();

    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let (env, activity_recipients) =
        tokio::task::spawn_blocking(move || -> ApiResult<(MusicPrefsEnvelope, Vec<String>)> {
            let mut conn = db.conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| ApiError::Internal(format!("Prefs transaction failed: {e}")))?;

            let previous = load_prefs_envelope(&tx, &uid)?.prefs;
            let prefs = merge_prefs(&previous, changes)?;
            let prefs_json = serde_json::to_string(&prefs)?;
            let share_changed = previous.share_listening != prefs.share_listening;

            let now = now_iso();
            let revision: i64 = tx.query_row(
                "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at)
                 VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(user_id) DO UPDATE SET
                     prefs_json = excluded.prefs_json,
                     revision = music_prefs.revision + 1,
                     updated_at = excluded.updated_at
                 RETURNING revision",
                params![&uid, &prefs_json, &now],
                |r| r.get(0),
            )?;

            let mut recipients = Vec::new();
            if share_changed && music_enabled && !online_other_ids.is_empty() {
                for chunk in online_other_ids.chunks(400) {
                    let placeholders = std::iter::repeat_n("?", chunk.len())
                        .collect::<Vec<_>>()
                        .join(", ");
                    let sql = format!(
                        "SELECT id FROM users WHERE tube_enabled = 1 AND id IN ({placeholders})"
                    );
                    let mut stmt = tx.prepare(&sql)?;
                    let rows = stmt
                        .query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                            r.get::<_, String>(0)
                        })?
                        .collect::<Result<Vec<_>, _>>()?;
                    recipients.extend(rows);
                }
            }

            tx.commit()?;
            Ok((
                MusicPrefsEnvelope {
                    prefs,
                    revision,
                    updated_at: Some(now),
                },
                recipients,
            ))
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicPrefsSynced {
            revision: env.revision,
            prefs_json: serde_json::to_string(&env.prefs)?,
        },
    );
    for other_uid in activity_recipients {
        state
            .chat
            .send_to_user(&other_uid, WsServerEvent::MusicActivityChanged);
    }

    Ok(Json(env))
}
