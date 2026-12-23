//! Per-user McHub YouTube state persisted in `mchub.sqlite` (schema v15): subscriptions,
//! channel groups, watch history / resume, playlists, saved remote playlists, preferences,
//! batched imports, full export, and admin access toggles.

use super::filters::CompiledTubeFilters;
use super::signals::{forget_watch_signals, WatchedPart};
use super::{
    clean_text, finite_non_negative, normalize_stored_img_url, now_iso, proxied_img_url,
    random_hex, video_thumbnail_url, TubeWatchedMark,
};
use crate::crypto::Crypto;
use crate::db::{Db, FORMER_MEMBER_USER_ID, SYSTEM_BOT_USER_ID};
use crate::error::{ApiError, ApiResult};
use axum::http::StatusCode;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{
    SponsorAction, TubeAdminUserRow, TubeChannelGroup, TubeChannelGroupRequest, TubeCodecPref,
    TubeCreatePlaylistRequest, TubeDeleteAllSubscriptionsResult, TubeExportPayload,
    TubeHistoryResponse, TubeImportHistoryRequest, TubeImportResult,
    TubeImportSubscriptionsRequest, TubeLayoutMode, TubePlaylistDetail, TubePlaylistItem,
    TubePlaylistItemAddRequest, TubePlaylistItemReorderRequest, TubePlaylistKind,
    TubePlaylistSummary, TubePrefs, TubePrefsEnvelope, TubeProgressRequest, TubeQualityPref,
    TubeRemotePlaylistSummary, TubeSubscribeRequest, TubeSubscriptionBulkAction,
    TubeSubscriptionBulkRequest, TubeSubscriptionBulkResult, TubeSubscriptionItem,
    TubeSubscriptionRestoreRequest, TubeSubscriptionRestoreResult, TubeUpdatePlaylistRequest,
    TubeWatchHistoryItem, TubeWatchedMode, SPONSORBLOCK_CATEGORIES, TUBE_MAX_GROUP_NAME_CHARS,
    TUBE_MAX_HISTORY_ITEMS, TUBE_MAX_IMPORT_BATCH_ITEMS, TUBE_MAX_PLAYLIST_DESC_CHARS,
    TUBE_MAX_PLAYLIST_TITLE_CHARS, TUBE_MAX_PREFS_BYTES, TUBE_MAX_SUBSCRIPTIONS,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{HashMap, HashSet};

pub const TUBE_MAX_GROUPS_PER_USER: usize = 100;
pub const TUBE_MAX_PLAYLISTS_PER_USER: usize = 200;
pub const TUBE_MAX_PLAYLIST_ITEMS: usize = 5_000;
pub const TUBE_MAX_SAVED_REMOTE_PLAYLISTS: usize = 500;
pub const TUBE_HISTORY_PAGE_MAX: usize = 100;
/// Gap between adjacent playlist `sort_key`s.
pub const PLAYLIST_SORT_GAP: i64 = 1024;
const MAX_TITLE_CHARS: usize = 300;
pub(super) const MAX_CHANNEL_NAME_CHARS: usize = 200;
const MAX_LANG_CHARS: usize = 16;

/// Completion rule: `>= 90%` watched, or `< 30s` remaining on videos of at least two minutes
/// (the remaining-time rule is skipped for short clips so they don't complete on open).
pub fn is_watch_completed(position_secs: f64, duration_secs: f64) -> bool {
    if !(duration_secs.is_finite() && duration_secs > 0.0 && position_secs.is_finite()) {
        return false;
    }
    position_secs >= duration_secs * 0.9
        || (duration_secs >= 120.0 && position_secs > 0.0 && duration_secs - position_secs < 30.0)
}

fn builtin_title(kind: TubePlaylistKind) -> &'static str {
    match kind {
        TubePlaylistKind::WatchLater => "Watch Later",
        TubePlaylistKind::Liked => "Liked Videos",
        _ => "Playlist",
    }
}

fn is_builtin(kind: TubePlaylistKind) -> bool {
    matches!(kind, TubePlaylistKind::WatchLater | TubePlaylistKind::Liked)
}

fn to_i64(n: usize) -> i64 {
    i64::try_from(n).unwrap_or(i64::MAX)
}

fn to_usize(n: i64) -> usize {
    usize::try_from(n).unwrap_or(0)
}

pub(super) fn json_ids(values: &[String]) -> ApiResult<String> {
    Ok(serde_json::to_string(values)?)
}

fn parse_json_ids(raw: Option<String>) -> Vec<String> {
    raw.and_then(|s| serde_json::from_str::<Vec<Option<String>>>(&s).ok())
        .map(|v| v.into_iter().flatten().collect())
        .unwrap_or_default()
}

fn require_video_id(video_id: &str) -> ApiResult<()> {
    if mchub_models::is_valid_yt_video_id(video_id) {
        Ok(())
    } else {
        Err(ApiError::BadRequest("Invalid YouTube video id".into()))
    }
}

fn require_channel_id(channel_id: &str) -> ApiResult<()> {
    if mchub_models::is_valid_yt_channel_id(channel_id) {
        Ok(())
    } else {
        Err(ApiError::BadRequest("Invalid YouTube channel id".into()))
    }
}

fn optional_channel_id(raw: Option<&str>) -> ApiResult<String> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(String::new()),
        Some(id) => {
            require_channel_id(id)?;
            Ok(id.to_string())
        }
    }
}

pub(super) fn clean_handle(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    let with_at = if trimmed.starts_with('@') {
        trimmed.to_string()
    } else {
        format!("@{trimmed}")
    };
    mchub_models::is_valid_yt_handle(&with_at).then_some(with_at)
}

fn clean_lang(raw: Option<String>) -> Option<String> {
    let value = raw?.trim().to_string();
    let ok = !value.is_empty()
        && value.len() <= MAX_LANG_CHARS
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
    ok.then_some(value)
}

fn is_valid_sb_user_id(raw: &str) -> bool {
    (16..=128).contains(&raw.len()) && raw.bytes().all(|b| b.is_ascii_alphanumeric())
}

/// Normalizes an RFC 3339 timestamp to McHub's canonical millisecond UTC form (sortable as
/// text); future timestamps are clamped to now.
fn canonical_timestamp(raw: &str) -> Option<String> {
    let parsed = DateTime::parse_from_rfc3339(raw.trim()).ok()?;
    let utc = parsed.with_timezone(&Utc);
    let now = Utc::now();
    let clamped = if utc > now + ChronoDuration::days(1) {
        now
    } else {
        utc
    };
    Some(clamped.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn encode_history_cursor(watched_at: &str, video_id: &str) -> String {
    URL_SAFE_NO_PAD.encode(format!("{watched_at}\n{video_id}"))
}

fn decode_history_cursor(raw: &str) -> Option<(String, String)> {
    let bytes = URL_SAFE_NO_PAD.decode(raw.trim().as_bytes()).ok()?;
    let text = String::from_utf8(bytes).ok()?;
    let (ts, vid) = text.split_once('\n')?;
    (mchub_models::is_valid_yt_video_id(vid) && ts.len() <= 64)
        .then(|| (ts.to_string(), vid.to_string()))
}

fn escape_like(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('%');
    for c in raw.chars() {
        if matches!(c, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// Normalizes preference values: unknown enum variants fall back to defaults, unknown
/// SponsorBlock categories/actions are dropped, list entries are trimmed and de-duplicated,
/// and filter caps + regex syntax are validated.
pub fn normalize_prefs(mut prefs: TubePrefs) -> ApiResult<TubePrefs> {
    prefs.version = prefs.version.max(1);
    prefs.quality = match prefs.quality {
        TubeQualityPref::MaxHeight(0) | TubeQualityPref::Unknown => TubeQualityPref::Auto,
        TubeQualityPref::MaxHeight(h) => TubeQualityPref::MaxHeight(h.clamp(144, 4320)),
        TubeQualityPref::Auto => TubeQualityPref::Auto,
    };
    if prefs.codec == TubeCodecPref::Unknown {
        prefs.codec = TubeCodecPref::Auto;
    }
    if prefs.layout == TubeLayoutMode::Unknown {
        prefs.layout = TubeLayoutMode::Grid;
    }
    if prefs.filters.watched == TubeWatchedMode::Unknown {
        prefs.filters.watched = TubeWatchedMode::Show;
    }
    prefs.audio_lang = clean_lang(prefs.audio_lang.take());
    prefs.captions_lang = clean_lang(prefs.captions_lang.take());

    let sb = &mut prefs.sponsorblock;
    sb.categories.retain(|category, action| {
        SPONSORBLOCK_CATEGORIES.contains(&category.as_str()) && *action != SponsorAction::Unknown
    });
    sb.min_segment_secs = if sb.min_segment_secs.is_finite() {
        sb.min_segment_secs.clamp(0.0, 30.0)
    } else {
        1.0
    };
    if let Some(id) = sb.user_id.as_deref().map(str::trim) {
        if id.is_empty() {
            sb.user_id = None;
        } else if !is_valid_sb_user_id(id) {
            return Err(ApiError::BadRequest(
                "SponsorBlock user id must be 16-128 alphanumeric characters".into(),
            ));
        } else {
            sb.user_id = Some(id.to_string());
        }
    }

    let filters = &mut prefs.filters;
    for list in [
        &mut filters.blocked_channels,
        &mut filters.keywords,
        &mut filters.regex,
    ] {
        let mut seen = HashSet::new();
        list.retain_mut(|entry| {
            *entry = entry.trim().to_string();
            !entry.is_empty() && seen.insert(entry.clone())
        });
    }
    if filters.min_secs == Some(0) {
        filters.min_secs = None;
    }
    if filters.max_secs == Some(0) {
        filters.max_secs = None;
    }
    CompiledTubeFilters::compile(filters)?;
    Ok(prefs)
}

#[derive(Clone)]
pub struct TubeAccountStore {
    db: Db,
    crypto: Crypto,
}

impl TubeAccountStore {
    pub fn new(db: Db, crypto: Crypto) -> Self {
        Self { db, crypto }
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    fn thumb(&self, video_id: &str) -> String {
        video_thumbnail_url(&self.crypto, video_id)
    }

    // =========================================================================================
    // Subscriptions
    // =========================================================================================

    pub fn list_subscriptions(&self, user_id: &str) -> ApiResult<Vec<TubeSubscriptionItem>> {
        let conn = self.db.conn()?;
        self.query_subscriptions(&conn, user_id, None)
    }

    /// Reads subscriptions and channel groups inside a single read transaction so both lists
    /// reflect a consistent snapshot.
    pub fn get_subscriptions_snapshot(
        &self,
        user_id: &str,
    ) -> ApiResult<(Vec<TubeSubscriptionItem>, Vec<TubeChannelGroup>)> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction()?;
        let items = self.query_subscriptions(&tx, user_id, None)?;
        let groups = query_groups(&tx, user_id, None)?;
        tx.commit()?;
        Ok((items, groups))
    }

    fn query_subscriptions(
        &self,
        conn: &Connection,
        user_id: &str,
        only_channel: Option<&str>,
    ) -> ApiResult<Vec<TubeSubscriptionItem>> {
        let mut stmt = conn.prepare_cached(&format!(
            "{SUBSCRIPTION_SELECT}
             WHERE s.user_id = ?1 AND (?2 IS NULL OR s.channel_id = ?2)
             {SUBSCRIPTION_ORDER}"
        ))?;
        let rows = stmt.query_map(params![user_id, only_channel], map_subscription_row)?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn query_subscriptions_in(
        &self,
        conn: &Connection,
        user_id: &str,
        channel_ids: &[String],
    ) -> ApiResult<Vec<TubeSubscriptionItem>> {
        if channel_ids.is_empty() {
            return Ok(Vec::new());
        }
        let mut stmt = conn.prepare_cached(&format!(
            "{SUBSCRIPTION_SELECT}
             WHERE s.user_id = ?1
               AND s.channel_id IN (SELECT value FROM json_each(?2))
             {SUBSCRIPTION_ORDER}"
        ))?;
        let rows = stmt.query_map(
            params![user_id, json_ids(channel_ids)?],
            map_subscription_row,
        )?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Subscribes (or refreshes metadata of an existing subscription), enforcing
    /// `TUBE_MAX_SUBSCRIPTIONS` for new channels.
    pub fn subscribe(
        &self,
        user_id: &str,
        req: &TubeSubscribeRequest,
    ) -> ApiResult<TubeSubscriptionItem> {
        let channel_id = req.channel_id.trim();
        require_channel_id(channel_id)?;
        let name = req
            .name
            .as_deref()
            .map(|n| clean_text(n, MAX_CHANNEL_NAME_CHARS))
            .unwrap_or_default();
        let handle = clean_handle(req.handle.as_deref());
        let avatar = req.avatar_url.as_deref().and_then(normalize_stored_img_url);

        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists = subscription_exists(&tx, user_id, channel_id)?;
        if !exists && subscription_count(&tx, user_id)? >= TUBE_MAX_SUBSCRIPTIONS {
            return Err(ApiError::UnprocessableEntity(format!(
                "Subscription limit reached ({TUBE_MAX_SUBSCRIPTIONS} channels)"
            )));
        }
        tx.execute(
            "INSERT INTO tube_subscriptions (
                 user_id, channel_id, channel_name, channel_handle, channel_avatar_url,
                 verified, notify, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, COALESCE(?6, 0), COALESCE(?7, 0), ?8)
             ON CONFLICT(user_id, channel_id) DO UPDATE SET
                 channel_name = CASE WHEN excluded.channel_name <> ''
                                     THEN excluded.channel_name
                                     ELSE tube_subscriptions.channel_name END,
                 channel_handle = COALESCE(excluded.channel_handle, tube_subscriptions.channel_handle),
                 channel_avatar_url = COALESCE(excluded.channel_avatar_url, tube_subscriptions.channel_avatar_url),
                 verified = COALESCE(?6, tube_subscriptions.verified),
                 notify = COALESCE(?7, tube_subscriptions.notify)",
            params![
                user_id,
                channel_id,
                name,
                handle,
                avatar,
                req.verified.map(i64::from),
                req.notify.map(i64::from),
                now_iso()
            ],
        )?;
        let item = self
            .query_subscriptions(&tx, user_id, Some(channel_id))?
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::Internal("Subscription vanished after upsert".into()))?;
        tx.commit()?;
        Ok(item)
    }

    /// Removes a subscription and the channel's membership in the user's groups.
    pub fn unsubscribe(&self, user_id: &str, channel_id: &str) -> ApiResult<bool> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM tube_subscriptions WHERE user_id = ?1 AND channel_id = ?2",
            params![user_id, channel_id],
        )?;
        tx.execute(
            "DELETE FROM tube_channel_group_members
             WHERE channel_id = ?2
               AND group_id IN (SELECT id FROM tube_channel_groups WHERE user_id = ?1)",
            params![user_id, channel_id],
        )?;
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Applies an atomic bulk mutation (`unsubscribe`, `add_to_group`, `remove_from_group`)
    /// across validated channel ids and returns authoritative post-mutation counts and groups.
    pub fn bulk_subscriptions(
        &self,
        user_id: &str,
        req: &TubeSubscriptionBulkRequest,
    ) -> ApiResult<TubeSubscriptionBulkResult> {
        if req.channel_ids.is_empty() {
            return Err(ApiError::BadRequest(
                "At least one channel id is required".into(),
            ));
        }
        if req.channel_ids.len() > TUBE_MAX_SUBSCRIPTIONS {
            return Err(ApiError::BadRequest(format!(
                "Bulk operations are limited to {TUBE_MAX_SUBSCRIPTIONS} channels"
            )));
        }
        let mut seen = HashSet::with_capacity(req.channel_ids.len());
        let mut deduped = Vec::with_capacity(req.channel_ids.len());
        for raw in &req.channel_ids {
            let id = raw.trim();
            require_channel_id(id)?;
            if seen.insert(id.to_string()) {
                deduped.push(id.to_string());
            }
        }
        let ids_json = json_ids(&deduped)?;

        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (affected, missing, removed) = match &req.action {
            TubeSubscriptionBulkAction::Unsubscribe => {
                let removed = self.query_subscriptions_in(&tx, user_id, &deduped)?;
                tx.execute(
                    "DELETE FROM tube_channel_group_members
                     WHERE group_id IN (SELECT id FROM tube_channel_groups WHERE user_id = ?1)
                       AND channel_id IN (SELECT value FROM json_each(?2))",
                    params![user_id, ids_json],
                )?;
                tx.execute(
                    "DELETE FROM tube_subscriptions
                     WHERE user_id = ?1
                       AND channel_id IN (SELECT value FROM json_each(?2))",
                    params![user_id, ids_json],
                )?;
                let affected = removed.len();
                let missing = deduped.len().saturating_sub(affected);
                (affected, missing, removed)
            }
            TubeSubscriptionBulkAction::AddToGroup { group_id } => {
                require_owned_group(&tx, user_id, group_id)?;
                let affected = tx.execute(
                    "INSERT OR IGNORE INTO tube_channel_group_members (group_id, channel_id)
                     SELECT ?1, s.channel_id
                     FROM tube_subscriptions s
                     WHERE s.user_id = ?2
                       AND s.channel_id IN (SELECT value FROM json_each(?3))",
                    params![group_id, user_id, ids_json],
                )?;
                let missing = deduped.len().saturating_sub(affected);
                (affected, missing, Vec::new())
            }
            TubeSubscriptionBulkAction::RemoveFromGroup { group_id } => {
                require_owned_group(&tx, user_id, group_id)?;
                let affected = tx.execute(
                    "DELETE FROM tube_channel_group_members
                     WHERE group_id = ?1
                       AND channel_id IN (SELECT value FROM json_each(?2))",
                    params![group_id, ids_json],
                )?;
                let missing = deduped.len().saturating_sub(affected);
                (affected, missing, Vec::new())
            }
        };
        let groups = query_groups(&tx, user_id, None)?;
        let total = subscription_count(&tx, user_id)?;
        tx.commit()?;
        Ok(TubeSubscriptionBulkResult {
            affected,
            missing,
            removed,
            groups,
            total,
        })
    }

    /// Removes all subscriptions for `user_id` after verifying the caller's expected count
    /// (returning `409 Conflict` with code `subscription_count_changed` on mismatch).
    pub fn delete_all_subscriptions(
        &self,
        user_id: &str,
        expected_count: usize,
        delete_groups: bool,
    ) -> ApiResult<TubeDeleteAllSubscriptionsResult> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count = subscription_count(&tx, user_id)?;
        if count != expected_count {
            return Err(ApiError::with_code(
                StatusCode::CONFLICT,
                "subscription_count_changed",
                "Your subscriptions changed — review the current list and try again",
            ));
        }
        let removed = self.query_subscriptions(&tx, user_id, None)?;
        tx.execute(
            "DELETE FROM tube_channel_group_members
             WHERE group_id IN (SELECT id FROM tube_channel_groups WHERE user_id = ?1)",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM tube_subscriptions WHERE user_id = ?1",
            params![user_id],
        )?;
        let groups_deleted = if delete_groups {
            tx.execute(
                "DELETE FROM tube_channel_groups WHERE user_id = ?1",
                params![user_id],
            )?
        } else {
            0
        };
        let groups = query_groups(&tx, user_id, None)?;
        tx.commit()?;
        Ok(TubeDeleteAllSubscriptionsResult {
            removed,
            groups_deleted,
            groups,
        })
    }

    /// Restores previously removed subscriptions (including original timestamps, metadata,
    /// normalized avatars, and memberships for groups still owned by the user). Returns the
    /// restore summary alongside the deduplicated list of valid restored/existing channel ids
    /// so callers can register them in the channel cache outside the account transaction.
    pub fn restore_subscriptions(
        &self,
        user_id: &str,
        req: &TubeSubscriptionRestoreRequest,
    ) -> ApiResult<(TubeSubscriptionRestoreResult, Vec<String>)> {
        if req.items.len() > TUBE_MAX_SUBSCRIPTIONS {
            return Err(ApiError::PayloadTooLarge(format!(
                "Restore requests are limited to {TUBE_MAX_SUBSCRIPTIONS} channels"
            )));
        }
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut total = subscription_count(&tx, user_id)?;
        let owned_groups: HashSet<String> = {
            let mut stmt =
                tx.prepare_cached("SELECT id FROM tube_channel_groups WHERE user_id = ?1")?;
            let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
            rows.collect::<Result<HashSet<_>, _>>()?
        };
        let mut imported = 0usize;
        let mut skipped = 0usize;
        let mut restored_ids = Vec::new();
        let mut seen_restored = HashSet::new();
        {
            let mut insert_sub = tx.prepare_cached(
                "INSERT OR IGNORE INTO tube_subscriptions (
                     user_id, channel_id, channel_name, channel_handle, channel_avatar_url,
                     verified, notify, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            let mut insert_member = tx.prepare_cached(
                "INSERT OR IGNORE INTO tube_channel_group_members (group_id, channel_id)
                 VALUES (?1, ?2)",
            )?;
            for item in &req.items {
                let channel_id = item.channel_id.trim();
                if !mchub_models::is_valid_yt_channel_id(channel_id) {
                    skipped += 1;
                    continue;
                }
                if subscription_exists(&tx, user_id, channel_id)? {
                    skipped += 1;
                    if seen_restored.insert(channel_id.to_string()) {
                        restored_ids.push(channel_id.to_string());
                    }
                } else {
                    if total >= TUBE_MAX_SUBSCRIPTIONS {
                        skipped += 1;
                        continue;
                    }
                    let name = clean_text(&item.name, MAX_CHANNEL_NAME_CHARS);
                    let handle = clean_handle(item.handle.as_deref());
                    let avatar = item
                        .avatar_url
                        .as_deref()
                        .and_then(normalize_stored_img_url);
                    let created_at =
                        canonical_timestamp(&item.subscribed_at).unwrap_or_else(now_iso);
                    let inserted = insert_sub.execute(params![
                        user_id,
                        channel_id,
                        name,
                        handle,
                        avatar,
                        i64::from(item.verified),
                        i64::from(item.notify),
                        created_at,
                    ])?;
                    if inserted > 0 {
                        imported += 1;
                        total += 1;
                        if seen_restored.insert(channel_id.to_string()) {
                            restored_ids.push(channel_id.to_string());
                        }
                    } else {
                        skipped += 1;
                    }
                }
                for gid in &item.group_ids {
                    if owned_groups.contains(gid) {
                        insert_member.execute(params![gid, channel_id])?;
                    }
                }
            }
        }
        let groups = query_groups(&tx, user_id, None)?;
        tx.commit()?;
        Ok((
            TubeSubscriptionRestoreResult {
                imported,
                skipped,
                total_count: total,
                groups,
            },
            restored_ids,
        ))
    }

    pub fn is_subscribed(&self, user_id: &str, channel_id: &str) -> ApiResult<bool> {
        let conn = self.db.conn()?;
        subscription_exists(&conn, user_id, channel_id)
    }

    pub fn list_subscribed_channel_ids(&self, user_id: &str) -> ApiResult<Vec<String>> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT channel_id FROM tube_subscriptions WHERE user_id = ?1 ORDER BY channel_id",
        )?;
        let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Distinct channel ids subscribed by tube-enabled users active within the window
    /// (recent login / session activity). Drives the shared background feed poller.
    pub fn list_all_active_channel_ids(&self, active_within_days: i64) -> ApiResult<Vec<String>> {
        let cutoff = (Utc::now() - ChronoDuration::days(active_within_days.clamp(1, 3_650)))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT s.channel_id
             FROM tube_subscriptions s
             JOIN users u ON u.id = s.user_id
             WHERE u.tube_enabled = 1
               AND (u.updated_at >= ?1
                    OR EXISTS (SELECT 1 FROM sessions se
                               WHERE se.user_id = u.id
                                 AND COALESCE(se.last_seen_at, se.created_at) >= ?1))
             ORDER BY s.channel_id",
        )?;
        let rows = stmt.query_map(params![cutoff], |r| r.get::<_, String>(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    // =========================================================================================
    // Channel groups
    // =========================================================================================

    pub fn list_groups(&self, user_id: &str) -> ApiResult<Vec<TubeChannelGroup>> {
        let conn = self.db.conn()?;
        query_groups(&conn, user_id, None)
    }

    pub fn create_group(
        &self,
        user_id: &str,
        req: &TubeChannelGroupRequest,
    ) -> ApiResult<TubeChannelGroup> {
        let name = validate_group_name(&req.name)?;
        let channel_ids = validate_group_channels(&req.channel_ids)?;
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (count, max_order): (i64, Option<i64>) = tx.query_row(
            "SELECT COUNT(*), MAX(sort_order) FROM tube_channel_groups WHERE user_id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if to_usize(count) >= TUBE_MAX_GROUPS_PER_USER {
            return Err(ApiError::UnprocessableEntity(format!(
                "Channel group limit reached ({TUBE_MAX_GROUPS_PER_USER})"
            )));
        }
        let id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO tube_channel_groups (id, user_id, name, sort_order, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, user_id, name, max_order.unwrap_or(-1) + 1, now_iso()],
        )?;
        replace_group_members(&tx, &id, &channel_ids)?;
        let group = query_groups(&tx, user_id, Some(&id))?
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::Internal("Channel group vanished after insert".into()))?;
        tx.commit()?;
        Ok(group)
    }

    /// Renames a group and replaces its channel list.
    pub fn update_group(
        &self,
        user_id: &str,
        group_id: &str,
        req: &TubeChannelGroupRequest,
    ) -> ApiResult<TubeChannelGroup> {
        let name = validate_group_name(&req.name)?;
        let channel_ids = validate_group_channels(&req.channel_ids)?;
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let updated = tx.execute(
            "UPDATE tube_channel_groups SET name = ?3 WHERE id = ?1 AND user_id = ?2",
            params![group_id, user_id, name],
        )?;
        if updated == 0 {
            return Err(ApiError::NotFound("Channel group not found".into()));
        }
        replace_group_members(&tx, group_id, &channel_ids)?;
        let group = query_groups(&tx, user_id, Some(group_id))?
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::NotFound("Channel group not found".into()))?;
        tx.commit()?;
        Ok(group)
    }

    pub fn delete_group(&self, user_id: &str, group_id: &str) -> ApiResult<bool> {
        let conn = self.db.conn()?;
        Ok(conn.execute(
            "DELETE FROM tube_channel_groups WHERE id = ?1 AND user_id = ?2",
            params![group_id, user_id],
        )? > 0)
    }

    pub fn group_channel_ids(&self, user_id: &str, group_id: &str) -> ApiResult<Vec<String>> {
        let conn = self.db.conn()?;
        query_groups(&conn, user_id, Some(group_id))?
            .into_iter()
            .next()
            .map(|g| g.channel_ids)
            .ok_or_else(|| ApiError::NotFound("Channel group not found".into()))
    }

    // =========================================================================================
    // Watch history & resume
    // =========================================================================================

    pub fn list_history(
        &self,
        user_id: &str,
        q: Option<&str>,
        cursor: Option<&str>,
        limit: usize,
    ) -> ApiResult<TubeHistoryResponse> {
        let limit = limit.clamp(1, TUBE_HISTORY_PAGE_MAX);
        let pattern = q
            .map(|s| clean_text(s, 100))
            .filter(|s| !s.is_empty())
            .map(|s| escape_like(&s));
        let cursor = match cursor.map(str::trim).filter(|c| !c.is_empty()) {
            Some(raw) => Some(
                decode_history_cursor(raw)
                    .ok_or_else(|| ApiError::BadRequest("Invalid history cursor".into()))?,
            ),
            None => None,
        };
        let paused = self.get_prefs(user_id)?.prefs.history_paused;
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare_cached(&format!(
            "{HISTORY_SELECT}
             WHERE user_id = ?1
               AND (?2 IS NULL OR title LIKE ?2 ESCAPE '\\' OR channel_name LIKE ?2 ESCAPE '\\')
               AND (?3 IS NULL OR watched_at < ?3 OR (watched_at = ?3 AND video_id < ?4))
             ORDER BY watched_at DESC, video_id DESC
             LIMIT ?5"
        ))?;
        let rows = stmt.query_map(
            params![
                user_id,
                pattern,
                cursor.as_ref().map(|c| c.0.as_str()),
                cursor.as_ref().map(|c| c.1.as_str()),
                to_i64(limit + 1)
            ],
            |r| self.map_history(r),
        )?;
        let mut items = rows.collect::<Result<Vec<_>, _>>()?;
        let next_cursor = if items.len() > limit {
            items.truncate(limit);
            items
                .last()
                .map(|i| encode_history_cursor(&i.watched_at, &i.video_id))
        } else {
            None
        };
        Ok(TubeHistoryResponse {
            items,
            next_cursor,
            paused,
        })
    }

    fn map_history(&self, r: &rusqlite::Row<'_>) -> rusqlite::Result<TubeWatchHistoryItem> {
        let video_id: String = r.get(0)?;
        Ok(TubeWatchHistoryItem {
            thumbnail_url: self.thumb(&video_id),
            video_id,
            title: r.get(1)?,
            channel_id: r.get(2)?,
            channel_name: r.get(3)?,
            position_secs: r.get(4)?,
            duration_secs: r.get(5)?,
            completed: r.get::<_, i64>(6)? != 0,
            watched_at: r.get(7)?,
            updated_by_device_id: r.get(8)?,
        })
    }

    pub fn get_watch_state(
        &self,
        user_id: &str,
        video_id: &str,
    ) -> ApiResult<Option<TubeWatchHistoryItem>> {
        let conn = self.db.conn()?;
        Ok(conn
            .query_row(
                &format!("{HISTORY_SELECT} WHERE user_id = ?1 AND video_id = ?2"),
                params![user_id, video_id],
                |r| self.map_history(r),
            )
            .optional()?)
    }

    /// Progress marks for the given videos (missing ids are simply absent).
    pub fn get_watched_map(
        &self,
        user_id: &str,
        video_ids: &[String],
    ) -> ApiResult<HashMap<String, TubeWatchedMark>> {
        if video_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT video_id, position_secs, duration_secs, completed FROM tube_watch
             WHERE user_id = ?1 AND video_id IN (SELECT value FROM json_each(?2))",
        )?;
        let rows = stmt.query_map(params![user_id, json_ids(video_ids)?], |r| {
            Ok((
                r.get::<_, String>(0)?,
                TubeWatchedMark {
                    position_secs: r.get(1)?,
                    duration_secs: r.get(2)?,
                    completed: r.get::<_, i64>(3)? != 0,
                },
            ))
        })?;
        Ok(rows.collect::<Result<HashMap<_, _>, _>>()?)
    }

    /// Records playback progress. Returns `None` (and stores nothing) while history is paused.
    pub fn record_progress(
        &self,
        user_id: &str,
        req: &TubeProgressRequest,
    ) -> ApiResult<Option<TubeWatchHistoryItem>> {
        let video_id = req.video_id.trim();
        require_video_id(video_id)?;
        let prefs = self.get_prefs(user_id)?.prefs;
        if prefs.history_paused {
            return Ok(None);
        }
        let duration = finite_non_negative(req.duration_secs);
        let mut position = finite_non_negative(req.position_secs);
        if duration > 0.0 {
            position = position.min(duration);
        }
        let completed = is_watch_completed(position, duration);
        let channel_id = optional_channel_id(req.channel_id.as_deref())?;
        let title = req.title.as_deref().map(|t| clean_text(t, MAX_TITLE_CHARS));
        let channel_name = req
            .channel_name
            .as_deref()
            .map(|n| clean_text(n, MAX_CHANNEL_NAME_CHARS));
        let device_id = req
            .device_id
            .as_deref()
            .map(|d| clean_text(d, 128))
            .unwrap_or_default();

        // `Some(finished)` when this video is already in their history. What they finished
        // before a reset no longer counts, and neither does what an import says they did.
        let before: Option<bool> = {
            let conn = self.db.conn()?;
            conn.query_row(
                "SELECT w.position_secs, w.duration_secs, NOT EXISTS (
                     SELECT 1 FROM tube_taste_resets r WHERE r.user_id = w.user_id
                       AND w.watched_at < strftime('%Y-%m-%dT%H:%M:%fZ', r.reset_at, 'unixepoch'))
                 FROM tube_watch w WHERE w.user_id = ?1 AND w.video_id = ?2",
                params![user_id, video_id],
                |r| Ok(is_watch_completed(r.get(0)?, r.get(1)?) && r.get::<_, bool>(2)?),
            )
            .optional()?
        };
        self.db.upsert_tube_watch_progress(
            user_id,
            video_id,
            position,
            duration,
            completed,
            title.as_deref(),
            Some(channel_id.as_str()),
            channel_name.as_deref(),
            &device_id,
        )?;
        if before.is_none() {
            self.prune_history(user_id)?;
        }
        if prefs.personalize {
            // Starting a finished video again clears `completed` above. Remember the best
            // result so a rewatch is never mistaken for giving up.
            self.note_watched(
                user_id,
                &WatchedPart {
                    video_id,
                    channel_id: &channel_id,
                    title: title.as_deref().unwrap_or_default(),
                    duration_secs: duration,
                    position_secs: position,
                    completed: completed || before == Some(true),
                    first_report: before.is_none(),
                },
                super::now_unix(),
            )?;
        }
        self.get_watch_state(user_id, video_id)
    }

    fn prune_history(&self, user_id: &str) -> ApiResult<usize> {
        let conn = self.db.conn()?;
        Ok(conn.execute(
            "DELETE FROM tube_watch WHERE user_id = ?1 AND video_id IN (
                 SELECT video_id FROM tube_watch WHERE user_id = ?1
                 ORDER BY watched_at DESC, video_id DESC LIMIT -1 OFFSET ?2
             )",
            params![user_id, to_i64(TUBE_MAX_HISTORY_ITEMS)],
        )?)
    }

    /// Also forgets what "For you" learned from watching it.
    pub fn delete_history_item(&self, user_id: &str, video_id: &str) -> ApiResult<bool> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM tube_watch WHERE user_id = ?1 AND video_id = ?2",
            params![user_id, video_id],
        )?;
        forget_watch_signals(&tx, user_id, Some(video_id))?;
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Also forgets what "For you" learned from watching.
    pub fn clear_history(&self, user_id: &str) -> ApiResult<usize> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let removed = tx.execute(
            "DELETE FROM tube_watch WHERE user_id = ?1",
            params![user_id],
        )?;
        forget_watch_signals(&tx, user_id, None)?;
        tx.commit()?;
        Ok(removed)
    }

    pub fn set_history_paused(&self, user_id: &str, paused: bool) -> ApiResult<TubePrefsEnvelope> {
        let mut prefs = self.get_prefs(user_id)?.prefs;
        prefs.history_paused = paused;
        self.put_prefs(user_id, prefs)
    }

    fn history_count(&self, conn: &Connection, user_id: &str) -> ApiResult<usize> {
        let n: i64 = conn.query_row(
            "SELECT COUNT(*) FROM tube_watch WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )?;
        Ok(to_usize(n))
    }

    // =========================================================================================
    // Playlists
    // =========================================================================================

    /// Returns the id of the user's `WatchLater` / `Liked` singleton, creating it if needed.
    pub fn ensure_builtin_playlist(
        &self,
        user_id: &str,
        kind: TubePlaylistKind,
    ) -> ApiResult<String> {
        if !is_builtin(kind) {
            return Err(ApiError::BadRequest("Not a built-in playlist kind".into()));
        }
        let conn = self.db.conn()?;
        ensure_builtin_with(&conn, user_id, kind)
    }

    pub fn list_playlists(&self, user_id: &str) -> ApiResult<Vec<TubePlaylistSummary>> {
        let conn = self.db.conn()?;
        ensure_builtin_with(&conn, user_id, TubePlaylistKind::WatchLater)?;
        ensure_builtin_with(&conn, user_id, TubePlaylistKind::Liked)?;
        let mut stmt = conn.prepare_cached(&format!(
            "{PLAYLIST_SELECT} WHERE p.user_id = ?1
             ORDER BY CASE p.kind WHEN 'watch_later' THEN 0 WHEN 'liked' THEN 1 ELSE 2 END,
                      p.updated_at DESC, p.id ASC"
        ))?;
        let rows = stmt.query_map(params![user_id], |r| self.map_playlist(r))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    fn map_playlist(&self, r: &rusqlite::Row<'_>) -> rusqlite::Result<TubePlaylistSummary> {
        let cover: Option<String> = r.get(8)?;
        Ok(TubePlaylistSummary {
            id: r.get(0)?,
            kind: TubePlaylistKind::parse(&r.get::<_, String>(1)?),
            title: r.get(2)?,
            description: r.get(3)?,
            item_count: r.get(4)?,
            revision: r.get(5)?,
            cover_thumbnail_url: cover.as_deref().map(|v| self.thumb(v)),
            cover_video_id: cover,
            created_at: r.get(6)?,
            updated_at: r.get(7)?,
        })
    }

    fn playlist_summary_with(
        &self,
        conn: &Connection,
        user_id: &str,
        playlist_id: &str,
    ) -> ApiResult<TubePlaylistSummary> {
        conn.query_row(
            &format!("{PLAYLIST_SELECT} WHERE p.user_id = ?1 AND p.id = ?2"),
            params![user_id, playlist_id],
            |r| self.map_playlist(r),
        )
        .optional()?
        .ok_or_else(|| ApiError::NotFound("Playlist not found".into()))
    }

    pub fn get_playlist(&self, user_id: &str, playlist_id: &str) -> ApiResult<TubePlaylistDetail> {
        let conn = self.db.conn()?;
        self.playlist_detail_with(&conn, user_id, playlist_id)
    }

    fn playlist_detail_with(
        &self,
        conn: &Connection,
        user_id: &str,
        playlist_id: &str,
    ) -> ApiResult<TubePlaylistDetail> {
        let playlist = self.playlist_summary_with(conn, user_id, playlist_id)?;
        let mut stmt = conn.prepare_cached(
            "SELECT video_id, sort_key, title, channel_id, channel_name, duration_secs, added_at
             FROM tube_playlist_items WHERE playlist_id = ?1
             ORDER BY sort_key ASC, added_at ASC",
        )?;
        let rows = stmt.query_map(params![playlist_id], |r| {
            let video_id: String = r.get(0)?;
            Ok(TubePlaylistItem {
                thumbnail_url: self.thumb(&video_id),
                video_id,
                sort_key: r.get(1)?,
                title: r.get(2)?,
                channel_id: r.get(3)?,
                channel_name: r.get(4)?,
                duration_secs: r
                    .get::<_, Option<i64>>(5)?
                    .and_then(|d| u64::try_from(d).ok()),
                added_at: r.get(6)?,
            })
        })?;
        Ok(TubePlaylistDetail {
            playlist,
            items: rows.collect::<Result<Vec<_>, _>>()?,
        })
    }

    pub fn create_playlist(
        &self,
        user_id: &str,
        req: &TubeCreatePlaylistRequest,
    ) -> ApiResult<TubePlaylistSummary> {
        let title = validate_playlist_title(&req.title)?;
        let description = validate_playlist_description(req.description.as_deref())?;
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM tube_playlists WHERE user_id = ?1 AND kind = 'user'",
            params![user_id],
            |r| r.get(0),
        )?;
        if to_usize(count) >= TUBE_MAX_PLAYLISTS_PER_USER {
            return Err(ApiError::UnprocessableEntity(format!(
                "Playlist limit reached ({TUBE_MAX_PLAYLISTS_PER_USER})"
            )));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        tx.execute(
            "INSERT INTO tube_playlists (
                 id, user_id, kind, title, description, item_count, revision, created_at, updated_at
             ) VALUES (?1, ?2, 'user', ?3, ?4, 0, 1, ?5, ?5)",
            params![id, user_id, title, description.unwrap_or_default(), now],
        )?;
        let summary = self.playlist_summary_with(&tx, user_id, &id)?;
        tx.commit()?;
        Ok(summary)
    }

    pub fn update_playlist(
        &self,
        user_id: &str,
        playlist_id: &str,
        req: &TubeUpdatePlaylistRequest,
    ) -> ApiResult<TubePlaylistSummary> {
        let title = req
            .title
            .as_deref()
            .map(validate_playlist_title)
            .transpose()?;
        let description = validate_playlist_description(req.description.as_deref())?;
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let kind = owned_playlist_kind(&tx, user_id, playlist_id)?;
        if title.is_some() && is_builtin(kind) {
            return Err(ApiError::BadRequest(
                "Built-in playlists cannot be renamed".into(),
            ));
        }
        if title.is_some() || req.description.is_some() {
            tx.execute(
                "UPDATE tube_playlists SET
                     title = COALESCE(?2, title),
                     description = CASE WHEN ?3 = 1 THEN ?4 ELSE description END,
                     revision = revision + 1,
                     updated_at = ?5
                 WHERE id = ?1",
                params![
                    playlist_id,
                    title,
                    i64::from(req.description.is_some()),
                    description.unwrap_or_default(),
                    now_iso()
                ],
            )?;
        }
        let summary = self.playlist_summary_with(&tx, user_id, playlist_id)?;
        tx.commit()?;
        Ok(summary)
    }

    /// Deletes a user playlist. Built-in Watch Later / Liked playlists are refused.
    pub fn delete_playlist(&self, user_id: &str, playlist_id: &str) -> ApiResult<bool> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let kind = match owned_playlist_kind(&tx, user_id, playlist_id) {
            Ok(kind) => kind,
            Err(ApiError::NotFound(_)) => return Ok(false),
            Err(err) => return Err(err),
        };
        if is_builtin(kind) {
            return Err(ApiError::BadRequest(
                "Built-in playlists cannot be deleted".into(),
            ));
        }
        let removed = tx.execute(
            "DELETE FROM tube_playlists WHERE id = ?1 AND user_id = ?2",
            params![playlist_id, user_id],
        )?;
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Adds a video (idempotent: an existing entry only has its metadata refreshed). New items
    /// are appended with a 1024 sort-key gap; the Liked playlist prepends instead.
    pub fn add_playlist_item(
        &self,
        user_id: &str,
        playlist_id: &str,
        req: &TubePlaylistItemAddRequest,
    ) -> ApiResult<TubePlaylistSummary> {
        let video_id = req.video_id.trim();
        require_video_id(video_id)?;
        let channel_id = optional_channel_id(Some(req.channel_id.as_str()))?;
        let title = clean_text(&req.title, MAX_TITLE_CHARS);
        let channel_name = clean_text(&req.channel_name, MAX_CHANNEL_NAME_CHARS);
        let duration = req
            .duration_secs
            .map(|d| i64::try_from(d).unwrap_or(i64::MAX));

        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let kind = owned_playlist_kind(&tx, user_id, playlist_id)?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM tube_playlist_items WHERE playlist_id = ?1 AND video_id = ?2",
                params![playlist_id, video_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if exists {
            tx.execute(
                "UPDATE tube_playlist_items SET
                     title = CASE WHEN ?3 <> '' THEN ?3 ELSE title END,
                     channel_id = CASE WHEN ?4 <> '' THEN ?4 ELSE channel_id END,
                     channel_name = CASE WHEN ?5 <> '' THEN ?5 ELSE channel_name END,
                     duration_secs = COALESCE(?6, duration_secs)
                 WHERE playlist_id = ?1 AND video_id = ?2",
                params![
                    playlist_id,
                    video_id,
                    title,
                    channel_id,
                    channel_name,
                    duration
                ],
            )?;
        } else {
            let (count, min_key, max_key): (i64, Option<i64>, Option<i64>) = tx.query_row(
                "SELECT COUNT(*), MIN(sort_key), MAX(sort_key)
                 FROM tube_playlist_items WHERE playlist_id = ?1",
                params![playlist_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
            if to_usize(count) >= TUBE_MAX_PLAYLIST_ITEMS {
                return Err(ApiError::UnprocessableEntity(format!(
                    "Playlist item limit reached ({TUBE_MAX_PLAYLIST_ITEMS})"
                )));
            }
            let sort_key = if kind == TubePlaylistKind::Liked {
                min_key.map_or(PLAYLIST_SORT_GAP, |k| k.saturating_sub(PLAYLIST_SORT_GAP))
            } else {
                max_key.map_or(PLAYLIST_SORT_GAP, |k| k.saturating_add(PLAYLIST_SORT_GAP))
            };
            tx.execute(
                "INSERT INTO tube_playlist_items (
                     playlist_id, video_id, sort_key, title, channel_id, channel_name,
                     duration_secs, added_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    playlist_id,
                    video_id,
                    sort_key,
                    title,
                    channel_id,
                    channel_name,
                    duration,
                    now_iso()
                ],
            )?;
        }
        touch_playlist(&tx, playlist_id)?;
        let summary = self.playlist_summary_with(&tx, user_id, playlist_id)?;
        tx.commit()?;
        Ok(summary)
    }

    pub fn remove_playlist_item(
        &self,
        user_id: &str,
        playlist_id: &str,
        video_id: &str,
    ) -> ApiResult<bool> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        owned_playlist_kind(&tx, user_id, playlist_id)?;
        let removed = tx.execute(
            "DELETE FROM tube_playlist_items WHERE playlist_id = ?1 AND video_id = ?2",
            params![playlist_id, video_id],
        )?;
        if removed > 0 {
            touch_playlist(&tx, playlist_id)?;
        }
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Moves an item to `new_index` (clamped). Uses the midpoint between neighbours, and
    /// rebalances the whole playlist to 1024 gaps when neighbours are adjacent.
    pub fn reorder_playlist_item(
        &self,
        user_id: &str,
        playlist_id: &str,
        req: &TubePlaylistItemReorderRequest,
    ) -> ApiResult<TubePlaylistDetail> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        owned_playlist_kind(&tx, user_id, playlist_id)?;
        let ordered: Vec<(String, i64)> = {
            let mut stmt = tx.prepare_cached(
                "SELECT video_id, sort_key FROM tube_playlist_items WHERE playlist_id = ?1
                 ORDER BY sort_key ASC, added_at ASC",
            )?;
            let rows = stmt.query_map(params![playlist_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        if !ordered.iter().any(|(vid, _)| vid == &req.video_id) {
            return Err(ApiError::NotFound("Playlist item not found".into()));
        }
        let others: Vec<(String, i64)> = ordered
            .into_iter()
            .filter(|(vid, _)| vid != &req.video_id)
            .collect();
        let index = req.new_index.min(others.len());
        let prev = index
            .checked_sub(1)
            .and_then(|i| others.get(i))
            .map(|o| o.1);
        let next = others.get(index).map(|o| o.1);
        let new_key = match (prev, next) {
            (Some(p), Some(n)) if n - p > 1 => Some(p + (n - p) / 2),
            (Some(_), Some(_)) => None,
            (Some(p), None) => Some(p.saturating_add(PLAYLIST_SORT_GAP)),
            (None, Some(n)) => Some(n.saturating_sub(PLAYLIST_SORT_GAP)),
            (None, None) => Some(PLAYLIST_SORT_GAP),
        };
        match new_key {
            Some(key) => {
                tx.execute(
                    "UPDATE tube_playlist_items SET sort_key = ?3
                     WHERE playlist_id = ?1 AND video_id = ?2",
                    params![playlist_id, req.video_id, key],
                )?;
            }
            None => {
                let mut sequence: Vec<String> = others.into_iter().map(|(vid, _)| vid).collect();
                sequence.insert(index, req.video_id.clone());
                let mut stmt = tx.prepare_cached(
                    "UPDATE tube_playlist_items SET sort_key = ?3
                     WHERE playlist_id = ?1 AND video_id = ?2",
                )?;
                for (i, vid) in sequence.iter().enumerate() {
                    stmt.execute(params![
                        playlist_id,
                        vid,
                        to_i64(i + 1).saturating_mul(PLAYLIST_SORT_GAP)
                    ])?;
                }
            }
        }
        touch_playlist(&tx, playlist_id)?;
        let detail = self.playlist_detail_with(&tx, user_id, playlist_id)?;
        tx.commit()?;
        Ok(detail)
    }

    /// Toggles a video in Watch Later / Liked. Returns `true` when the video is now present.
    pub fn toggle_builtin_playlist_item(
        &self,
        user_id: &str,
        kind: TubePlaylistKind,
        req: &TubePlaylistItemAddRequest,
    ) -> ApiResult<bool> {
        require_video_id(req.video_id.trim())?;
        let playlist_id = self.ensure_builtin_playlist(user_id, kind)?;
        if self.remove_playlist_item(user_id, &playlist_id, req.video_id.trim())? {
            Ok(false)
        } else {
            self.add_playlist_item(user_id, &playlist_id, req)?;
            Ok(true)
        }
    }

    /// `(in_watch_later, liked, user_playlist_ids_containing_video)`.
    pub fn video_membership(
        &self,
        user_id: &str,
        video_id: &str,
    ) -> ApiResult<(bool, bool, Vec<String>)> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT p.id, p.kind FROM tube_playlist_items i
             JOIN tube_playlists p ON p.id = i.playlist_id
             WHERE p.user_id = ?1 AND i.video_id = ?2
             ORDER BY p.updated_at DESC",
        )?;
        let rows = stmt.query_map(params![user_id, video_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut watch_later = false;
        let mut liked = false;
        let mut ids = Vec::new();
        for row in rows {
            let (id, kind) = row?;
            match TubePlaylistKind::parse(&kind) {
                TubePlaylistKind::WatchLater => watch_later = true,
                TubePlaylistKind::Liked => liked = true,
                _ => ids.push(id),
            }
        }
        Ok((watch_later, liked, ids))
    }

    pub fn save_remote_playlist(
        &self,
        user_id: &str,
        playlist: &TubeRemotePlaylistSummary,
    ) -> ApiResult<TubeRemotePlaylistSummary> {
        let playlist_id = playlist.playlist_id.trim();
        if !mchub_models::is_valid_yt_playlist_id(playlist_id) {
            return Err(ApiError::BadRequest("Invalid YouTube playlist id".into()));
        }
        let channel_id = optional_channel_id(playlist.channel_id.as_deref())?;
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let exists = tx
            .query_row(
                "SELECT 1 FROM tube_saved_remote_playlists WHERE user_id = ?1 AND playlist_id = ?2",
                params![user_id, playlist_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            let count: i64 = tx.query_row(
                "SELECT COUNT(*) FROM tube_saved_remote_playlists WHERE user_id = ?1",
                params![user_id],
                |r| r.get(0),
            )?;
            if to_usize(count) >= TUBE_MAX_SAVED_REMOTE_PLAYLISTS {
                return Err(ApiError::UnprocessableEntity(format!(
                    "Saved playlist limit reached ({TUBE_MAX_SAVED_REMOTE_PLAYLISTS})"
                )));
            }
        }
        tx.execute(
            "INSERT INTO tube_saved_remote_playlists (
                 user_id, playlist_id, title, channel_id, channel_name, thumbnail_url,
                 video_count, saved_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(user_id, playlist_id) DO UPDATE SET
                 title = CASE WHEN excluded.title <> '' THEN excluded.title
                              ELSE tube_saved_remote_playlists.title END,
                 channel_id = COALESCE(excluded.channel_id, tube_saved_remote_playlists.channel_id),
                 channel_name = COALESCE(excluded.channel_name, tube_saved_remote_playlists.channel_name),
                 thumbnail_url = COALESCE(excluded.thumbnail_url, tube_saved_remote_playlists.thumbnail_url),
                 video_count = COALESCE(excluded.video_count, tube_saved_remote_playlists.video_count)",
            params![
                user_id,
                playlist_id,
                clean_text(&playlist.title, MAX_TITLE_CHARS),
                Some(channel_id).filter(|c| !c.is_empty()),
                playlist
                    .channel_name
                    .as_deref()
                    .map(|n| clean_text(n, MAX_CHANNEL_NAME_CHARS))
                    .filter(|n| !n.is_empty()),
                playlist
                    .thumbnail_url
                    .as_deref()
                    .and_then(normalize_stored_img_url),
                playlist
                    .video_count
                    .map(|c| i64::try_from(c).unwrap_or(i64::MAX)),
                now_iso()
            ],
        )?;
        let saved = self
            .query_saved_remote(&tx, user_id, Some(playlist_id))?
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::Internal("Saved playlist vanished after upsert".into()))?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn remove_remote_playlist(&self, user_id: &str, playlist_id: &str) -> ApiResult<bool> {
        let conn = self.db.conn()?;
        Ok(conn.execute(
            "DELETE FROM tube_saved_remote_playlists WHERE user_id = ?1 AND playlist_id = ?2",
            params![user_id, playlist_id],
        )? > 0)
    }

    pub fn list_saved_remote_playlists(
        &self,
        user_id: &str,
    ) -> ApiResult<Vec<TubeRemotePlaylistSummary>> {
        let conn = self.db.conn()?;
        self.query_saved_remote(&conn, user_id, None)
    }

    pub fn is_remote_playlist_saved(&self, user_id: &str, playlist_id: &str) -> ApiResult<bool> {
        let conn = self.db.conn()?;
        Ok(conn
            .query_row(
                "SELECT 1 FROM tube_saved_remote_playlists WHERE user_id = ?1 AND playlist_id = ?2",
                params![user_id, playlist_id],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    }

    fn query_saved_remote(
        &self,
        conn: &Connection,
        user_id: &str,
        only: Option<&str>,
    ) -> ApiResult<Vec<TubeRemotePlaylistSummary>> {
        let mut stmt = conn.prepare_cached(
            "SELECT playlist_id, title, channel_id, channel_name, thumbnail_url, video_count
             FROM tube_saved_remote_playlists
             WHERE user_id = ?1 AND (?2 IS NULL OR playlist_id = ?2)
             ORDER BY saved_at DESC, playlist_id ASC",
        )?;
        let rows = stmt.query_map(params![user_id, only], |r| {
            let thumb: Option<String> = r.get(4)?;
            Ok(TubeRemotePlaylistSummary {
                playlist_id: r.get(0)?,
                title: r.get(1)?,
                channel_id: r.get(2)?,
                channel_name: r.get(3)?,
                thumbnail_url: thumb
                    .as_deref()
                    .and_then(|raw| proxied_img_url(&self.crypto, raw)),
                video_count: r
                    .get::<_, Option<i64>>(5)?
                    .and_then(|c| u64::try_from(c).ok()),
                saved: true,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    // =========================================================================================
    // Preferences
    // =========================================================================================

    pub fn get_prefs(&self, user_id: &str) -> ApiResult<TubePrefsEnvelope> {
        let conn = self.db.conn()?;
        load_prefs(&conn, user_id)
    }

    /// Validates (size, list caps, regex syntax) and stores preferences, bumping the revision.
    /// An omitted SponsorBlock `user_id` keeps the stored one.
    pub fn put_prefs(&self, user_id: &str, prefs: TubePrefs) -> ApiResult<TubePrefsEnvelope> {
        let mut normalized = normalize_prefs(prefs)?;
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if normalized.sponsorblock.user_id.is_none() {
            normalized.sponsorblock.user_id = load_prefs(&tx, user_id)?.prefs.sponsorblock.user_id;
        }
        let envelope = store_prefs(&tx, user_id, &normalized)?;
        tx.commit()?;
        Ok(envelope)
    }

    /// Returns the user's SponsorBlock private user id, generating and persisting a random
    /// 32-hex id the first time the user votes on or submits a segment.
    pub fn ensure_sponsorblock_user_id(&self, user_id: &str) -> ApiResult<String> {
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut prefs = load_prefs(&tx, user_id)?.prefs;
        if let Some(existing) = prefs.sponsorblock.user_id.clone() {
            return Ok(existing);
        }
        let generated = random_hex(16)?;
        prefs.sponsorblock.user_id = Some(generated.clone());
        store_prefs(&tx, user_id, &prefs)?;
        tx.commit()?;
        Ok(generated)
    }

    // =========================================================================================
    // Imports & export
    // =========================================================================================

    pub fn import_subscriptions_batch(
        &self,
        user_id: &str,
        req: &TubeImportSubscriptionsRequest,
    ) -> ApiResult<TubeImportResult> {
        self.import_subscriptions_batch_with_ids(user_id, req)
            .map(|(result, _)| result)
    }

    /// Imports a batch of subscriptions, backfilling empty names/handles on existing entries
    /// without double-counting them as `imported`, and returns the deduplicated list of valid
    /// subscribed channel ids touched by the batch so callers can register them in the cache
    /// after commit.
    pub fn import_subscriptions_batch_with_ids(
        &self,
        user_id: &str,
        req: &TubeImportSubscriptionsRequest,
    ) -> ApiResult<(TubeImportResult, Vec<String>)> {
        if req.channels.len() > TUBE_MAX_IMPORT_BATCH_ITEMS {
            return Err(ApiError::PayloadTooLarge(format!(
                "Import batches are limited to {TUBE_MAX_IMPORT_BATCH_ITEMS} channels"
            )));
        }
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut total = subscription_count(&tx, user_id)?;
        let mut result = TubeImportResult::default();
        let mut valid_ids = Vec::new();
        let mut seen_ids = HashSet::new();
        let now = now_iso();
        {
            let mut insert = tx.prepare_cached(
                "INSERT OR IGNORE INTO tube_subscriptions (
                     user_id, channel_id, channel_name, channel_handle, verified, notify, created_at
                 ) VALUES (?1, ?2, ?3, ?4, 0, 0, ?5)",
            )?;
            let mut backfill = tx.prepare_cached(
                "UPDATE tube_subscriptions
                 SET channel_name = CASE WHEN TRIM(channel_name) = '' AND ?3 <> ''
                                         THEN ?3
                                         ELSE channel_name END,
                     channel_handle = COALESCE(NULLIF(TRIM(channel_handle), ''), ?4)
                 WHERE user_id = ?1 AND channel_id = ?2",
            )?;
            for entry in &req.channels {
                let channel_id = entry.channel_id.trim();
                if !mchub_models::is_valid_yt_channel_id(channel_id) {
                    result.skipped += 1;
                    continue;
                }
                let name = entry
                    .name
                    .as_deref()
                    .map(|n| clean_text(n, MAX_CHANNEL_NAME_CHARS))
                    .unwrap_or_default();
                let handle = clean_handle(entry.handle.as_deref());
                if subscription_exists(&tx, user_id, channel_id)? {
                    if !name.is_empty() || handle.is_some() {
                        backfill.execute(params![user_id, channel_id, name, handle])?;
                    }
                    result.skipped += 1;
                    if seen_ids.insert(channel_id.to_string()) {
                        valid_ids.push(channel_id.to_string());
                    }
                    continue;
                }
                if total >= TUBE_MAX_SUBSCRIPTIONS {
                    result.skipped += 1;
                    continue;
                }
                if insert.execute(params![user_id, channel_id, name, handle, now])? > 0 {
                    result.imported += 1;
                    total += 1;
                    if seen_ids.insert(channel_id.to_string()) {
                        valid_ids.push(channel_id.to_string());
                    }
                } else {
                    result.skipped += 1;
                }
            }
        }
        tx.commit()?;
        result.total_count = total;
        Ok((result, valid_ids))
    }

    /// Imports watched history (e.g. Google Takeout). Imported entries count as completed.
    pub fn import_history_batch(
        &self,
        user_id: &str,
        req: &TubeImportHistoryRequest,
    ) -> ApiResult<TubeImportResult> {
        if req.items.len() > TUBE_MAX_IMPORT_BATCH_ITEMS {
            return Err(ApiError::PayloadTooLarge(format!(
                "Import batches are limited to {TUBE_MAX_IMPORT_BATCH_ITEMS} history items"
            )));
        }
        let mut result = TubeImportResult::default();
        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        {
            let mut upsert = tx.prepare_cached(
                "INSERT INTO tube_watch (
                     user_id, video_id, position_secs, duration_secs, completed, title,
                     channel_id, channel_name, watched_at, updated_by_device_id
                 ) VALUES (?1, ?2, 0, 0, 1, ?3, ?4, ?5, ?6, 'import')
                 ON CONFLICT(user_id, video_id) DO UPDATE SET
                     completed = 1,
                     title = CASE WHEN tube_watch.title = '' THEN excluded.title ELSE tube_watch.title END,
                     channel_id = CASE WHEN tube_watch.channel_id = '' THEN excluded.channel_id
                                       ELSE tube_watch.channel_id END,
                     channel_name = CASE WHEN tube_watch.channel_name = '' THEN excluded.channel_name
                                         ELSE tube_watch.channel_name END,
                     watched_at = MAX(tube_watch.watched_at, excluded.watched_at)",
            )?;
            for item in &req.items {
                let video_id = item.video_id.trim();
                let Some(watched_at) = canonical_timestamp(&item.watched_at) else {
                    result.skipped += 1;
                    continue;
                };
                if !mchub_models::is_valid_yt_video_id(video_id) {
                    result.skipped += 1;
                    continue;
                }
                let channel_id = item
                    .channel_id
                    .as_deref()
                    .map(str::trim)
                    .filter(|c| mchub_models::is_valid_yt_channel_id(c))
                    .unwrap_or_default();
                let channel_name = item
                    .channel_name
                    .as_deref()
                    .map(|n| clean_text(n, MAX_CHANNEL_NAME_CHARS))
                    .unwrap_or_default();
                upsert.execute(params![
                    user_id,
                    video_id,
                    clean_text(&item.title, MAX_TITLE_CHARS),
                    channel_id,
                    channel_name,
                    watched_at
                ])?;
                result.imported += 1;
            }
        }
        tx.commit()?;
        self.prune_history(user_id)?;
        let conn = self.db.conn()?;
        result.total_count = self.history_count(&conn, user_id)?;
        Ok(result)
    }

    pub fn export_user_data(&self, user_id: &str) -> ApiResult<TubeExportPayload> {
        let subscriptions = self.list_subscriptions(user_id)?;
        let groups = self.list_groups(user_id)?;
        let playlists = self
            .list_playlists(user_id)?
            .iter()
            .map(|p| self.get_playlist(user_id, &p.id))
            .collect::<ApiResult<Vec<_>>>()?;
        let history = {
            let conn = self.db.conn()?;
            let mut stmt = conn.prepare(&format!(
                "{HISTORY_SELECT} WHERE user_id = ?1 ORDER BY watched_at DESC, video_id DESC LIMIT ?2"
            ))?;
            let rows = stmt.query_map(params![user_id, to_i64(TUBE_MAX_HISTORY_ITEMS)], |r| {
                self.map_history(r)
            })?;
            rows.collect::<Result<Vec<_>, _>>()?
        };
        Ok(TubeExportPayload {
            exported_at: now_iso(),
            version: 1,
            subscriptions,
            groups,
            playlists,
            history,
            prefs: self.get_prefs(user_id)?.prefs,
        })
    }

    // =========================================================================================
    // Admin
    // =========================================================================================

    pub fn list_admin_users_tube_access(&self) -> ApiResult<Vec<TubeAdminUserRow>> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, username, display_name, is_admin, tube_enabled FROM users
             WHERE id NOT IN (?1, ?2)
             ORDER BY display_name COLLATE NOCASE ASC, username COLLATE NOCASE ASC",
        )?;
        let rows = stmt.query_map(params![SYSTEM_BOT_USER_ID, FORMER_MEMBER_USER_ID], |r| {
            Ok(TubeAdminUserRow {
                user_id: r.get(0)?,
                username: r.get(1)?,
                display_name: r.get(2)?,
                is_admin: r.get::<_, i64>(3)? != 0,
                tube_enabled: r.get::<_, i64>(4)? != 0,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Toggles a user's tube access (system users are never touched). Returns whether a user
    /// row was updated.
    pub fn set_user_tube_access(&self, user_id: &str, enabled: bool) -> ApiResult<bool> {
        if user_id == SYSTEM_BOT_USER_ID || user_id == FORMER_MEMBER_USER_ID {
            return Ok(false);
        }
        self.db.set_user_tube_enabled(user_id, enabled)
    }
}

const SUBSCRIPTION_SELECT: &str =
    "SELECT s.channel_id, s.channel_name, s.channel_handle, s.channel_avatar_url,
            s.verified, s.notify, s.created_at,
            (SELECT json_group_array(m.group_id ORDER BY g.sort_order ASC, g.created_at ASC, m.group_id ASC)
             FROM tube_channel_group_members m
             JOIN tube_channel_groups g ON g.id = m.group_id
             WHERE g.user_id = s.user_id AND m.channel_id = s.channel_id)
     FROM tube_subscriptions s";

const SUBSCRIPTION_ORDER: &str =
    "ORDER BY COALESCE(NULLIF(TRIM(s.channel_name), ''), NULLIF(TRIM(s.channel_handle), ''), s.channel_id) COLLATE NOCASE ASC, s.channel_id ASC";

fn map_subscription_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<TubeSubscriptionItem> {
    Ok(TubeSubscriptionItem {
        channel_id: r.get(0)?,
        name: r.get(1)?,
        handle: r.get(2)?,
        avatar_url: r.get(3)?,
        verified: r.get::<_, i64>(4)? != 0,
        notify: r.get::<_, i64>(5)? != 0,
        subscribed_at: r.get(6)?,
        group_ids: parse_json_ids(r.get(7)?),
        last_upload_at: None,
    })
}

const HISTORY_SELECT: &str = "SELECT video_id, title, channel_id, channel_name, position_secs,
    duration_secs, completed, watched_at, updated_by_device_id FROM tube_watch";

const PLAYLIST_SELECT: &str = "SELECT p.id, p.kind, p.title, p.description, p.item_count,
    p.revision, p.created_at, p.updated_at,
    (SELECT i.video_id FROM tube_playlist_items i WHERE i.playlist_id = p.id
     ORDER BY i.sort_key ASC, i.added_at ASC LIMIT 1)
    FROM tube_playlists p";

fn subscription_exists(conn: &Connection, user_id: &str, channel_id: &str) -> ApiResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM tube_subscriptions WHERE user_id = ?1 AND channel_id = ?2",
            params![user_id, channel_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

pub(super) fn subscription_count(conn: &Connection, user_id: &str) -> ApiResult<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM tube_subscriptions WHERE user_id = ?1",
        params![user_id],
        |r| r.get(0),
    )?;
    Ok(to_usize(count))
}

fn require_owned_group(conn: &Connection, user_id: &str, group_id: &str) -> ApiResult<()> {
    let owned = conn
        .query_row(
            "SELECT 1 FROM tube_channel_groups WHERE id = ?1 AND user_id = ?2",
            params![group_id, user_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if owned {
        Ok(())
    } else {
        Err(ApiError::NotFound("Channel group not found".into()))
    }
}

fn validate_group_name(raw: &str) -> ApiResult<String> {
    let name = clean_text(raw, usize::MAX);
    if name.is_empty() {
        return Err(ApiError::BadRequest("Group name is required".into()));
    }
    if name.chars().count() > TUBE_MAX_GROUP_NAME_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Group names are limited to {TUBE_MAX_GROUP_NAME_CHARS} characters"
        )));
    }
    Ok(name)
}

fn validate_group_channels(raw: &[String]) -> ApiResult<Vec<String>> {
    if raw.len() > TUBE_MAX_SUBSCRIPTIONS {
        return Err(ApiError::BadRequest("Too many channels in group".into()));
    }
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for id in raw {
        let id = id.trim();
        require_channel_id(id)?;
        if seen.insert(id.to_string()) {
            out.push(id.to_string());
        }
    }
    Ok(out)
}

fn replace_group_members(
    conn: &Connection,
    group_id: &str,
    channel_ids: &[String],
) -> ApiResult<()> {
    conn.execute(
        "DELETE FROM tube_channel_group_members WHERE group_id = ?1",
        params![group_id],
    )?;
    if !channel_ids.is_empty() {
        conn.execute(
            "INSERT OR IGNORE INTO tube_channel_group_members (group_id, channel_id)
             SELECT ?1, value FROM json_each(?2)",
            params![group_id, json_ids(channel_ids)?],
        )?;
    }
    Ok(())
}

fn query_groups(
    conn: &Connection,
    user_id: &str,
    only: Option<&str>,
) -> ApiResult<Vec<TubeChannelGroup>> {
    let mut stmt = conn.prepare_cached(
        "SELECT g.id, g.name, g.sort_order, g.created_at,
                (SELECT json_group_array(m.channel_id ORDER BY m.channel_id)
                 FROM tube_channel_group_members m WHERE m.group_id = g.id)
         FROM tube_channel_groups g
         WHERE g.user_id = ?1 AND (?2 IS NULL OR g.id = ?2)
         ORDER BY g.sort_order ASC, g.created_at ASC",
    )?;
    let rows = stmt.query_map(params![user_id, only], |r| {
        Ok(TubeChannelGroup {
            id: r.get(0)?,
            name: r.get(1)?,
            sort_order: i32::try_from(r.get::<_, i64>(2)?).unwrap_or(i32::MAX),
            created_at: r.get(3)?,
            channel_ids: parse_json_ids(r.get(4)?),
        })
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}

fn validate_playlist_title(raw: &str) -> ApiResult<String> {
    let title = clean_text(raw, usize::MAX);
    if title.is_empty() {
        return Err(ApiError::BadRequest("Playlist title is required".into()));
    }
    if title.chars().count() > TUBE_MAX_PLAYLIST_TITLE_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Playlist titles are limited to {TUBE_MAX_PLAYLIST_TITLE_CHARS} characters"
        )));
    }
    Ok(title)
}

fn validate_playlist_description(raw: Option<&str>) -> ApiResult<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let desc: String = raw
        .chars()
        .map(|c| if c.is_control() && c != '\n' { ' ' } else { c })
        .collect::<String>()
        .trim()
        .to_string();
    if desc.chars().count() > TUBE_MAX_PLAYLIST_DESC_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Playlist descriptions are limited to {TUBE_MAX_PLAYLIST_DESC_CHARS} characters"
        )));
    }
    Ok(Some(desc))
}

fn owned_playlist_kind(
    conn: &Connection,
    user_id: &str,
    playlist_id: &str,
) -> ApiResult<TubePlaylistKind> {
    conn.query_row(
        "SELECT kind FROM tube_playlists WHERE id = ?1 AND user_id = ?2",
        params![playlist_id, user_id],
        |r| r.get::<_, String>(0),
    )
    .optional()?
    .map(|k| TubePlaylistKind::parse(&k))
    .ok_or_else(|| ApiError::NotFound("Playlist not found".into()))
}

fn touch_playlist(conn: &Connection, playlist_id: &str) -> ApiResult<()> {
    conn.execute(
        "UPDATE tube_playlists SET
             item_count = (SELECT COUNT(*) FROM tube_playlist_items WHERE playlist_id = ?1),
             revision = revision + 1,
             updated_at = ?2
         WHERE id = ?1",
        params![playlist_id, now_iso()],
    )?;
    Ok(())
}

fn ensure_builtin_with(
    conn: &Connection,
    user_id: &str,
    kind: TubePlaylistKind,
) -> ApiResult<String> {
    let now = now_iso();
    conn.execute(
        "INSERT OR IGNORE INTO tube_playlists (
             id, user_id, kind, title, description, item_count, revision, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, '', 0, 1, ?5, ?5)",
        params![
            uuid::Uuid::new_v4().to_string(),
            user_id,
            kind.as_str(),
            builtin_title(kind),
            now
        ],
    )?;
    Ok(conn.query_row(
        "SELECT id FROM tube_playlists WHERE user_id = ?1 AND kind = ?2",
        params![user_id, kind.as_str()],
        |r| r.get(0),
    )?)
}

fn load_prefs(conn: &Connection, user_id: &str) -> ApiResult<TubePrefsEnvelope> {
    let row: Option<(String, i64, String)> = conn
        .query_row(
            "SELECT prefs_json, revision, updated_at FROM tube_prefs WHERE user_id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    Ok(match row {
        Some((json, revision, updated_at)) => {
            let prefs = serde_json::from_str::<TubePrefs>(&json).unwrap_or_else(|err| {
                tracing::warn!(error = %err, "Stored tube prefs failed to parse; using defaults");
                TubePrefs::default()
            });
            TubePrefsEnvelope {
                prefs,
                revision,
                updated_at,
            }
        }
        None => TubePrefsEnvelope {
            prefs: TubePrefs::default(),
            revision: 0,
            updated_at: String::new(),
        },
    })
}

fn store_prefs(
    conn: &Connection,
    user_id: &str,
    prefs: &TubePrefs,
) -> ApiResult<TubePrefsEnvelope> {
    let json = serde_json::to_string(prefs)?;
    if json.len() > TUBE_MAX_PREFS_BYTES {
        return Err(ApiError::PayloadTooLarge(format!(
            "Preferences exceed {TUBE_MAX_PREFS_BYTES} bytes"
        )));
    }
    let now = now_iso();
    let revision: i64 = conn.query_row(
        "INSERT INTO tube_prefs (user_id, prefs_json, revision, updated_at)
         VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(user_id) DO UPDATE SET
             prefs_json = excluded.prefs_json,
             revision = tube_prefs.revision + 1,
             updated_at = excluded.updated_at
         RETURNING revision",
        params![user_id, json, now],
        |r| r.get(0),
    )?;
    Ok(TubePrefsEnvelope {
        prefs: prefs.clone(),
        revision,
        updated_at: now,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use mchub_models::{TubeFilterPrefs, TubeImportChannelEntry, TubeImportHistoryEntry};

    const CH_A: &str = "UCaaaaaaaaaaaaaaaaaaaaaa";
    const CH_B: &str = "UCbbbbbbbbbbbbbbbbbbbbbb";

    fn setup() -> (tempfile::TempDir, TubeAccountStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
        db.upsert_user("u1", "alice", "Alice", false, None).unwrap();
        db.upsert_user("u2", "bob", "Bob", true, None).unwrap();
        (dir, TubeAccountStore::new(db, crate::tube::test_crypto()))
    }

    fn sub(channel_id: &str, name: &str) -> TubeSubscribeRequest {
        TubeSubscribeRequest {
            channel_id: channel_id.into(),
            name: Some(name.into()),
            handle: Some("@alpha".into()),
            avatar_url: Some("https://yt3.ggpht.com/abc=s88".into()),
            verified: Some(true),
            notify: None,
        }
    }

    fn item(video_id: &str) -> TubePlaylistItemAddRequest {
        TubePlaylistItemAddRequest {
            video_id: video_id.into(),
            title: format!("Title {video_id}"),
            channel_id: CH_A.into(),
            channel_name: "Alpha".into(),
            duration_secs: Some(300),
        }
    }

    fn progress(video_id: &str, pos: f64, dur: f64) -> TubeProgressRequest {
        TubeProgressRequest {
            video_id: video_id.into(),
            position_secs: pos,
            duration_secs: dur,
            title: Some("A video".into()),
            channel_id: Some(CH_A.into()),
            channel_name: Some("Alpha".into()),
            device_id: Some("dev-1".into()),
            completed: None,
        }
    }

    #[test]
    fn completion_rule() {
        assert!(is_watch_completed(90.0, 100.0));
        assert!(!is_watch_completed(50.0, 100.0));
        assert!(is_watch_completed(580.0, 600.0));
        assert!(!is_watch_completed(16.0, 45.0), "short clips need 90%");
        assert!(!is_watch_completed(10.0, 0.0));
        assert!(!is_watch_completed(f64::NAN, 100.0));
    }

    #[test]
    fn subscriptions_groups_and_active_channels() {
        let (_dir, store) = setup();
        let item = store.subscribe("u1", &sub(CH_A, "Alpha")).unwrap();
        assert_eq!(item.name, "Alpha");
        assert_eq!(item.handle.as_deref(), Some("@alpha"));
        assert!(item.verified);
        assert_eq!(
            item.avatar_url.as_deref(),
            Some("https://yt3.ggpht.com/abc=s88"),
            "account store returns normalized stored avatar url without proxying"
        );
        // Re-subscribing with a signed proxy URL round-trips back to the upstream URL.
        let signed = proxied_img_url(&crate::tube::test_crypto(), "https://yt3.ggpht.com/abc=s88")
            .expect("signed avatar");
        assert!(signed.starts_with("/api/hub/tube/img/r/"));
        let mut again = sub(CH_A, "");
        again.avatar_url = Some(signed);
        let again = store.subscribe("u1", &again).unwrap();
        assert_eq!(again.name, "Alpha", "empty name keeps stored value");
        assert_eq!(again.avatar_url, item.avatar_url);
        store.subscribe("u1", &sub(CH_B, "Beta")).unwrap();
        store.subscribe("u2", &sub(CH_A, "Alpha")).unwrap();
        assert!(store.subscribe("u1", &sub("bad", "x")).is_err());
        assert!(store.is_subscribed("u1", CH_B).unwrap());
        assert_eq!(store.list_subscribed_channel_ids("u1").unwrap().len(), 2);
        assert_eq!(
            store.list_all_active_channel_ids(30).unwrap(),
            vec![CH_A.to_string(), CH_B.to_string()]
        );
        store.set_user_tube_access("u1", false).unwrap();
        assert_eq!(
            store.list_all_active_channel_ids(30).unwrap(),
            vec![CH_A.to_string()]
        );
        store.set_user_tube_access("u1", true).unwrap();

        let group = store
            .create_group(
                "u1",
                &TubeChannelGroupRequest {
                    name: "Science".into(),
                    channel_ids: vec![CH_A.into(), CH_A.into(), CH_B.into()],
                },
            )
            .unwrap();
        assert_eq!(group.channel_ids.len(), 2);
        let subs = store.list_subscriptions("u1").unwrap();
        assert_eq!(subs[0].group_ids, vec![group.id.clone()]);
        let updated = store
            .update_group(
                "u1",
                &group.id,
                &TubeChannelGroupRequest {
                    name: "Sci".into(),
                    channel_ids: vec![CH_B.into()],
                },
            )
            .unwrap();
        assert_eq!(updated.name, "Sci");
        assert_eq!(
            store.group_channel_ids("u1", &group.id).unwrap(),
            vec![CH_B]
        );
        assert!(store.group_channel_ids("u2", &group.id).is_err());
        assert!(store.unsubscribe("u1", CH_B).unwrap());
        assert!(store.group_channel_ids("u1", &group.id).unwrap().is_empty());
        assert!(store.delete_group("u1", &group.id).unwrap());
        assert!(store.list_groups("u1").unwrap().is_empty());
    }

    #[test]
    fn history_progress_pause_cursor_and_import() {
        let (_dir, store) = setup();
        let stored = store
            .record_progress("u1", &progress("vid00000001", 50.0, 600.0))
            .unwrap()
            .unwrap();
        assert!(!stored.completed);
        assert_eq!(stored.position_secs, 50.0);
        let done = store
            .record_progress("u1", &progress("vid00000001", 590.0, 600.0))
            .unwrap()
            .unwrap();
        assert!(done.completed);
        // Rewatching from an earlier position un-completes the video so resume works again.
        let rewatched = store
            .record_progress("u1", &progress("vid00000001", 120.0, 600.0))
            .unwrap()
            .unwrap();
        assert!(!rewatched.completed);
        // Re-finish it so downstream assertions below observe completed = true.
        let done = store
            .record_progress("u1", &progress("vid00000001", 590.0, 600.0))
            .unwrap()
            .unwrap();
        assert!(done.completed);
        store
            .record_progress("u1", &progress("vid00000002", 10.0, 600.0))
            .unwrap();
        store
            .record_progress("u1", &progress("vid00000003", 10.0, 600.0))
            .unwrap();
        let map = store
            .get_watched_map("u1", &["vid00000001".into(), "vid0000000x".into()])
            .unwrap();
        assert!(map["vid00000001"].completed);
        assert_eq!(map.len(), 1);

        let page1 = store.list_history("u1", None, None, 2).unwrap();
        assert_eq!(page1.items.len(), 2);
        let page2 = store
            .list_history("u1", None, page1.next_cursor.as_deref(), 2)
            .unwrap();
        assert_eq!(page2.items.len(), 1);
        assert!(page2.next_cursor.is_none());
        assert!(store.list_history("u1", None, Some("!!bad"), 2).is_err());
        let search = store.list_history("u1", Some("a vid"), None, 10).unwrap();
        assert_eq!(search.items.len(), 3);
        assert!(store
            .list_history("u1", Some("100%_"), None, 10)
            .unwrap()
            .items
            .is_empty());

        let env = store.set_history_paused("u1", true).unwrap();
        assert!(env.prefs.history_paused);
        assert!(store
            .record_progress("u1", &progress("vid00000004", 10.0, 600.0))
            .unwrap()
            .is_none());
        assert!(store.list_history("u1", None, None, 10).unwrap().paused);
        store.set_history_paused("u1", false).unwrap();

        assert!(store.delete_history_item("u1", "vid00000002").unwrap());
        let imported = store
            .import_history_batch(
                "u1",
                &TubeImportHistoryRequest {
                    items: vec![
                        TubeImportHistoryEntry {
                            video_id: "vid00000009".into(),
                            title: "Imported".into(),
                            channel_id: Some(CH_B.into()),
                            channel_name: Some("Beta".into()),
                            watched_at: "2024-01-02T03:04:05+02:00".into(),
                        },
                        TubeImportHistoryEntry {
                            video_id: "bad".into(),
                            title: "x".into(),
                            channel_id: None,
                            channel_name: None,
                            watched_at: "2024-01-02T03:04:05Z".into(),
                        },
                    ],
                    batch_index: 0,
                    total_batches: 1,
                },
            )
            .unwrap();
        assert_eq!(imported.imported, 1);
        assert_eq!(imported.skipped, 1);
        assert_eq!(imported.total_count, 3);
        let state = store.get_watch_state("u1", "vid00000009").unwrap().unwrap();
        assert!(state.completed);
        assert_eq!(state.watched_at, "2024-01-02T01:04:05.000Z");
        assert_eq!(store.clear_history("u1").unwrap(), 3);
    }

    #[test]
    fn playlists_builtin_reorder_membership_and_remote() {
        let (_dir, store) = setup();
        let lists = store.list_playlists("u1").unwrap();
        assert_eq!(lists.len(), 2);
        assert_eq!(lists[0].kind, TubePlaylistKind::WatchLater);
        assert_eq!(lists[1].kind, TubePlaylistKind::Liked);
        let wl = store
            .ensure_builtin_playlist("u1", TubePlaylistKind::WatchLater)
            .unwrap();
        assert_eq!(wl, lists[0].id);
        assert!(store.delete_playlist("u1", &wl).is_err());
        assert!(store
            .update_playlist(
                "u1",
                &wl,
                &TubeUpdatePlaylistRequest {
                    title: Some("Nope".into()),
                    description: None
                }
            )
            .is_err());

        let created = store
            .create_playlist(
                "u1",
                &TubeCreatePlaylistRequest {
                    title: "  Mix  ".into(),
                    description: Some("desc".into()),
                },
            )
            .unwrap();
        assert_eq!(created.title, "Mix");
        assert!(store
            .create_playlist(
                "u1",
                &TubeCreatePlaylistRequest {
                    title: "x".repeat(TUBE_MAX_PLAYLIST_TITLE_CHARS + 1),
                    description: None,
                },
            )
            .is_err());
        for vid in ["vidAAAAAAA1", "vidAAAAAAA2", "vidAAAAAAA3"] {
            store
                .add_playlist_item("u1", &created.id, &item(vid))
                .unwrap();
        }
        let summary = store
            .add_playlist_item("u1", &created.id, &item("vidAAAAAAA1"))
            .unwrap();
        assert_eq!(summary.item_count, 3, "re-adding is idempotent");
        assert_eq!(summary.cover_video_id.as_deref(), Some("vidAAAAAAA1"));
        assert!(store
            .add_playlist_item("u2", &created.id, &item("vidAAAAAAA4"))
            .is_err());

        let detail = store
            .reorder_playlist_item(
                "u1",
                &created.id,
                &TubePlaylistItemReorderRequest {
                    video_id: "vidAAAAAAA3".into(),
                    new_index: 0,
                },
            )
            .unwrap();
        let order: Vec<&str> = detail.items.iter().map(|i| i.video_id.as_str()).collect();
        assert_eq!(order, vec!["vidAAAAAAA3", "vidAAAAAAA1", "vidAAAAAAA2"]);

        // Force adjacent keys to exercise the rebalance path.
        {
            let conn = store.db.conn().unwrap();
            conn.execute(
                "UPDATE tube_playlist_items SET sort_key = CASE video_id
                     WHEN 'vidAAAAAAA3' THEN 1 WHEN 'vidAAAAAAA1' THEN 2 ELSE 3 END
                 WHERE playlist_id = ?1",
                params![created.id],
            )
            .unwrap();
        }
        let detail = store
            .reorder_playlist_item(
                "u1",
                &created.id,
                &TubePlaylistItemReorderRequest {
                    video_id: "vidAAAAAAA2".into(),
                    new_index: 1,
                },
            )
            .unwrap();
        let order: Vec<&str> = detail.items.iter().map(|i| i.video_id.as_str()).collect();
        assert_eq!(order, vec!["vidAAAAAAA3", "vidAAAAAAA2", "vidAAAAAAA1"]);
        let keys: Vec<i64> = detail.items.iter().map(|i| i.sort_key).collect();
        assert_eq!(keys, vec![1024, 2048, 3072]);

        assert!(store
            .toggle_builtin_playlist_item("u1", TubePlaylistKind::Liked, &item("vidAAAAAAA1"))
            .unwrap());
        assert!(store
            .toggle_builtin_playlist_item("u1", TubePlaylistKind::WatchLater, &item("vidAAAAAAA1"))
            .unwrap());
        let (wl_in, liked, ids) = store.video_membership("u1", "vidAAAAAAA1").unwrap();
        assert!(wl_in && liked);
        assert_eq!(ids, vec![created.id.clone()]);
        assert!(!store
            .toggle_builtin_playlist_item("u1", TubePlaylistKind::Liked, &item("vidAAAAAAA1"))
            .unwrap());
        assert!(store
            .remove_playlist_item("u1", &created.id, "vidAAAAAAA2")
            .unwrap());
        assert!(store.delete_playlist("u1", &created.id).unwrap());
        assert!(!store.delete_playlist("u1", &created.id).unwrap());

        let saved = store
            .save_remote_playlist(
                "u1",
                &TubeRemotePlaylistSummary {
                    playlist_id: "PL590L5WQmH8dsxxjXuVgJ6".into(),
                    title: "Remote".into(),
                    channel_id: Some(CH_A.into()),
                    channel_name: Some("Alpha".into()),
                    thumbnail_url: Some("https://i.ytimg.com/vi/x/hq.jpg".into()),
                    video_count: Some(12),
                    saved: false,
                },
            )
            .unwrap();
        assert!(saved.saved);
        assert!(store
            .is_remote_playlist_saved("u1", "PL590L5WQmH8dsxxjXuVgJ6")
            .unwrap());
        assert_eq!(store.list_saved_remote_playlists("u1").unwrap().len(), 1);
        assert!(store
            .remove_remote_playlist("u1", "PL590L5WQmH8dsxxjXuVgJ6")
            .unwrap());
    }

    #[test]
    fn prefs_validation_revision_and_sponsorblock_id() {
        let (_dir, store) = setup();
        let env = store.get_prefs("u1").unwrap();
        assert_eq!(env.revision, 0);

        let mut prefs = TubePrefs {
            quality: TubeQualityPref::Unknown,
            audio_lang: Some("en-US".into()),
            captions_lang: Some("<script>".into()),
            ..Default::default()
        };
        prefs
            .sponsorblock
            .categories
            .insert("future_cat".into(), SponsorAction::AutoSkip);
        prefs.filters.keywords = vec![" a ".into(), "a".into(), "".into()];
        let saved = store.put_prefs("u1", prefs).unwrap();
        assert_eq!(saved.revision, 1);
        assert_eq!(saved.prefs.quality, TubeQualityPref::Auto);
        assert_eq!(saved.prefs.audio_lang.as_deref(), Some("en-US"));
        assert_eq!(saved.prefs.captions_lang, None);
        assert!(!saved
            .prefs
            .sponsorblock
            .categories
            .contains_key("future_cat"));
        assert_eq!(saved.prefs.filters.keywords, vec!["a".to_string()]);

        let bad = TubePrefs {
            filters: TubeFilterPrefs {
                regex: vec!["(".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(store.put_prefs("u1", bad).is_err());
        let huge = TubePrefs {
            filters: TubeFilterPrefs {
                blocked_channels: (0..900).map(|i| format!("channel-name-{i:040}")).collect(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert!(matches!(
            store.put_prefs("u1", huge),
            Err(ApiError::PayloadTooLarge(_))
        ));

        let sb_id = store.ensure_sponsorblock_user_id("u1").unwrap();
        assert_eq!(sb_id.len(), 32);
        assert!(sb_id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(store.ensure_sponsorblock_user_id("u1").unwrap(), sb_id);
        // Omitting the SB id on a later save keeps the stored one.
        let kept = store.put_prefs("u1", TubePrefs::default()).unwrap();
        assert_eq!(
            kept.prefs.sponsorblock.user_id.as_deref(),
            Some(sb_id.as_str())
        );
        assert_eq!(kept.revision, 3);
        let mut invalid_sb = TubePrefs::default();
        invalid_sb.sponsorblock.user_id = Some("short".into());
        assert!(store.put_prefs("u1", invalid_sb).is_err());
    }

    #[test]
    fn import_subscriptions_export_and_admin() {
        let (_dir, store) = setup();
        store.subscribe("u1", &sub(CH_A, "Alpha")).unwrap();
        let result = store
            .import_subscriptions_batch(
                "u1",
                &TubeImportSubscriptionsRequest {
                    channels: vec![
                        TubeImportChannelEntry {
                            channel_id: CH_A.into(),
                            name: Some("Alpha".into()),
                            handle: None,
                        },
                        TubeImportChannelEntry {
                            channel_id: CH_B.into(),
                            name: Some("Beta".into()),
                            handle: Some("beta".into()),
                        },
                        TubeImportChannelEntry {
                            channel_id: "nope".into(),
                            name: None,
                            handle: None,
                        },
                    ],
                    batch_index: 0,
                    total_batches: 1,
                },
            )
            .unwrap();
        assert_eq!(result.imported, 1);
        assert_eq!(result.skipped, 2);
        assert_eq!(result.total_count, 2);
        let beta = store
            .list_subscriptions("u1")
            .unwrap()
            .into_iter()
            .find(|s| s.channel_id == CH_B)
            .unwrap();
        assert_eq!(beta.handle.as_deref(), Some("@beta"));

        store
            .record_progress("u1", &progress("vid00000001", 50.0, 600.0))
            .unwrap();
        let export = store.export_user_data("u1").unwrap();
        assert_eq!(export.subscriptions.len(), 2);
        assert_eq!(export.playlists.len(), 2);
        assert_eq!(export.history.len(), 1);
        assert_eq!(export.version, 1);

        let users = store.list_admin_users_tube_access().unwrap();
        assert_eq!(users.len(), 2);
        assert!(users.iter().all(|u| u.tube_enabled));
        assert!(store.set_user_tube_access("u2", false).unwrap());
        assert!(!store.db().is_user_tube_enabled("u2").unwrap());
        assert!(!store.set_user_tube_access("missing", false).unwrap());
        assert!(!store
            .set_user_tube_access(SYSTEM_BOT_USER_ID, false)
            .unwrap());
    }

    #[test]
    fn subscriptions_ordering_bulk_delete_all_restore_and_import_backfill() {
        let (_dir, store) = setup();
        const CH_C: &str = "UCcccccccccccccccccccccc";
        const CH_D: &str = "UCdddddddddddddddddddddd";

        // Ordering fallback: name -> handle -> channel_id (case-insensitive).
        store
            .subscribe(
                "u1",
                &TubeSubscribeRequest {
                    channel_id: CH_C.into(),
                    name: Some("   ".into()),
                    handle: Some("@zeta".into()),
                    avatar_url: None,
                    verified: None,
                    notify: None,
                },
            )
            .unwrap();
        store.subscribe("u1", &sub(CH_B, "beta")).unwrap();
        store
            .subscribe(
                "u1",
                &TubeSubscribeRequest {
                    channel_id: CH_A.into(),
                    name: None,
                    handle: None,
                    avatar_url: None,
                    verified: None,
                    notify: None,
                },
            )
            .unwrap();
        let (items, groups) = store.get_subscriptions_snapshot("u1").unwrap();
        assert!(groups.is_empty());
        let ordered_ids: Vec<&str> = items.iter().map(|i| i.channel_id.as_str()).collect();
        // '@' (64) < 'b' (98) < 'u' (117)
        assert_eq!(ordered_ids, vec![CH_C, CH_B, CH_A]);

        // Re-import backfills missing name & handle without double-counting `imported`.
        let (backfill_res, valid_ids) = store
            .import_subscriptions_batch_with_ids(
                "u1",
                &TubeImportSubscriptionsRequest {
                    channels: vec![
                        TubeImportChannelEntry {
                            channel_id: CH_A.into(),
                            name: Some("Alpha Backfilled".into()),
                            handle: Some("alpha_backfilled".into()),
                        },
                        TubeImportChannelEntry {
                            channel_id: CH_B.into(),
                            name: Some("Should Not Overwrite".into()),
                            handle: Some("should_not_overwrite".into()),
                        },
                        TubeImportChannelEntry {
                            channel_id: CH_D.into(),
                            name: Some("Delta".into()),
                            handle: Some("@delta".into()),
                        },
                        TubeImportChannelEntry {
                            channel_id: "invalid".into(),
                            name: Some("Nope".into()),
                            handle: None,
                        },
                    ],
                    batch_index: 0,
                    total_batches: 1,
                },
            )
            .unwrap();
        assert_eq!(backfill_res.imported, 1);
        assert_eq!(backfill_res.skipped, 3);
        assert_eq!(backfill_res.total_count, 4);
        assert_eq!(valid_ids, vec![CH_A, CH_B, CH_D]);

        let subs = store.list_subscriptions("u1").unwrap();
        let a = subs.iter().find(|s| s.channel_id == CH_A).unwrap();
        assert_eq!(a.name, "Alpha Backfilled");
        assert_eq!(a.handle.as_deref(), Some("@alpha_backfilled"));
        let b = subs.iter().find(|s| s.channel_id == CH_B).unwrap();
        assert_eq!(b.name, "beta", "existing name must not be overwritten");
        assert_eq!(
            b.handle.as_deref(),
            Some("@alpha"),
            "existing handle must not be overwritten"
        );

        // Groups + bulk validation & cross-user ownership.
        let g1 = store
            .create_group(
                "u1",
                &TubeChannelGroupRequest {
                    name: "Tech".into(),
                    channel_ids: vec![],
                },
            )
            .unwrap();
        let g_u2 = store
            .create_group(
                "u2",
                &TubeChannelGroupRequest {
                    name: "Bob Group".into(),
                    channel_ids: vec![],
                },
            )
            .unwrap();
        store.subscribe("u2", &sub(CH_A, "Bob Alpha")).unwrap();

        assert!(matches!(
            store.bulk_subscriptions(
                "u1",
                &TubeSubscriptionBulkRequest {
                    action: TubeSubscriptionBulkAction::Unsubscribe,
                    channel_ids: vec![],
                },
            ),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            store.bulk_subscriptions(
                "u1",
                &TubeSubscriptionBulkRequest {
                    action: TubeSubscriptionBulkAction::AddToGroup {
                        group_id: g_u2.id.clone(),
                    },
                    channel_ids: vec![CH_A.into()],
                },
            ),
            Err(ApiError::NotFound(_))
        ));

        // AddToGroup ignores unsubscribed channels and deduplicates input.
        const UNSUB: &str = "UCeeeeeeeeeeeeeeeeeeeeee";
        let added = store
            .bulk_subscriptions(
                "u1",
                &TubeSubscriptionBulkRequest {
                    action: TubeSubscriptionBulkAction::AddToGroup {
                        group_id: g1.id.clone(),
                    },
                    channel_ids: vec![CH_A.into(), CH_A.into(), CH_B.into(), UNSUB.into()],
                },
            )
            .unwrap();
        assert_eq!(added.affected, 2);
        assert_eq!(added.missing, 1);
        assert_eq!(added.total, 4);
        assert_eq!(added.groups[0].channel_ids, vec![CH_A, CH_B]);

        // Bulk unsubscribe captures group_ids before deleting memberships.
        let unsub = store
            .bulk_subscriptions(
                "u1",
                &TubeSubscriptionBulkRequest {
                    action: TubeSubscriptionBulkAction::Unsubscribe,
                    channel_ids: vec![CH_B.into(), UNSUB.into()],
                },
            )
            .unwrap();
        assert_eq!(unsub.affected, 1);
        assert_eq!(unsub.missing, 1);
        assert_eq!(unsub.total, 3);
        assert_eq!(unsub.removed.len(), 1);
        assert_eq!(unsub.removed[0].channel_id, CH_B);
        assert_eq!(unsub.removed[0].group_ids, vec![g1.id.clone()]);
        assert_eq!(unsub.groups[0].channel_ids, vec![CH_A]);

        // RemoveFromGroup.
        let rm_grp = store
            .bulk_subscriptions(
                "u1",
                &TubeSubscriptionBulkRequest {
                    action: TubeSubscriptionBulkAction::RemoveFromGroup {
                        group_id: g1.id.clone(),
                    },
                    channel_ids: vec![CH_A.into(), CH_C.into()],
                },
            )
            .unwrap();
        assert_eq!(rm_grp.affected, 1);
        assert_eq!(rm_grp.missing, 1);
        assert!(rm_grp.groups[0].channel_ids.is_empty());

        // Restore CH_B with a signed proxy avatar and a foreign/deleted group id mixed in.
        let mut to_restore = unsub.removed[0].clone();
        to_restore.avatar_url =
            proxied_img_url(&crate::tube::test_crypto(), "https://yt3.ggpht.com/abc=s88");
        to_restore.group_ids.push(g_u2.id.clone());
        to_restore.group_ids.push("deleted-group-id".into());
        let (restored, restored_ids) = store
            .restore_subscriptions(
                "u1",
                &TubeSubscriptionRestoreRequest {
                    items: vec![to_restore.clone()],
                },
            )
            .unwrap();
        assert_eq!(restored.imported, 1);
        assert_eq!(restored.skipped, 0);
        assert_eq!(restored.total_count, 4);
        assert_eq!(restored_ids, vec![CH_B]);
        assert_eq!(restored.groups[0].channel_ids, vec![CH_B]);
        let restored_b = store
            .list_subscriptions("u1")
            .unwrap()
            .into_iter()
            .find(|s| s.channel_id == CH_B)
            .unwrap();
        assert_eq!(restored_b.subscribed_at, to_restore.subscribed_at);
        assert_eq!(
            restored_b.avatar_url.as_deref(),
            Some("https://yt3.ggpht.com/abc=s88")
        );
        assert_eq!(restored_b.group_ids, vec![g1.id.clone()]);

        // Delete all: stale expected count -> 409 subscription_count_changed.
        let err = store.delete_all_subscriptions("u1", 99, false).unwrap_err();
        assert_eq!(err.status_code(), StatusCode::CONFLICT);
        assert_eq!(err.code(), "subscription_count_changed");

        // Delete all keeping groups.
        let deleted = store.delete_all_subscriptions("u1", 4, false).unwrap();
        assert_eq!(deleted.removed.len(), 4);
        assert_eq!(deleted.groups_deleted, 0);
        assert_eq!(deleted.groups.len(), 1);
        assert!(deleted.groups[0].channel_ids.is_empty());
        assert_eq!(
            deleted
                .removed
                .iter()
                .find(|s| s.channel_id == CH_B)
                .unwrap()
                .group_ids,
            vec![g1.id.clone()]
        );
        // u2 was untouched.
        assert_eq!(store.list_subscriptions("u2").unwrap().len(), 1);

        // Restore all, then delete all WITH delete_groups=true.
        let (restored_all, _) = store
            .restore_subscriptions(
                "u1",
                &TubeSubscriptionRestoreRequest {
                    items: deleted.removed,
                },
            )
            .unwrap();
        assert_eq!(restored_all.imported, 4);
        assert_eq!(restored_all.groups[0].channel_ids, vec![CH_B]);

        let wiped = store.delete_all_subscriptions("u1", 4, true).unwrap();
        assert_eq!(wiped.removed.len(), 4);
        assert_eq!(wiped.groups_deleted, 1);
        assert!(wiped.groups.is_empty());

        // Restoring after groups were deleted cleanly ignores missing group ids.
        let (after_wipe, _) = store
            .restore_subscriptions(
                "u1",
                &TubeSubscriptionRestoreRequest {
                    items: wiped.removed,
                },
            )
            .unwrap();
        assert_eq!(after_wipe.imported, 4);
        assert!(after_wipe.groups.is_empty());
    }
}
