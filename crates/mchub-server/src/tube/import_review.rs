//! The pending subscription import review: per-user rows in `mchub.sqlite` (schema v16) plus
//! the `/import/review*` handlers.
//!
//! Lookup results live in `tube-cache.sqlite`, which cannot share a transaction with the account
//! database, so the store methods take a `lookup` closure and call it between transactions.

use super::account::{
    clean_handle, json_ids, subscription_count, TubeAccountStore, MAX_CHANNEL_NAME_CHARS,
};
use super::channel_kinds::ChannelKindState;
use super::routes::broadcast_subscriptions_changed;
use super::service::{blocking, TubeAuthUser};
use super::{classify, clean_text, now_iso, now_unix, random_hex};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use mchub_models::{
    is_valid_yt_channel_id, is_yt_topic_channel_name, TubeImportChannelEntry,
    TubeImportGroupDefaults, TubeImportKind, TubeImportReview, TubeImportReviewCommitRequest,
    TubeImportReviewCommitResult, TubeImportReviewCreateRequest, TubeImportReviewItem,
    TubeImportReviewResponse, TubeImportReviewSelectionRequest, TubeImportReviewStatus,
    TubeImportSelection, WsServerEvent, TUBE_MAX_IMPORT_REVIEW_CHANNELS, TUBE_MAX_SUBSCRIPTIONS,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Lookup outcomes keyed by channel id.
pub type ChannelKinds = HashMap<String, ChannelKindState>;

/// A channel of some pending review that still needs a lookup.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReviewLookup {
    pub user_id: String,
    pub channel_id: String,
}

struct ReviewHead {
    review_id: String,
    created_at: String,
    defaults: TubeImportGroupDefaults,
}

struct ReviewRow {
    channel_id: String,
    name: String,
    handle: Option<String>,
    is_topic: bool,
    selected: Option<bool>,
    subscribed: bool,
}

impl ReviewRow {
    fn kind(&self, kinds: &ChannelKinds) -> TubeImportKind {
        if self.is_topic {
            return TubeImportKind::Topic;
        }
        match kinds.get(&self.channel_id) {
            Some(ChannelKindState::Decided(kind)) => *kind,
            Some(ChannelKindState::GaveUp) | None => TubeImportKind::Unchecked,
        }
    }

    fn needs_lookup(&self, kinds: &ChannelKinds) -> bool {
        !self.is_topic && !self.subscribed && !kinds.contains_key(&self.channel_id)
    }
}

/// The ids whose lookup outcome matters: Topic channels are never looked up, and subscribed
/// ones count as done.
fn lookup_ids(rows: &[ReviewRow]) -> Vec<String> {
    rows.iter()
        .filter(|row| !row.is_topic && !row.subscribed)
        .map(|row| row.channel_id.clone())
        .collect()
}

fn review_status(
    rows: &[ReviewRow],
    kinds: &ChannelKinds,
    check_paused: bool,
) -> TubeImportReviewStatus {
    let to_check = rows.iter().filter(|row| !row.is_topic).count();
    let outstanding = rows.iter().filter(|row| row.needs_lookup(kinds)).count();
    TubeImportReviewStatus {
        active: true,
        channels: rows.iter().filter(|row| !row.subscribed).count(),
        to_check,
        checked: to_check - outstanding,
        check_paused: check_paused && outstanding > 0,
    }
}

fn review_head(conn: &Connection, user_id: &str) -> ApiResult<Option<ReviewHead>> {
    Ok(conn
        .query_row(
            "SELECT review_id, created_at, select_topic, select_artist, select_other,
                    select_unchecked
             FROM tube_import_reviews WHERE user_id = ?1",
            params![user_id],
            |r| {
                Ok(ReviewHead {
                    review_id: r.get(0)?,
                    created_at: r.get(1)?,
                    defaults: TubeImportGroupDefaults {
                        topic: r.get(2)?,
                        artist: r.get(3)?,
                        other: r.get(4)?,
                        unchecked: r.get(5)?,
                    },
                })
            },
        )
        .optional()?)
}

/// The user's pending review, if it is still the one the client is looking at.
fn require_review(conn: &Connection, user_id: &str, review_id: &str) -> ApiResult<()> {
    let Some(head) = review_head(conn, user_id)? else {
        return Err(ApiError::with_code(
            StatusCode::NOT_FOUND,
            "import_review_missing",
            "There is no import waiting for review",
        ));
    };
    if head.review_id != review_id {
        return Err(ApiError::with_code(
            StatusCode::CONFLICT,
            "import_review_replaced",
            "A newer file replaced this import. Reload to see it.",
        ));
    }
    Ok(())
}

/// The review's channels in file order.
fn review_rows(conn: &Connection, user_id: &str) -> ApiResult<Vec<ReviewRow>> {
    let mut stmt = conn.prepare_cached(
        "SELECT i.channel_id, i.name, i.handle, i.is_topic, i.selected,
                s.channel_id IS NOT NULL
         FROM tube_import_review_items i
         LEFT JOIN tube_subscriptions s
           ON s.user_id = i.user_id AND s.channel_id = i.channel_id
         WHERE i.user_id = ?1
         ORDER BY i.position",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        Ok(ReviewRow {
            channel_id: r.get(0)?,
            name: r.get(1)?,
            handle: r.get(2)?,
            is_topic: r.get(3)?,
            selected: r.get(4)?,
            subscribed: r.get(5)?,
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

/// Validates and cleans an uploaded file, merging repeated channels into their first entry.
fn clean_entries(
    entries: &[TubeImportChannelEntry],
) -> Vec<(String, String, Option<String>, bool)> {
    let mut index: HashMap<&str, usize> = HashMap::with_capacity(entries.len());
    let mut out: Vec<(String, String, Option<String>, bool)> = Vec::with_capacity(entries.len());
    for entry in entries {
        let channel_id = entry.channel_id.trim();
        if !is_valid_yt_channel_id(channel_id) {
            continue;
        }
        let raw_name = entry.name.as_deref().unwrap_or_default();
        let name = clean_text(raw_name, MAX_CHANNEL_NAME_CHARS);
        // Judged before truncation so a very long artist name keeps its suffix.
        let is_topic = is_yt_topic_channel_name(raw_name);
        let handle = clean_handle(entry.handle.as_deref());
        match index.get(channel_id) {
            Some(&at) => {
                let kept = &mut out[at];
                if kept.1.is_empty() {
                    kept.1 = name;
                    kept.3 = is_topic;
                }
                if kept.2.is_none() {
                    kept.2 = handle;
                }
            }
            None => {
                index.insert(channel_id, out.len());
                out.push((channel_id.to_string(), name, handle, is_topic));
            }
        }
    }
    out
}

impl TubeAccountStore {
    /// Stores an uploaded file as the user's pending review, replacing any earlier one.
    pub fn create_import_review(
        &self,
        user_id: &str,
        req: &TubeImportReviewCreateRequest,
    ) -> ApiResult<()> {
        if req.channels.len() > TUBE_MAX_IMPORT_REVIEW_CHANNELS {
            return Err(ApiError::PayloadTooLarge(format!(
                "Imports are limited to {TUBE_MAX_IMPORT_REVIEW_CHANNELS} channels"
            )));
        }
        let entries = clean_entries(&req.channels);
        if entries.is_empty() {
            return Err(ApiError::BadRequest(
                "The file has no valid YouTube channels".into(),
            ));
        }
        let review_id = random_hex(16)?;
        let defaults = TubeImportGroupDefaults::default();

        let mut conn = self.db().conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM tube_import_reviews WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "INSERT INTO tube_import_reviews (
                 user_id, review_id, select_topic, select_artist, select_other,
                 select_unchecked, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                user_id,
                review_id,
                defaults.topic,
                defaults.artist,
                defaults.other,
                defaults.unchecked,
                now_iso()
            ],
        )?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO tube_import_review_items (
                     user_id, position, channel_id, name, handle, is_topic
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for (position, (channel_id, name, handle, is_topic)) in entries.iter().enumerate() {
                insert.execute(params![
                    user_id,
                    position as i64,
                    channel_id,
                    name,
                    handle,
                    is_topic
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The pending review without the channels already subscribed to.
    pub fn load_import_review(
        &self,
        user_id: &str,
        lookup: impl FnOnce(&[String]) -> ChannelKinds,
        check_paused: bool,
    ) -> ApiResult<Option<TubeImportReview>> {
        let (head, rows, subscribed_total) = {
            let mut conn = self.db().conn()?;
            let tx = conn.transaction()?;
            let Some(head) = review_head(&tx, user_id)? else {
                return Ok(None);
            };
            let rows = review_rows(&tx, user_id)?;
            let total = subscription_count(&tx, user_id)?;
            tx.commit()?;
            (head, rows, total)
        };
        let kinds = lookup(&lookup_ids(&rows));
        let status = review_status(&rows, &kinds, check_paused);
        let already_subscribed = rows.len() - status.channels;
        let items = rows
            .into_iter()
            .filter(|row| !row.subscribed)
            .map(|row| TubeImportReviewItem {
                kind: row.kind(&kinds),
                channel_id: row.channel_id,
                name: row.name,
                handle: row.handle,
                selected: row.selected,
            })
            .collect();
        Ok(Some(TubeImportReview {
            review_id: head.review_id,
            created_at: head.created_at,
            items,
            defaults: head.defaults,
            already_subscribed,
            subscribed_total,
            limit: TUBE_MAX_SUBSCRIPTIONS,
            status,
        }))
    }

    /// Progress of the pending review; all zero and inactive when there is none.
    pub fn import_review_status(
        &self,
        user_id: &str,
        lookup: impl FnOnce(&[String]) -> ChannelKinds,
        check_paused: bool,
    ) -> ApiResult<TubeImportReviewStatus> {
        let rows = {
            let conn = self.db().conn()?;
            review_rows(&conn, user_id)?
        };
        if rows.is_empty() {
            return Ok(TubeImportReviewStatus::default());
        }
        let kinds = lookup(&lookup_ids(&rows));
        Ok(review_status(&rows, &kinds, check_paused))
    }

    /// Ticks or unticks a group or individual channels.
    pub fn select_import_review(
        &self,
        user_id: &str,
        req: &TubeImportReviewSelectionRequest,
        lookup: impl FnOnce(&[String]) -> ChannelKinds,
    ) -> ApiResult<()> {
        // Only a group change needs to know which channels are in it right now.
        let kinds = match &req.selection {
            TubeImportSelection::Group { kind, .. } => {
                if *kind == TubeImportKind::Unavailable {
                    return Err(ApiError::BadRequest(
                        "Unavailable channels can't be selected".into(),
                    ));
                }
                let rows = {
                    let conn = self.db().conn()?;
                    review_rows(&conn, user_id)?
                };
                lookup(&lookup_ids(&rows))
            }
            TubeImportSelection::Channels { channel_ids, .. } => {
                if channel_ids.len() > TUBE_MAX_IMPORT_REVIEW_CHANNELS {
                    return Err(ApiError::PayloadTooLarge(format!(
                        "Selections are limited to {TUBE_MAX_IMPORT_REVIEW_CHANNELS} channels"
                    )));
                }
                ChannelKinds::new()
            }
        };

        let mut conn = self.db().conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_review(&tx, user_id, &req.review_id)?;
        match &req.selection {
            TubeImportSelection::Group { kind, selected } => {
                let column = match kind {
                    TubeImportKind::Topic => "select_topic",
                    TubeImportKind::Artist => "select_artist",
                    TubeImportKind::Other => "select_other",
                    TubeImportKind::Unchecked | TubeImportKind::Unavailable => "select_unchecked",
                };
                tx.execute(
                    &format!("UPDATE tube_import_reviews SET {column} = ?2 WHERE user_id = ?1"),
                    params![user_id, selected],
                )?;
                let members: Vec<String> = review_rows(&tx, user_id)?
                    .into_iter()
                    .filter(|row| row.selected.is_some() && row.kind(&kinds) == *kind)
                    .map(|row| row.channel_id)
                    .collect();
                tx.execute(
                    "UPDATE tube_import_review_items SET selected = NULL
                     WHERE user_id = ?1 AND channel_id IN (SELECT value FROM json_each(?2))",
                    params![user_id, json_ids(&members)?],
                )?;
            }
            TubeImportSelection::Channels {
                channel_ids,
                selected,
            } => {
                tx.execute(
                    "UPDATE tube_import_review_items SET selected = ?3
                     WHERE user_id = ?1 AND channel_id IN (SELECT value FROM json_each(?2))",
                    params![user_id, json_ids(channel_ids)?, selected],
                )?;
            }
        }
        tx.execute(
            "UPDATE tube_import_reviews SET updated_at = ?2 WHERE user_id = ?1",
            params![user_id, now_iso()],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Subscribes to exactly the requested channels, all or nothing, and closes the review when
    /// no lookups are left. Also returns the deduplicated ids for cache registration.
    pub fn commit_import_review(
        &self,
        user_id: &str,
        req: &TubeImportReviewCommitRequest,
        lookup: impl FnOnce(&[String]) -> ChannelKinds,
    ) -> ApiResult<(TubeImportReviewCommitResult, Vec<String>)> {
        if req.channel_ids.is_empty() {
            return Err(ApiError::BadRequest("Select at least one channel".into()));
        }
        if req.channel_ids.len() > TUBE_MAX_IMPORT_REVIEW_CHANNELS {
            return Err(ApiError::PayloadTooLarge(format!(
                "Imports are limited to {TUBE_MAX_IMPORT_REVIEW_CHANNELS} channels"
            )));
        }
        let rows = {
            let conn = self.db().conn()?;
            review_rows(&conn, user_id)?
        };
        let kinds = lookup(&lookup_ids(&rows));

        let mut conn = self.db().conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        require_review(&tx, user_id, &req.review_id)?;
        let mut rows = review_rows(&tx, user_id)?;
        let by_id: HashMap<&str, usize> = rows
            .iter()
            .enumerate()
            .map(|(at, row)| (row.channel_id.as_str(), at))
            .collect();
        let mut seen = HashSet::with_capacity(req.channel_ids.len());
        let mut ids = Vec::with_capacity(req.channel_ids.len());
        let mut new = Vec::new();
        for raw in &req.channel_ids {
            let id = raw.trim();
            if !seen.insert(id) {
                continue;
            }
            let Some(&at) = by_id.get(id) else {
                return Err(ApiError::BadRequest(
                    "A selected channel is not part of this import".into(),
                ));
            };
            ids.push(id.to_string());
            if !rows[at].subscribed {
                new.push(at);
            }
        }

        let total = subscription_count(&tx, user_id)?;
        let left = TUBE_MAX_SUBSCRIPTIONS.saturating_sub(total);
        if new.len() > left {
            return Err(ApiError::with_code(
                StatusCode::CONFLICT,
                "subscription_limit",
                format!(
                    "Subscription slots left: {left} of {TUBE_MAX_SUBSCRIPTIONS}. \
                     Untick some channels and try again."
                ),
            ));
        }
        {
            let mut insert = tx.prepare(
                "INSERT INTO tube_subscriptions (
                     user_id, channel_id, channel_name, channel_handle, verified, notify, created_at
                 ) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)",
            )?;
            let now = now_iso();
            for &at in &new {
                let row = &rows[at];
                insert.execute(params![user_id, row.channel_id, row.name, row.handle, now])?;
            }
        }
        for &at in &new {
            rows[at].subscribed = true;
        }

        let still_checking = rows.iter().filter(|row| row.needs_lookup(&kinds)).count();
        let finished = still_checking == 0;
        if finished {
            tx.execute(
                "DELETE FROM tube_import_reviews WHERE user_id = ?1",
                params![user_id],
            )?;
        } else {
            tx.execute(
                "UPDATE tube_import_reviews SET updated_at = ?2 WHERE user_id = ?1",
                params![user_id, now_iso()],
            )?;
        }
        let result = TubeImportReviewCommitResult {
            imported: new.len(),
            subscribed_total: subscription_count(&tx, user_id)?,
            finished,
            still_checking,
        };
        tx.commit()?;
        Ok((result, ids))
    }

    /// Drops the pending review; `false` when there was none.
    pub fn discard_import_review(&self, user_id: &str) -> ApiResult<bool> {
        let conn = self.db().conn()?;
        Ok(conn.execute(
            "DELETE FROM tube_import_reviews WHERE user_id = ?1",
            params![user_id],
        )? > 0)
    }

    /// Every channel of every pending review that is neither a Topic channel (by name) nor
    /// already subscribed to by that user, oldest review first, then file order. The
    /// classifier drops the ones `tube_channel_kinds` already answers.
    pub fn list_review_lookups(&self) -> ApiResult<Vec<ReviewLookup>> {
        let conn = self.db().conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT i.user_id, i.channel_id
             FROM tube_import_review_items i
             JOIN tube_import_reviews r ON r.user_id = i.user_id
             WHERE i.is_topic = 0
               AND NOT EXISTS (SELECT 1 FROM tube_subscriptions s
                               WHERE s.user_id = i.user_id AND s.channel_id = i.channel_id)
             ORDER BY r.created_at, r.user_id, i.position",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ReviewLookup {
                user_id: r.get(0)?,
                channel_id: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

// =============================================================================================
// Handlers
// =============================================================================================

/// A failed cache read only costs the grouping, so it must not fail the request.
fn cached_kinds(state: &AppState, channel_ids: &[String]) -> ChannelKinds {
    state
        .tube
        .cache
        .get_channel_kinds(channel_ids)
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "Failed to read Tube channel lookup results");
            ChannelKinds::new()
        })
}

fn load_review(state: &AppState, user_id: &str) -> ApiResult<Option<TubeImportReview>> {
    state.tube.account.load_import_review(
        user_id,
        |ids| cached_kinds(state, ids),
        classify::check_paused(state),
    )
}

fn broadcast_review_changed(state: &AppState, user_id: &str) {
    state
        .chat
        .send_to_user(user_id, WsServerEvent::TubeImportReviewChanged);
}

pub(super) async fn get_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
) -> ApiResult<Json<TubeImportReviewResponse>> {
    let review = blocking(move || load_review(&state, &auth.user_id)).await?;
    Ok(Json(TubeImportReviewResponse { review }))
}

pub(super) async fn status_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
) -> ApiResult<Json<TubeImportReviewStatus>> {
    let status = blocking(move || {
        state.tube.account.import_review_status(
            &auth.user_id,
            |ids| cached_kinds(&state, ids),
            classify::check_paused(&state),
        )
    })
    .await?;
    Ok(Json(status))
}

pub(super) async fn create_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    Json(req): Json<TubeImportReviewCreateRequest>,
) -> ApiResult<Json<TubeImportReview>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let review = blocking(move || {
        st.tube.account.create_import_review(&uid, &req)?;
        st.tube.import_classifier.wake();
        broadcast_review_changed(&st, &uid);
        load_review(&st, &uid)?
            .ok_or_else(|| ApiError::Internal("Import review vanished after create".into()))
    })
    .await?;
    Ok(Json(review))
}

pub(super) async fn discard_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
) -> ApiResult<Json<Value>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    blocking(move || st.tube.account.discard_import_review(&uid)).await?;
    broadcast_review_changed(&state, &auth.user_id);
    Ok(Json(json!({ "ok": true })))
}

pub(super) async fn selection_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    Json(req): Json<TubeImportReviewSelectionRequest>,
) -> ApiResult<Json<Value>> {
    blocking(move || {
        state
            .tube
            .account
            .select_import_review(&auth.user_id, &req, |ids| cached_kinds(&state, ids))
    })
    .await?;
    Ok(Json(json!({ "ok": true })))
}

pub(super) async fn commit_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    Json(req): Json<TubeImportReviewCommitRequest>,
) -> ApiResult<Json<TubeImportReviewCommitResult>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let result = blocking(move || {
        let (result, ids) = st
            .tube
            .account
            .commit_import_review(&uid, &req, |ids| cached_kinds(&st, ids))?;
        if let Err(err) = st.tube.cache.ensure_channels(&ids, now_unix()) {
            tracing::warn!(
                error = %err,
                "Failed to register imported Tube channels in cache"
            );
        }
        Ok(result)
    })
    .await?;
    broadcast_review_changed(&state, &auth.user_id);
    broadcast_subscriptions_changed(&state, &auth.user_id);
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use mchub_models::TubeSubscribeRequest;

    const TOPIC: &str = "UCtopicccccccccccccccccc";
    const ARTIST: &str = "UCartisttttttttttttttttt";
    const OTHER: &str = "UCotherrrrrrrrrrrrrrrrrr";
    const GONE: &str = "UCgoneeeeeeeeeeeeeeeeeee";

    fn setup() -> (tempfile::TempDir, TubeAccountStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
        db.upsert_user("u1", "alice", "Alice", false, None).unwrap();
        let store = TubeAccountStore::new(db, crate::tube::test_crypto());
        let channels = [
            (TOPIC, "Band - Topic"),
            (ARTIST, "Band"),
            (OTHER, "Cooking"),
            (GONE, "Gone"),
        ]
        .into_iter()
        .map(|(id, name)| TubeImportChannelEntry {
            channel_id: id.into(),
            name: Some(name.into()),
            handle: None,
        })
        .collect();
        store
            .create_import_review("u1", &TubeImportReviewCreateRequest { channels })
            .unwrap();
        (dir, store)
    }

    fn decided() -> ChannelKinds {
        ChannelKinds::from([
            (
                ARTIST.to_string(),
                ChannelKindState::Decided(TubeImportKind::Artist),
            ),
            (OTHER.to_string(), ChannelKindState::GaveUp),
            (
                GONE.to_string(),
                ChannelKindState::Decided(TubeImportKind::Unavailable),
            ),
        ])
    }

    fn load(store: &TubeAccountStore, kinds: ChannelKinds) -> TubeImportReview {
        store
            .load_import_review("u1", |_| kinds, true)
            .unwrap()
            .expect("pending review")
    }

    fn select(store: &TubeAccountStore, review_id: &str, selection: TubeImportSelection) {
        let req = TubeImportReviewSelectionRequest {
            review_id: review_id.into(),
            selection,
        };
        store
            .select_import_review("u1", &req, |_| decided())
            .unwrap();
    }

    #[test]
    fn lookup_results_group_the_channels_and_drive_progress() {
        let (_dir, store) = setup();

        let before = load(&store, ChannelKinds::new());
        assert_eq!((before.status.to_check, before.status.checked), (3, 0));
        assert!(before.status.check_paused);

        let after = load(&store, decided());
        let kinds: Vec<_> = after.items.iter().map(|item| item.kind).collect();
        assert_eq!(
            kinds,
            [
                TubeImportKind::Topic,
                TubeImportKind::Artist,
                TubeImportKind::Unchecked,
                TubeImportKind::Unavailable,
            ]
        );
        assert_eq!((after.status.to_check, after.status.checked), (3, 3));
        assert!(!after.status.check_paused, "nothing left to hold back");
    }

    #[test]
    fn group_toggle_clears_only_that_groups_overrides() {
        let (_dir, store) = setup();
        let review_id = load(&store, decided()).review_id;
        select(
            &store,
            &review_id,
            TubeImportSelection::Channels {
                channel_ids: vec![ARTIST.into(), TOPIC.into(), "UCnotinthisimport".into()],
                selected: true,
            },
        );
        select(
            &store,
            &review_id,
            TubeImportSelection::Group {
                kind: TubeImportKind::Artist,
                selected: true,
            },
        );

        let review = load(&store, decided());
        assert!(review.defaults.artist);
        assert_eq!(review.items[0].selected, Some(true));
        assert_eq!(review.items[1].selected, None);
    }

    #[test]
    fn import_keeps_the_review_until_lookups_finish() {
        let (_dir, store) = setup();
        let review_id = load(&store, ChannelKinds::new()).review_id;
        let commit = |id: &str, kinds: ChannelKinds| {
            let req = TubeImportReviewCommitRequest {
                review_id: review_id.clone(),
                channel_ids: vec![id.into(), id.into()],
            };
            store.commit_import_review("u1", &req, |_| kinds).unwrap().0
        };

        let first = commit(TOPIC, ChannelKinds::new());
        assert_eq!((first.imported, first.finished), (1, false));
        assert_eq!(first.still_checking, 3);

        // Subscribing elsewhere counts as done, so progress only moves forward.
        store
            .subscribe(
                "u1",
                &TubeSubscribeRequest {
                    channel_id: OTHER.into(),
                    name: None,
                    handle: None,
                    avatar_url: None,
                    verified: None,
                    notify: None,
                },
            )
            .unwrap();
        let status = store
            .import_review_status("u1", |_| ChannelKinds::new(), false)
            .unwrap();
        assert_eq!(
            (status.channels, status.to_check, status.checked),
            (2, 3, 1)
        );
        let pending: Vec<_> = store
            .list_review_lookups()
            .unwrap()
            .into_iter()
            .map(|lookup| lookup.channel_id)
            .collect();
        assert_eq!(pending, [ARTIST, GONE]);

        let last = commit(ARTIST, decided());
        assert_eq!((last.imported, last.finished), (1, true));
        assert_eq!(last.subscribed_total, 3);
        assert!(store.list_review_lookups().unwrap().is_empty());
        assert!(
            !store
                .import_review_status("u1", |_| ChannelKinds::new(), false)
                .unwrap()
                .active
        );
    }
}
