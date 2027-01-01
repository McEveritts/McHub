use crate::error::{ApiError, ApiResult};
use anyhow::Context;
use chrono::{DateTime, Duration, SecondsFormat, Utc};
use mchub_models::{
    is_safe_device_id, is_valid_channel_slug, is_valid_draft_scope, slugify_channel_name,
    AccountExport, AccountExportChatMessage, AccountExportIssue, AccountExportIssueComment,
    AccountExportIssueVote, AccountExportProfile, AccountExportReaction, AdminAuditEntry,
    AdminMessageReport, AlertOutboxHealth, Announcement, AnnouncementTone, AuthSessionInfo,
    ChannelSummary, ChatMessage, ConnectedDevice, CreateIssueRequest, DeviceFormFactor, HubCounts,
    IssueComment, IssueCounts, IssueSeverity, IssueStatus, IssueSummary, LabelCountRow,
    MarkChannelReadResponse, MediaKind, MediaRef, MergeIssueResponse, MessageReactionsResponse,
    MessageReportResponse, NotificationItem, NotificationKind, NotificationPrefs, Platform,
    PlatformInsightRow, PlayMethodKind, PlaybackSnapshot, PurgedMessageRef, ReactionSummary,
    ReportReason, ReportResolveAction, ReportStatus, SyncedDraft, SyncedPlayerPrefs,
    UpdateNotificationPrefsRequest, UpdateWorkspaceStateRequest, UpsertDraftRequest,
    UsageInsightsResponse, UserBan, UserMute, UserSummary, UserWorkspaceState, VoteResponse,
    DEFAULT_CHANNELS, DEFAULT_CHAT_PAGE_LIMIT, DEFAULT_ISSUE_PAGE_LIMIT, MAX_ACTIVE_CHANNELS,
    MAX_ACTIVITY_SUMMARY_CHARS, MAX_CHANNEL_SLUG_CHARS, MAX_CHAT_PAGE_LIMIT,
    MAX_DEVICE_LABEL_CHARS, MAX_DRAFT_JSON_CHARS, MAX_ISSUE_PAGE_LIMIT, MAX_SEARCH_QUERY_CHARS,
    MAX_SYNCED_PLAYER_PREFS_BYTES, MAX_SYNC_PATH_CHARS, MUSIC_CHANNEL, REACTION_CHOICES,
};
use r2d2::{CustomizeConnection, Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::types::Value;
use rusqlite::{params, params_from_iter, Connection, OptionalExtension, Row};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug)]
struct SqlitePragmaCustomizer;

impl CustomizeConnection<Connection, rusqlite::Error> for SqlitePragmaCustomizer {
    fn on_acquire(&self, conn: &mut Connection) -> Result<(), rusqlite::Error> {
        conn.execute_batch(
            "PRAGMA busy_timeout = 5000;
             PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA temp_store = MEMORY;
             PRAGMA cache_size = -4096;",
        )
    }
}

#[derive(Clone)]
pub struct SessionRecord {
    pub token_hash: String,
    pub user: UserSummary,
    pub jf_token_enc: Vec<u8>,
    pub jf_device_id: String,
    pub seerr_cookies_enc: Option<Vec<u8>>,
    pub seerr_username: Option<String>,
    pub seerr_email: Option<String>,
    pub seerr_last_error: Option<String>,
    pub expires_at: String,
}

impl std::fmt::Debug for SessionRecord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionRecord")
            .field("token_hash", &"[REDACTED]")
            .field("user", &self.user)
            .field("jf_token_enc", &"[REDACTED]")
            .field("jf_device_id", &self.jf_device_id)
            .field(
                "seerr_cookies_enc",
                &self.seerr_cookies_enc.as_ref().map(|_| "[REDACTED]"),
            )
            .field("seerr_username", &self.seerr_username)
            .field("seerr_email", &self.seerr_email)
            .field("seerr_last_error", &self.seerr_last_error)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

#[derive(Clone, Debug, Default)]
pub struct IssueFilter {
    pub status: Option<IssueStatus>,
    pub media_kind: Option<MediaKind>,
    pub platform: Option<Platform>,
    pub severity: Option<IssueSeverity>,
    pub query: Option<String>,
    pub reporter_id: Option<String>,
    pub sort: String,
    pub limit: i64,
    pub offset: i64,
}

#[derive(Clone)]
pub struct UserSessionRow {
    pub token_hash: String,
    pub jf_token_enc: Vec<u8>,
    pub jf_device_id: String,
    pub seerr_cookies_enc: Option<Vec<u8>>,
    pub created_at: String,
    pub last_seen_at: String,
    pub expires_at: String,
    pub user_agent: Option<String>,
    pub ip_prefix: Option<String>,
}

impl std::fmt::Debug for UserSessionRow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UserSessionRow")
            .field("token_hash", &"[REDACTED]")
            .field("jf_token_enc", &"[REDACTED]")
            .field("jf_device_id", &self.jf_device_id)
            .field(
                "seerr_cookies_enc",
                &self.seerr_cookies_enc.as_ref().map(|_| "[REDACTED]"),
            )
            .field("created_at", &self.created_at)
            .field("last_seen_at", &self.last_seen_at)
            .field("expires_at", &self.expires_at)
            .field("user_agent", &self.user_agent)
            .field("ip_prefix", &self.ip_prefix)
            .finish()
    }
}

#[derive(Clone)]
pub struct StoredWebPushSubscription {
    pub id: String,
    pub user_id: String,
    pub endpoint_hash: String,
    pub endpoint_enc: Vec<u8>,
    pub p256dh_enc: Vec<u8>,
    pub auth_enc: Vec<u8>,
    pub user_agent: Option<String>,
    pub created_at: String,
    pub last_used_at: Option<String>,
}

impl std::fmt::Debug for StoredWebPushSubscription {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StoredWebPushSubscription")
            .field("id", &self.id)
            .field("user_id", &self.user_id)
            .field("endpoint_hash", &"[REDACTED]")
            .field("endpoint_enc", &"[REDACTED]")
            .field("p256dh_enc", &"[REDACTED]")
            .field("auth_enc", &"[REDACTED]")
            .field("user_agent", &self.user_agent)
            .field("created_at", &self.created_at)
            .field("last_used_at", &self.last_used_at)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct OpenReportBatch {
    pub message_id: String,
    pub channel_slug: String,
    pub author: UserSummary,
    pub reporter_ids: Vec<String>,
    pub open_report_count: usize,
}

#[derive(Clone, Debug)]
pub struct ResolvedReportOutcome {
    pub batch: OpenReportBatch,
    pub resolved_count: usize,
    pub open_count: i64,
    pub deleted_msg: Option<(String, String, Option<String>)>,
}

/// Result of [`Db::update_workspace_state_tracked`].
#[derive(Clone, Debug)]
pub struct WorkspaceUpdateOutcome {
    pub state: UserWorkspaceState,
    /// The sender's `user_devices` row changed in a way other devices can see.
    pub device_presence_changed: bool,
}

#[derive(Clone, Debug)]
pub struct PurgedUserMessagesOutcome {
    pub user_id: String,
    pub messages: Vec<PurgedMessageRef>,
}

#[derive(Clone, Debug)]
pub struct DeletedUserData {
    pub sessions: Vec<UserSessionRow>,
    pub anonymized_chat_count: usize,
    pub anonymized_comment_count: usize,
    pub anonymized_issue_count: usize,
    pub resolved_issue_ids: Vec<String>,
    pub former_member: UserSummary,
}

pub const LATEST_SCHEMA_VERSION: i64 = 18;
/// Minimum binary schema version permitted to read a database written by this version.
/// Shipped `<= v0.1.7` (schema v9) binaries do not inspect `schema_meta` and refuse any
/// `user_version > 9`. Schema v11 is additive: bundled SQLite 3.54.1 compiles FTS5, so
/// v10 binaries inserting, updating, or deleting `chat_messages` or `issues` continue
/// executing the sync triggers transparently. Schema v12 is also additive: it adds the
/// optional `web_push_subscriptions` table without altering existing tables. Schema v13 is
/// likewise additive: it adds the optional `seerr_user_links` table without altering existing
/// tables. Schema v14 is also additive: it adds the nullable `player_prefs_json` column to
/// `user_workspace_state` without altering existing columns, so v10-v13 readers/writers
/// using explicit column lists continue operating transparently. Schema v15 (Tube) and v16
/// (Tube subscription import review) are additive too: new tables plus one defaulted column.
/// v17 only adds the `tube_signals`, `tube_offers` and `tube_taste_resets` tables and an index on
/// `tube_watch`. v18 (Music) only adds tables and indexes.
pub const MIN_READER_SCHEMA_VERSION: i64 = 10;
pub const MAX_WEB_PUSH_SUBSCRIPTIONS_PER_USER: usize = 10;
pub const PRE_MIGRATION_RETAIN_COUNT: usize = 5;
pub const SYSTEM_BOT_USER_ID: &str = "system-mchub-bot";
pub const FORMER_MEMBER_USER_ID: &str = "system-former-member";
pub const FORMER_MEMBER_DISPLAY_NAME: &str = "Former member";
pub const MESSAGE_REMOVED_BODY: &str = "Message removed";

const RETENTION_BATCH_SIZE: i64 = 500;
const RETENTION_MAX_BATCHES_PER_TABLE: usize = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RetentionPolicy {
    pub notif_read_days: i64,
    pub notif_unread_days: i64,
    pub audit_days: i64,
    pub draft_days: i64,
    pub device_days: i64,
}

impl RetentionPolicy {
    pub fn from_config(cfg: &crate::config::Config) -> Self {
        Self {
            notif_read_days: cfg.retention_notif_read_days,
            notif_unread_days: cfg.retention_notif_unread_days,
            audit_days: cfg.retention_audit_days,
            draft_days: cfg.retention_draft_days,
            device_days: cfg.retention_device_days,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RetentionPruneSummary {
    pub read_notifications: usize,
    pub unread_notifications: usize,
    pub audit_entries: usize,
    pub drafts: usize,
    pub devices: usize,
}

impl RetentionPruneSummary {
    pub fn total(&self) -> usize {
        self.read_notifications
            + self.unread_notifications
            + self.audit_entries
            + self.drafts
            + self.devices
    }
}

#[derive(Clone, Debug)]
pub struct AlertOutboxRow {
    pub id: String,
    pub event_kind: String,
    pub channel: String,
    pub payload_json: String,
    pub dedupe_key: String,
    pub status: String,
    pub attempts: i64,
    pub next_attempt_at: String,
    pub last_error: Option<String>,
    pub created_at: String,
    pub delivered_at: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DeletedIssueResult {
    pub screenshot_path: Option<String>,
    pub reopened_source_ids: Vec<String>,
}

#[cfg(unix)]
pub fn tighten_dir_permissions(dir: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Err(err) = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700)) {
        tracing::warn!(
            path = %dir.display(),
            error = %err,
            "Failed to restrict directory permissions to 0700"
        );
    }
}

#[cfg(not(unix))]
pub fn tighten_dir_permissions(_dir: &Path) {}

#[cfg(unix)]
pub fn tighten_db_file_permissions(db_path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let base = db_path.as_os_str();
    let mut wal = base.to_os_string();
    wal.push("-wal");
    let mut shm = base.to_os_string();
    shm.push("-shm");
    for candidate in [
        db_path.to_path_buf(),
        std::path::PathBuf::from(wal),
        std::path::PathBuf::from(shm),
    ] {
        if candidate.exists() {
            if let Err(err) =
                std::fs::set_permissions(&candidate, std::fs::Permissions::from_mode(0o600))
            {
                tracing::warn!(
                    path = %candidate.display(),
                    error = %err,
                    "Failed to restrict SQLite file permissions to 0600"
                );
            }
        }
    }
}

#[cfg(not(unix))]
pub fn tighten_db_file_permissions(_db_path: &Path) {}

#[derive(Clone)]
pub struct Db {
    pool: Pool<SqliteConnectionManager>,
    auth_cache: Arc<crate::state::AuthSessionCache>,
}

const CHANNEL_USER_SELECT: &str = "
SELECT
    c.slug,
    c.name,
    c.description,
    c.icon,
    c.sort_order,
    COALESCE(cs.message_count, 0) AS message_count,
    (SELECT COUNT(*) FROM chat_messages r
     WHERE r.channel_slug = c.slug
       AND r.parent_id IS NULL
       AND (r.thread_title IS NOT NULL
            OR EXISTS(SELECT 1 FROM chat_messages ch WHERE ch.parent_id = r.id))) AS thread_count,
    cs.last_message_at,
    CASE WHEN c.archived_at IS NOT NULL THEN 0 ELSE (
        SELECT COUNT(*) FROM chat_messages m
        WHERE m.channel_slug = c.slug
          AND m.parent_id IS NULL
          AND m.user_id != ?1
          AND (
              rs.user_id IS NULL
              OR m.created_at > rs.last_read_at
              OR (
                  m.created_at = rs.last_read_at
                  AND (
                      rs.last_read_message_id IS NULL
                      OR m.rowid > COALESCE(rm.rowid, m.rowid)
                  )
              )
          )
    ) END AS unread_count,
    rs.last_read_message_id,
    c.archived_at,
    c.created_by
FROM channels c
LEFT JOIN (
    SELECT
        channel_slug,
        COUNT(*) AS message_count,
        MAX(created_at) AS last_message_at
    FROM chat_messages
    GROUP BY channel_slug
) cs ON cs.channel_slug = c.slug
LEFT JOIN channel_read_state rs
    ON rs.user_id = ?1 AND rs.channel_slug = c.slug
LEFT JOIN chat_messages rm
    ON rm.id = rs.last_read_message_id
";

const MESSAGE_SELECT: &str = "
SELECT
    m.id,
    m.channel_slug,
    m.parent_id,
    m.thread_title,
    m.body,
    m.media_ref_json,
    m.pinned,
    m.created_at,
    m.edited_at,
    u.id,
    u.username,
    u.display_name,
    u.is_admin,
    u.primary_image_tag,
    (SELECT COUNT(*) FROM chat_messages r WHERE r.parent_id = m.id) AS reply_count,
    (SELECT MAX(r.created_at) FROM chat_messages r WHERE r.parent_id = m.id) AS last_reply_at
FROM chat_messages m
JOIN users u ON u.id = m.user_id
";

const ISSUE_SELECT: &str = "
SELECT
    i.id,
    i.platform,
    i.platform_details,
    i.media_kind,
    i.media_item_id,
    i.media_title,
    i.media_detail,
    i.symptom,
    i.summary,
    i.description,
    i.severity,
    i.status,
    i.admin_note,
    i.resolved_by,
    i.created_at,
    i.updated_at,
    u.id,
    u.username,
    u.display_name,
    u.is_admin,
    u.primary_image_tag,
    (SELECT COUNT(*) FROM issue_votes v WHERE v.issue_id = i.id) AS vote_count,
    EXISTS(SELECT 1 FROM issue_votes v WHERE v.issue_id = i.id AND v.user_id = ?) AS viewer_voted,
    (SELECT COUNT(*) FROM issue_comments c WHERE c.issue_id = i.id) AS comment_count,
    (i.screenshot_path IS NOT NULL) AS has_screenshot,
    (i.playback_snapshot_json IS NOT NULL) AS has_playback_snapshot,
    i.merged_into_id
FROM issues i
JOIN users u ON u.id = i.reporter_id
";

impl Db {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).with_context(|| {
                    format!("Failed to create SQLite parent dir {}", parent.display())
                })?;
                tighten_dir_permissions(parent);
            }
        }

        #[cfg(unix)]
        if !path.exists() {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .mode(0o600)
                .open(path)
                .with_context(|| {
                    format!("Failed to pre-create SQLite file at {}", path.display())
                })?;
        }

        let manager = SqliteConnectionManager::file(path);
        let pool = Pool::builder()
            .max_size(16)
            .connection_customizer(Box::new(SqlitePragmaCustomizer))
            .build(manager)
            .with_context(|| format!("Failed to open SQLite database at {}", path.display()))?;

        let db = Self {
            pool,
            auth_cache: Arc::new(crate::state::AuthSessionCache::new()),
        };
        db.init_schema(path)?;
        if let Ok(conn) = db.conn() {
            let _ = conn.execute_batch("PRAGMA optimize = 0x10002;");
        }
        tighten_db_file_permissions(path);
        Ok(db)
    }

    pub fn auth_session_cache(&self) -> Arc<crate::state::AuthSessionCache> {
        Arc::clone(&self.auth_cache)
    }

    pub fn schema_version(&self) -> ApiResult<i64> {
        let conn = self.conn()?;
        let ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        Ok(ver)
    }

    pub fn schema_min_reader_version(&self) -> ApiResult<i64> {
        let conn = self.conn()?;
        let ver: i64 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        Ok(read_schema_min_reader_for_version(&conn, ver).unwrap_or(ver))
    }

    pub fn peek_app_setting(db_path: &Path, key: &str) -> Option<String> {
        if !db_path.is_file() {
            return None;
        }
        let conn = Connection::open_with_flags(
            db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .ok()?;
        if !table_exists(&conn, "app_settings").ok()? {
            return None;
        }
        conn.query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![key],
            |r| r.get::<_, String>(0),
        )
        .optional()
        .ok()?
    }

    pub fn get_app_setting(&self, key: &str) -> ApiResult<Option<String>> {
        let conn = self.conn()?;
        let value = conn
            .query_row(
                "SELECT value FROM app_settings WHERE key = ?1",
                params![key],
                |r| r.get::<_, String>(0),
            )
            .optional()?;
        Ok(value)
    }

    pub fn set_app_setting(
        &self,
        key: &str,
        value: &str,
        updated_by: Option<&str>,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        let now = now_iso();
        conn.execute(
            "INSERT INTO app_settings (key, value, updated_at, updated_by)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(key) DO UPDATE SET
                 value = excluded.value,
                 updated_at = excluded.updated_at,
                 updated_by = excluded.updated_by",
            params![key, value, now, updated_by],
        )?;
        Ok(())
    }

    /// Inserts an `app_settings` row only if absent (`ON CONFLICT DO NOTHING`) and returns the
    /// authoritative persisted value for `key`.
    pub fn set_app_setting_if_absent(
        &self,
        key: &str,
        value: &str,
        updated_by: Option<&str>,
    ) -> ApiResult<String> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_iso();
        tx.execute(
            "INSERT INTO app_settings (key, value, updated_at, updated_by)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(key) DO NOTHING",
            params![key, value, now, updated_by],
        )?;
        let stored: String = tx.query_row(
            "SELECT value FROM app_settings WHERE key = ?1",
            params![key],
            |r| r.get(0),
        )?;
        tx.commit()?;
        Ok(stored)
    }

    /// Returns whether there was such a setting.
    pub fn delete_app_setting(&self, key: &str) -> ApiResult<bool> {
        let conn = self.conn()?;
        let deleted = conn.execute("DELETE FROM app_settings WHERE key = ?1", params![key])?;
        Ok(deleted > 0)
    }

    pub fn audit_exists(
        &self,
        action: &str,
        target_type: &str,
        target_id: &str,
    ) -> ApiResult<bool> {
        let conn = self.conn()?;
        let exists: bool = conn.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM admin_audit_log
                 WHERE action = ?1 AND target_type = ?2 AND target_id = ?3
             )",
            params![action, target_type, target_id],
            |r| r.get(0),
        )?;
        Ok(exists)
    }

    pub fn wal_checkpoint_passive(&self) {
        if let Ok(conn) = self.conn() {
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
    }

    pub fn optimize(&self) {
        if let Ok(conn) = self.conn() {
            let _ = conn.execute_batch("PRAGMA optimize;");
        }
    }

    pub fn ping(&self) -> ApiResult<()> {
        let conn = self.conn()?;
        let one: i64 = conn.query_row("SELECT 1", [], |r| r.get(0))?;
        if one != 1 {
            return Err(ApiError::Internal(
                "SQLite health check returned unexpected value".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn conn(&self) -> ApiResult<PooledConnection<SqliteConnectionManager>> {
        self.pool.get().map_err(ApiError::from)
    }

    pub fn is_user_tube_enabled(&self, user_id: &str) -> ApiResult<bool> {
        let conn = self.conn()?;
        let val: Option<i64> = conn
            .query_row(
                "SELECT tube_enabled FROM users WHERE id = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(val.unwrap_or(1) != 0)
    }

    pub fn set_user_tube_enabled(&self, user_id: &str, enabled: bool) -> ApiResult<bool> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE users SET tube_enabled = ?1, updated_at = ?2 WHERE id = ?3",
            params![i64::from(enabled), now_iso(), user_id],
        )?;
        Ok(changed > 0)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn upsert_tube_watch_progress(
        &self,
        user_id: &str,
        video_id: &str,
        position_secs: f64,
        duration_secs: f64,
        completed: bool,
        title: Option<&str>,
        channel_id: Option<&str>,
        channel_name: Option<&str>,
        device_id: &str,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        let now = now_iso();
        let pos = if position_secs.is_finite() {
            position_secs.max(0.0)
        } else {
            0.0
        };
        let dur = if duration_secs.is_finite() {
            duration_secs.max(0.0)
        } else {
            0.0
        };
        let title_str = title.unwrap_or("").trim();
        let ch_id_str = channel_id.unwrap_or("").trim();
        let ch_name_str = channel_name.unwrap_or("").trim();
        let dev_str = device_id.trim();
        conn.execute(
            "INSERT INTO tube_watch (
                 user_id, video_id, position_secs, duration_secs, completed,
                 title, channel_id, channel_name, watched_at, updated_by_device_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
             ON CONFLICT(user_id, video_id) DO UPDATE SET
                 position_secs = CASE
                     WHEN excluded.completed = 1 THEN excluded.position_secs
                     WHEN excluded.position_secs > tube_watch.position_secs THEN excluded.position_secs
                     WHEN excluded.watched_at > tube_watch.watched_at AND excluded.position_secs >= 0 THEN excluded.position_secs
                     ELSE tube_watch.position_secs
                 END,
                 duration_secs = CASE WHEN excluded.duration_secs > 0 THEN excluded.duration_secs ELSE tube_watch.duration_secs END,
                 completed = CASE
                     WHEN excluded.completed = 1 THEN 1
                     WHEN excluded.duration_secs > 0 AND excluded.position_secs < excluded.duration_secs * 0.9 AND excluded.watched_at >= tube_watch.watched_at THEN 0
                     ELSE tube_watch.completed
                 END,
                 title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE tube_watch.title END,
                 channel_id = CASE WHEN excluded.channel_id <> '' THEN excluded.channel_id ELSE tube_watch.channel_id END,
                 channel_name = CASE WHEN excluded.channel_name <> '' THEN excluded.channel_name ELSE tube_watch.channel_name END,
                 watched_at = CASE WHEN excluded.watched_at >= tube_watch.watched_at THEN excluded.watched_at ELSE tube_watch.watched_at END,
                 updated_by_device_id = CASE WHEN excluded.updated_by_device_id <> '' THEN excluded.updated_by_device_id ELSE tube_watch.updated_by_device_id END",
            params![
                user_id,
                video_id,
                pos,
                dur,
                i64::from(completed),
                title_str,
                ch_id_str,
                ch_name_str,
                now,
                dev_str
            ],
        )?;
        Ok(())
    }

    fn init_schema(&self, db_path: &Path) -> anyhow::Result<()> {
        let mut conn = self
            .pool
            .get()
            .context("Failed to acquire SQLite connection for schema init")?;

        let current_version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .context("Failed to read SQLite PRAGMA user_version")?;

        if current_version > LATEST_SCHEMA_VERSION {
            let compatible = read_schema_min_reader_for_version(&conn, current_version)
                .is_some_and(|min_reader| min_reader <= LATEST_SCHEMA_VERSION);
            if compatible {
                tracing::info!(
                    db_schema_version = current_version,
                    binary_schema_version = LATEST_SCHEMA_VERSION,
                    "Opening database with newer additive schema version"
                );
            } else {
                anyhow::bail!(
                    "Database schema version {current_version} is newer than this binary supports ({LATEST_SCHEMA_VERSION}); refusing to downgrade"
                );
            }
        }

        if current_version < LATEST_SCHEMA_VERSION {
            let existing_tables: i64 = conn
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'",
                    [],
                    |r| r.get(0),
                )
                .context("Failed to inspect existing SQLite tables")?;

            if existing_tables > 0 {
                take_pre_migration_backup(&conn, db_path, current_version, LATEST_SCHEMA_VERSION)?;
            }

            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .context("Failed to begin schema migration transaction")?;

            if current_version < 1 {
                apply_migration_v1(&tx)?;
                tx.execute_batch("PRAGMA user_version = 1;")
                    .context("Failed to set PRAGMA user_version = 1")?;
            }
            if current_version < 2 {
                apply_migration_v2(&tx)?;
                tx.execute_batch("PRAGMA user_version = 2;")
                    .context("Failed to set PRAGMA user_version = 2")?;
            }
            if current_version < 3 {
                apply_migration_v3(&tx)?;
                tx.execute_batch("PRAGMA user_version = 3;")
                    .context("Failed to set PRAGMA user_version = 3")?;
            }
            if current_version < 4 {
                apply_migration_v4(&tx)?;
                tx.execute_batch("PRAGMA user_version = 4;")
                    .context("Failed to set PRAGMA user_version = 4")?;
            }
            if current_version < 5 {
                apply_migration_v5(&tx)?;
                tx.execute_batch("PRAGMA user_version = 5;")
                    .context("Failed to set PRAGMA user_version = 5")?;
            }
            if current_version < 6 {
                apply_migration_moderation(&tx)?;
                tx.execute_batch("PRAGMA user_version = 6;")
                    .context("Failed to set PRAGMA user_version = 6")?;
            }
            if current_version < 7 {
                apply_migration_account(&tx)?;
                tx.execute_batch("PRAGMA user_version = 7;")
                    .context("Failed to set PRAGMA user_version = 7")?;
            }
            if current_version < 8 {
                apply_migration_ops(&tx)?;
                tx.execute_batch("PRAGMA user_version = 8;")
                    .context("Failed to set PRAGMA user_version = 8")?;
            }
            if current_version < 9 {
                apply_migration_channels(&tx)?;
                tx.execute_batch("PRAGMA user_version = 9;")
                    .context("Failed to set PRAGMA user_version = 9")?;
            }
            if current_version < 10 {
                apply_migration_updater_settings(&tx)?;
                tx.execute_batch("PRAGMA user_version = 10;")
                    .context("Failed to set PRAGMA user_version = 10")?;
            }
            if current_version < 11 {
                apply_migration_fts5(&tx)?;
                tx.execute_batch("PRAGMA user_version = 11;")
                    .context("Failed to set PRAGMA user_version = 11")?;
            }
            if current_version < 12 {
                apply_migration_web_push(&tx)?;
                tx.execute_batch("PRAGMA user_version = 12;")
                    .context("Failed to set PRAGMA user_version = 12")?;
            }
            if current_version < 13 {
                apply_migration_seerr_user_links(&tx)?;
                tx.execute_batch("PRAGMA user_version = 13;")
                    .context("Failed to set PRAGMA user_version = 13")?;
            }
            if current_version < 14 {
                apply_migration_player_prefs(&tx)?;
                // Pre-release feature builds shipped two different v13 migrations
                // (`seerr_user_links` and `player_prefs_json`). Both are idempotent, so
                // re-asserting v13 here heals a database that took the other one.
                apply_migration_seerr_user_links(&tx)?;
                tx.execute_batch("PRAGMA user_version = 14;")
                    .context("Failed to set PRAGMA user_version = 14")?;
            }
            if current_version < 15 {
                apply_migration_tube(&tx)?;
                tx.execute_batch("PRAGMA user_version = 15;")
                    .context("Failed to set PRAGMA user_version = 15")?;
            }
            if current_version < 16 {
                apply_migration_tube_import_review(&tx)?;
                tx.execute_batch("PRAGMA user_version = 16;")
                    .context("Failed to set PRAGMA user_version = 16")?;
            }
            if current_version < 17 {
                apply_migration_tube_signals(&tx)?;
                tx.execute_batch("PRAGMA user_version = 17;")
                    .context("Failed to set PRAGMA user_version = 17")?;
            }
            if current_version < 18 {
                apply_migration_music(&tx)?;
                tx.execute_batch("PRAGMA user_version = 18;")
                    .context("Failed to set PRAGMA user_version = 18")?;
            }

            upsert_schema_meta(&tx)?;
            tx.commit()
                .context("Failed to commit schema migration transaction")?;
            tracing::info!(
                from_version = current_version,
                to_version = LATEST_SCHEMA_VERSION,
                "Applied SQLite schema migrations"
            );
        } else if current_version == LATEST_SCHEMA_VERSION
            && read_schema_min_reader_for_version(&conn, LATEST_SCHEMA_VERSION)
                != Some(MIN_READER_SCHEMA_VERSION)
        {
            upsert_schema_meta(&conn)?;
        }

        let now = now_iso();
        conn.execute(
            "INSERT OR IGNORE INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES ('system-mchub-bot', 'library-bot', 'Library Bot', 0, NULL, ?1, ?1)",
            params![now],
        )
        .context("Failed to ensure Library Bot system user")?;
        conn.execute(
            "INSERT OR IGNORE INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES (?1, 'former-member', ?2, 0, NULL, ?3, ?3)",
            params![FORMER_MEMBER_USER_ID, FORMER_MEMBER_DISPLAY_NAME, now],
        )
        .context("Failed to ensure Former member tombstone user")?;

        for (slug, name, description, icon, sort_order) in DEFAULT_CHANNELS {
            conn.execute(
                "INSERT OR IGNORE INTO channels (slug, name, description, icon, sort_order, archived_at, created_by)
                 VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
                params![slug, name, description, icon, sort_order],
            )
            .context("Failed to seed default channel")?;
        }

        ensure_music_album_tracks(&mut conn)?;

        Ok(())
    }

    /// Adds the Music chat channel once. A channel an admin renamed or archived stays as it is.
    pub fn ensure_music_channel(&self) -> anyhow::Result<()> {
        let conn = self
            .pool
            .get()
            .context("Failed to acquire connection for the Music channel")?;
        let (slug, name, description, icon, sort_order) = MUSIC_CHANNEL;
        conn.execute(
            "INSERT OR IGNORE INTO channels (slug, name, description, icon, sort_order, archived_at, created_by)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, NULL)",
            params![slug, name, description, icon, sort_order],
        )
        .context("Failed to add the Music channel")?;
        Ok(())
    }

    pub fn seed_demo_data(&self) -> anyhow::Result<()> {
        let mut conn = self
            .pool
            .get()
            .context("Failed to acquire connection for demo seed")?;

        let msg_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM chat_messages", [], |r| r.get(0))
            .context("Failed to check chat_messages count")?;
        let issue_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM issues", [], |r| r.get(0))
            .context("Failed to check issues count")?;

        let now = Utc::now();
        let ts = |mins_ago: i64| -> String {
            (now - Duration::minutes(mins_ago)).to_rfc3339_opts(SecondsFormat::Millis, true)
        };

        if msg_count == 0 && issue_count == 0 {
            let tx = conn.transaction().context("Failed to begin demo seed tx")?;

            let demo_users = [
                ("demo-admin", "admin", "Taylor (Admin)", 1i64),
                ("demo-alex", "alex", "Alex Rivera", 0i64),
                ("demo-sam", "sam", "Sam Chen", 0i64),
            ];
            for (id, username, display_name, is_admin) in demo_users {
                let created = ts(60 * 24 * 14);
                tx.execute(
                    "INSERT OR IGNORE INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?5)",
                    params![id, username, display_name, is_admin, created],
                )?;
            }

            // Starter chat messages & threaded replies across tv, movies, live-tv
            let sev_ref = serde_json::to_string(&MediaRef {
                item_id: Some("demo-show-severance".to_string()),
                title: "Severance".to_string(),
                kind: MediaKind::Series,
                subtitle: Some("Season 2".to_string()),
                year: Some(2022),
                tmdb_id: Some(95396),
            })?;
            let silo_ref = serde_json::to_string(&MediaRef {
                item_id: Some("demo-show-silo".to_string()),
                title: "Silo".to_string(),
                kind: MediaKind::Series,
                subtitle: Some("Season 2".to_string()),
                year: Some(2023),
                tmdb_id: Some(125988),
            })?;
            let dune_ref = serde_json::to_string(&MediaRef {
                item_id: Some("demo-movie-dune2".to_string()),
                title: "Dune: Part Two".to_string(),
                kind: MediaKind::Movie,
                subtitle: Some("4K HDR10".to_string()),
                year: Some(2024),
                tmdb_id: Some(693134),
            })?;
            let live_ref = serde_json::to_string(&MediaRef {
                item_id: Some("demo-live-espn".to_string()),
                title: "ESPN HD".to_string(),
                kind: MediaKind::LiveTv,
                subtitle: Some("Ch 206".to_string()),
                year: None,
                tmdb_id: None,
            })?;

            tx.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    "demo-msg-tv-pin",
                    "tv",
                    Option::<String>::None,
                    Some("Welcome & spoiler etiquette"),
                    "demo-admin",
                    "Welcome to McHub Discuss! Wrap episode spoilers in ||spoiler tags|| or move them into a reply thread, and tag the show with the Media Picker so folks catching up can browse safely.",
                    Option::<String>::None,
                    1i64,
                    ts(480),
                ],
            )?;

            tx.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    "demo-msg-tv-1",
                    "tv",
                    Option::<String>::None,
                    Some("Severance S02E04 reactions"),
                    "demo-alex",
                    "Just finished the outdoor retreat episode and my jaw is still on the floor. Anyone else rewatching the opening 10 minutes to catch all the clues?",
                    Some(&sev_ref),
                    0i64,
                    ts(145),
                ],
            )?;

            tx.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    "demo-msg-tv-1-r1",
                    "tv",
                    Some("demo-msg-tv-1"),
                    Option::<String>::None,
                    "demo-sam",
                    "Yes! The cinematography on the frozen lake looked incredible in 4K direct play. That final reveal at the waterfall ||when Helena was exposed as an Eagan|| completely flipped my theory.",
                    Option::<String>::None,
                    0i64,
                    ts(128),
                ],
            )?;

            tx.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    "demo-msg-tv-1-r2",
                    "tv",
                    Some("demo-msg-tv-1"),
                    Option::<String>::None,
                    "demo-admin",
                    "Glad the 4K remux streamed smoothly — I also added English SDH subtitles to episodes 1 through 4 this morning.",
                    Option::<String>::None,
                    0i64,
                    ts(112),
                ],
            )?;

            tx.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    "demo-msg-tv-2",
                    "tv",
                    Option::<String>::None,
                    Option::<String>::None,
                    "demo-sam",
                    "Hey @alex — if you need something to binge between weekly drops, Silo Season 2 is all caught up on the server now.",
                    Some(&silo_ref),
                    0i64,
                    ts(42),
                ],
            )?;

            tx.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    "demo-msg-mov-1",
                    "movies",
                    Option::<String>::None,
                    Some("Friday movie night picks"),
                    "demo-alex",
                    "Finally got around to watching Dune: Part Two with the Atmos track turned up. The sandworm riding sequence rattles the whole living room.",
                    Some(&dune_ref),
                    0i64,
                    ts(210),
                ],
            )?;

            tx.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    "demo-msg-mov-1-r1",
                    "movies",
                    Some("demo-msg-mov-1"),
                    Option::<String>::None,
                    "demo-sam",
                    "Requested Interstellar IMAX in Seerr for next weekend too — fingers crossed it lands before Saturday.",
                    Option::<String>::None,
                    0i64,
                    ts(185),
                ],
            )?;

            tx.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL)",
                params![
                    "demo-msg-live-1",
                    "live-tv",
                    Option::<String>::None,
                    Some("Game thread — Live stream check"),
                    "demo-sam",
                    "ESPN HD feed is locked in at 60fps for tonight's doubleheader. Zero buffering so far on Apple TV.",
                    Some(&live_ref),
                    0i64,
                    ts(28),
                ],
            )?;

            // Starter issues (4 realistic issues: 1 investigating, 2 open, 1 resolved)
            tx.execute(
                "INSERT INTO issues (
                    id, reporter_id, platform, platform_details, media_kind, media_item_id,
                    media_title, media_detail, symptom, summary, description, severity, status,
                    admin_note, resolved_by, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    "demo-issue-1",
                    "demo-alex",
                    Platform::AppleTv.as_str(),
                    Some("Apple TV 4K (3rd gen) · Swiftfin 1.2"),
                    MediaKind::Series.as_str(),
                    Some("demo-show-severance"),
                    "Severance",
                    Some("S02E03 · 4K Dolby Vision"),
                    Some("Buffering or stuttering"),
                    "Severance — Buffering or stuttering (Apple TV)",
                    "Playback pauses every 90 seconds around the 24-minute mark when TrueHD audio triggers transcoding on Apple TV 4K. Switching to the EAC3 5.1 track helps slightly.",
                    IssueSeverity::High.as_str(),
                    IssueStatus::Investigating.as_str(),
                    Some("Checking the hardware tone-mapping queue — will add a direct-play compatible EAC3 default track."),
                    Option::<String>::None,
                    ts(320),
                    ts(95),
                ],
            )?;

            tx.execute(
                "INSERT INTO issues (
                    id, reporter_id, platform, platform_details, media_kind, media_item_id,
                    media_title, media_detail, symptom, summary, description, severity, status,
                    admin_note, resolved_by, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    "demo-issue-2",
                    "demo-sam",
                    Platform::Roku.as_str(),
                    Some("Roku Ultra 4802 · Jellyfin channel 2.2"),
                    MediaKind::Movie.as_str(),
                    Some("demo-movie-dune2"),
                    "Dune: Part Two",
                    Some("English forced subtitles"),
                    Some("Missing subtitles"),
                    "Dune: Part Two — Missing subtitles (Roku)",
                    "The Chakobsa dialogue scenes are missing forced English subtitles on Roku unless full English SDH is turned on manually.",
                    IssueSeverity::Normal.as_str(),
                    IssueStatus::Open.as_str(),
                    Option::<String>::None,
                    Option::<String>::None,
                    ts(200),
                    ts(200),
                ],
            )?;

            tx.execute(
                "INSERT INTO issues (
                    id, reporter_id, platform, platform_details, media_kind, media_item_id,
                    media_title, media_detail, symptom, summary, description, severity, status,
                    admin_note, resolved_by, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    "demo-issue-3",
                    "demo-alex",
                    Platform::FireTv.as_str(),
                    Some("Fire TV Stick 4K Max"),
                    MediaKind::LiveTv.as_str(),
                    Some("demo-live-nbcsn"),
                    "NBC Sports",
                    Some("Ch 220 · Live Guide"),
                    Some("Live TV frozen or offline"),
                    "NBC Sports — Live TV frozen or offline (Fire TV)",
                    "Channel 220 stays on the spinning loader for ~20 seconds and then drops back to the guide on Fire TV. ESPN and CBS load immediately.",
                    IssueSeverity::High.as_str(),
                    IssueStatus::Open.as_str(),
                    Option::<String>::None,
                    Option::<String>::None,
                    ts(75),
                    ts(75),
                ],
            )?;

            tx.execute(
                "INSERT INTO issues (
                    id, reporter_id, platform, platform_details, media_kind, media_item_id,
                    media_title, media_detail, symptom, summary, description, severity, status,
                    admin_note, resolved_by, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)",
                params![
                    "demo-issue-4",
                    "demo-sam",
                    Platform::Web.as_str(),
                    Some("Chrome 131 · macOS"),
                    MediaKind::Series.as_str(),
                    Some("demo-show-silo"),
                    "Silo",
                    Some("S02E05"),
                    Some("Audio out of sync"),
                    "Silo — Audio out of sync (Web browser)",
                    "Audio drifted about half a second behind video after seeking past the intro in Chrome web player.",
                    IssueSeverity::Low.as_str(),
                    IssueStatus::Resolved.as_str(),
                    Some("Replaced the source MKV with a clean web-dl remux and verified seek sync in Chrome and Safari."),
                    Some("Taylor (Admin)"),
                    ts(1440),
                    ts(420),
                ],
            )?;

            // Starter votes
            let votes = [
                ("demo-issue-1", "demo-alex", ts(315)),
                ("demo-issue-1", "demo-sam", ts(260)),
                ("demo-issue-2", "demo-sam", ts(198)),
                ("demo-issue-2", "demo-alex", ts(150)),
                ("demo-issue-3", "demo-alex", ts(70)),
                ("demo-issue-4", "demo-sam", ts(1400)),
            ];
            for (issue_id, user_id, created_at) in votes {
                tx.execute(
                    "INSERT OR IGNORE INTO issue_votes (issue_id, user_id, created_at) VALUES (?1, ?2, ?3)",
                    params![issue_id, user_id, created_at],
                )?;
            }

            // Starter issue comments
            tx.execute(
                "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "demo-ic-1",
                    "demo-issue-1",
                    "demo-sam",
                    "Can confirm this happens on my Apple TV 4K too right when the scene cuts outside.",
                    0i64,
                    ts(255),
                ],
            )?;
            tx.execute(
                "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "demo-ic-2",
                    "demo-issue-1",
                    "demo-admin",
                    "Status changed to Investigating — Checking the hardware tone-mapping queue.",
                    1i64,
                    ts(95),
                ],
            )?;
            tx.execute(
                "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    "demo-ic-3",
                    "demo-issue-4",
                    "demo-admin",
                    "Status changed to Resolved — Replaced the source MKV with a clean web-dl remux and verified seek sync.",
                    1i64,
                    ts(420),
                ],
            )?;

            tx.commit().context("Failed to commit demo seed tx")?;
        }

        // Idempotent post-seed blocks for announcements, reactions, read state, and notifications.
        let demo_user_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM users WHERE id IN ('demo-admin', 'demo-alex', 'demo-sam')",
                [],
                |r| r.get(0),
            )
            .context("Failed to check demo users")?;

        if demo_user_count >= 2 {
            let tx2 = conn
                .transaction()
                .context("Failed to begin demo feature seed tx")?;

            let ann_count: i64 =
                tx2.query_row("SELECT COUNT(*) FROM announcements", [], |r| r.get(0))?;
            if ann_count == 0 {
                tx2.execute(
                    "INSERT OR IGNORE INTO announcements (id, title, body, tone, author_id, active, expires_at, created_at)
                     SELECT 'demo-ann-1', ?1, ?2, 'warn', 'demo-admin', 1, NULL, ?3
                     WHERE EXISTS(SELECT 1 FROM users WHERE id = 'demo-admin')",
                    params![
                        "Planned maintenance tonight",
                        "Brief Jellyfin restart at 2:00–2:15 AM for Live TV guide refresh.",
                        ts(60),
                    ],
                )?;
            }

            let react_count: i64 =
                tx2.query_row("SELECT COUNT(*) FROM chat_reactions", [], |r| r.get(0))?;
            if react_count == 0 {
                let starter_reactions = [
                    ("demo-msg-tv-1", "demo-sam", "fire", ts(130)),
                    ("demo-msg-tv-1", "demo-admin", "popcorn", ts(120)),
                    ("demo-msg-mov-1", "demo-sam", "thumbs_up", ts(190)),
                    ("demo-msg-mov-1", "demo-admin", "heart", ts(180)),
                    ("demo-msg-live-1", "demo-alex", "fire", ts(20)),
                ];
                for (msg_id, uid, reaction, created_at) in starter_reactions {
                    tx2.execute(
                        "INSERT OR IGNORE INTO chat_reactions (message_id, user_id, reaction, created_at)
                         SELECT ?1, ?2, ?3, ?4
                         WHERE EXISTS(SELECT 1 FROM chat_messages WHERE id = ?1)
                           AND EXISTS(SELECT 1 FROM users WHERE id = ?2)",
                        params![msg_id, uid, reaction, created_at],
                    )?;
                }
            }

            let read_count: i64 =
                tx2.query_row("SELECT COUNT(*) FROM channel_read_state", [], |r| r.get(0))?;
            if read_count == 0 {
                tx2.execute(
                    "INSERT OR IGNORE INTO channel_read_state (user_id, channel_slug, last_read_message_id, last_read_at)
                     SELECT 'demo-alex', 'tv', id, created_at
                     FROM chat_messages
                     WHERE id = 'demo-msg-tv-1'
                       AND EXISTS(SELECT 1 FROM users WHERE id = 'demo-alex')",
                    [],
                )?;
                tx2.execute(
                    "INSERT OR IGNORE INTO channel_read_state (user_id, channel_slug, last_read_message_id, last_read_at)
                     SELECT 'demo-alex', 'movies', id, created_at
                     FROM chat_messages
                     WHERE id = 'demo-msg-mov-1'
                       AND EXISTS(SELECT 1 FROM users WHERE id = 'demo-alex')",
                    [],
                )?;
            }

            let notif_count: i64 =
                tx2.query_row("SELECT COUNT(*) FROM notifications", [], |r| r.get(0))?;
            if notif_count == 0 {
                tx2.execute(
                    "INSERT OR IGNORE INTO notifications (id, user_id, kind, title, body, link_path, actor_id, read_at, created_at)
                     SELECT 'demo-notif-1', 'demo-alex', 'issue_status',
                            'Severance moved to Investigating',
                            'Checking the hardware tone-mapping queue.',
                            '/issues?id=demo-issue-1', 'demo-admin', NULL, ?1
                     WHERE EXISTS(SELECT 1 FROM users WHERE id = 'demo-alex')",
                    params![ts(95)],
                )?;
                tx2.execute(
                    "INSERT OR IGNORE INTO notifications (id, user_id, kind, title, body, link_path, actor_id, read_at, created_at)
                     SELECT 'demo-notif-2', 'demo-alex', 'mention',
                            'Sam Chen mentioned you in TV Shows',
                            'Hey @alex — if you need something to binge between weekly drops, Silo Season 2 is all caught up.',
                            '/discuss?channel=tv', 'demo-sam', NULL, ?1
                     WHERE EXISTS(SELECT 1 FROM users WHERE id = 'demo-alex')",
                    params![ts(42)],
                )?;
                tx2.execute(
                    "INSERT OR IGNORE INTO notifications (id, user_id, kind, title, body, link_path, actor_id, read_at, created_at)
                     SELECT 'demo-notif-3', 'demo-admin', 'issue_comment',
                            'New comment on Severance — Buffering or stuttering',
                            'Can confirm this happens on my Apple TV 4K too right when the scene cuts outside.',
                            '/issues?id=demo-issue-1', 'demo-sam', NULL, ?1
                     WHERE EXISTS(SELECT 1 FROM users WHERE id = 'demo-admin')",
                    params![ts(255)],
                )?;
            }

            tx2.commit()
                .context("Failed to commit demo feature seed tx")?;
        }

        let needs_ops_seed: i64 = conn.query_row(
            "SELECT COUNT(*) FROM issues WHERE id = 'demo-issue-1' AND playback_snapshot_json IS NULL",
            [],
            |r| r.get(0),
        )?;
        if needs_ops_seed > 0 {
            let tx3 = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .context("Failed to begin demo ops seed transaction")?;

            let snap1 = PlaybackSnapshot {
                session_id: "demo-sess-alex".to_string(),
                captured_at: now_iso(),
                client_name: Some("Swiftfin".to_string()),
                device_name: Some("Apple TV 4K (3rd gen)".to_string()),
                app_version: Some("1.2.1".to_string()),
                suggested_platform: Platform::AppleTv,
                media_kind: MediaKind::Series,
                media_item_id: Some("demo-show-severance".to_string()),
                media_title: "Severance".to_string(),
                media_detail: Some("S02E03 · 4K Dolby Vision".to_string()),
                play_method: PlayMethodKind::Transcode,
                transcode_reasons: vec![
                    "AudioCodecNotSupported".to_string(),
                    "SubtitleCodecNotSupported".to_string(),
                ],
                video_codec: Some("hevc".to_string()),
                audio_codec: Some("truehd".to_string()),
                container: Some("mkv".to_string()),
                bitrate_kbps: Some(24800),
                subtitle_codec: Some("pgssub".to_string()),
                subtitle_burn_in: true,
                position_label: Some("24:12".to_string()),
                is_paused: false,
                is_live: false,
            };
            let snap3 = PlaybackSnapshot {
                session_id: "demo-sess-livetv".to_string(),
                captured_at: now_iso(),
                client_name: Some("Jellyfin Android TV".to_string()),
                device_name: Some("Fire TV Stick 4K Max".to_string()),
                app_version: Some("0.17.6".to_string()),
                suggested_platform: Platform::FireTv,
                media_kind: MediaKind::LiveTv,
                media_item_id: Some("demo-live-nbcsn".to_string()),
                media_title: "NBC Sports".to_string(),
                media_detail: Some("Ch 220 · Live Guide".to_string()),
                play_method: PlayMethodKind::DirectStream,
                transcode_reasons: vec!["ContainerBitrateExceedsLimit".to_string()],
                video_codec: Some("h264".to_string()),
                audio_codec: Some("ac3".to_string()),
                container: Some("ts".to_string()),
                bitrate_kbps: Some(12500),
                subtitle_codec: None,
                subtitle_burn_in: false,
                position_label: None,
                is_paused: false,
                is_live: true,
            };

            if let Ok(snap1_json) = serde_json::to_string(&snap1) {
                tx3.execute(
                    "UPDATE issues SET playback_snapshot_json = ?1 WHERE id = 'demo-issue-1' AND playback_snapshot_json IS NULL",
                    params![snap1_json],
                )?;
            }
            if let Ok(snap3_json) = serde_json::to_string(&snap3) {
                tx3.execute(
                    "UPDATE issues
                     SET playback_snapshot_json = ?1,
                         screenshot_path = '__demo_tv_error__',
                         screenshot_mime = 'image/png',
                         screenshot_bytes = 2048
                     WHERE id = 'demo-issue-3' AND playback_snapshot_json IS NULL",
                    params![snap3_json],
                )?;
            }

            let audit_count: i64 =
                tx3.query_row("SELECT COUNT(*) FROM admin_audit_log", [], |r| r.get(0))?;
            if audit_count == 0 {
                let ts_offset = |mins: i64| {
                    (Utc::now() - Duration::minutes(mins))
                        .to_rfc3339_opts(SecondsFormat::Millis, true)
                };
                tx3.execute(
                    "INSERT OR IGNORE INTO admin_audit_log (id, actor_id, actor_name, action, target_type, target_id, summary, metadata_json, created_at)
                     VALUES
                     ('demo-audit-1', 'demo-admin', 'Taylor (Admin)', 'issue_updated', 'issue', 'demo-issue-1', 'Moved Severance ticket to Investigating and noted hardware tone-mapping queue check.', NULL, ?1),
                     ('demo-audit-2', 'demo-admin', 'Taylor (Admin)', 'issue_updated', 'issue', 'demo-issue-4', 'Marked The Bear S03 audio sync ticket Resolved.', NULL, ?2)",
                    params![ts_offset(95), ts_offset(360)],
                )?;
            }

            tx3.commit().context("Failed to commit demo ops seed tx")?;
        }

        Ok(())
    }

    pub fn upsert_user(
        &self,
        id: &str,
        username: &str,
        display_name: &str,
        is_admin: bool,
        primary_image_tag: Option<&str>,
    ) -> ApiResult<UserSummary> {
        let conn = self.conn()?;
        let now = now_iso();
        let tag = primary_image_tag.map(str::trim).filter(|t| !t.is_empty());

        conn.execute(
            "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
             ON CONFLICT(id) DO UPDATE SET
                 username = excluded.username,
                 display_name = excluded.display_name,
                 is_admin = excluded.is_admin,
                 primary_image_tag = excluded.primary_image_tag,
                 updated_at = excluded.updated_at",
            params![id, username, display_name, bool_to_i64(is_admin), tag, now],
        )?;
        self.auth_cache.invalidate_user(id);

        Ok(build_user_summary(
            id.to_string(),
            username.to_string(),
            display_name.to_string(),
            is_admin,
            tag.map(str::to_string),
        ))
    }

    pub fn get_user(&self, id: &str) -> ApiResult<Option<UserSummary>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, username, display_name, is_admin, primary_image_tag FROM users WHERE id = ?1",
            params![id],
            |row| {
                Ok(build_user_summary(
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(ApiError::from)
    }

    pub fn get_users_by_ids(&self, ids: &[String]) -> ApiResult<HashMap<String, UserSummary>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.conn()?;
        let mut users = HashMap::with_capacity(ids.len());
        for chunk in ids.chunks(64) {
            let placeholders = vec!["?"; chunk.len()].join(", ");
            let sql = format!(
                "SELECT id, username, display_name, is_admin, primary_image_tag
                 FROM users
                 WHERE id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows =
                stmt.query_map(params_from_iter(chunk.iter().map(String::as_str)), |row| {
                    Ok(build_user_summary(
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get::<_, i64>(3)? != 0,
                        row.get(4)?,
                    ))
                })?;
            for row in rows {
                let user = row?;
                users.insert(user.id.clone(), user);
            }
        }
        Ok(users)
    }

    pub fn list_users(&self) -> ApiResult<Vec<UserSummary>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, username, display_name, is_admin, primary_image_tag
             FROM users
             WHERE id NOT IN ('system-mchub-bot', 'system-former-member')
             ORDER BY LOWER(display_name) ASC, LOWER(username) ASC
             LIMIT 200",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(build_user_summary(
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn find_users_by_usernames(&self, lower_handles: &[String]) -> ApiResult<Vec<UserSummary>> {
        if lower_handles.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let placeholders = vec!["?"; lower_handles.len()].join(", ");
        let sql = format!(
            "SELECT id, username, display_name, is_admin, primary_image_tag
             FROM users
             WHERE id NOT IN ('system-mchub-bot', 'system-former-member')
               AND LOWER(username) IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params_vec: Vec<Value> = lower_handles
            .iter()
            .map(|h| Value::Text(h.to_ascii_lowercase()))
            .collect();
        let rows = stmt
            .query_map(params_from_iter(params_vec.iter()), |row| {
                Ok(build_user_summary(
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get(4)?,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn find_user_by_username(&self, username: &str) -> ApiResult<Option<UserSummary>> {
        let trimmed = username.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, username, display_name, is_admin, primary_image_tag
             FROM users
             WHERE id NOT IN ('system-mchub-bot', 'system-former-member')
               AND LOWER(username) = LOWER(?1)
             LIMIT 1",
            params![trimmed],
            |row| {
                Ok(build_user_summary(
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(ApiError::from)
    }

    pub fn upsert_seerr_user_link(
        &self,
        mchub_user_id: &str,
        seerr_user_id: Option<i64>,
        seerr_username: Option<&str>,
        seerr_email: Option<&str>,
        jellyfin_user_id: Option<&str>,
    ) -> ApiResult<()> {
        let clean_username = seerr_username.map(str::trim).filter(|s| !s.is_empty());
        let clean_email = seerr_email.map(str::trim).filter(|s| !s.is_empty());
        let clean_jf_id = jellyfin_user_id.map(str::trim).filter(|s| !s.is_empty());
        let conn = self.conn()?;
        let now = now_iso();
        conn.execute(
            "INSERT INTO seerr_user_links (
                 mchub_user_id, seerr_user_id, seerr_username, seerr_email, jellyfin_user_id, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(mchub_user_id) DO UPDATE SET
                 seerr_user_id = excluded.seerr_user_id,
                 seerr_username = excluded.seerr_username,
                 seerr_email = excluded.seerr_email,
                 jellyfin_user_id = excluded.jellyfin_user_id,
                 updated_at = excluded.updated_at",
            params![
                mchub_user_id,
                seerr_user_id,
                clean_username,
                clean_email,
                clean_jf_id,
                now,
            ],
        )?;
        Ok(())
    }

    pub fn find_user_id_by_seerr_link(
        &self,
        seerr_user_id: Option<i64>,
        username: Option<&str>,
        email: Option<&str>,
    ) -> ApiResult<Option<String>> {
        let conn = self.conn()?;

        if let Some(sid) = seerr_user_id {
            if let Some(uid) = conn
                .query_row(
                    "SELECT mchub_user_id
                     FROM seerr_user_links
                     WHERE seerr_user_id = ?1
                     ORDER BY updated_at DESC
                     LIMIT 1",
                    params![sid],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                return Ok(Some(uid));
            }
        }

        if let Some(clean_email) = email.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(uid) = conn
                .query_row(
                    "SELECT mchub_user_id
                     FROM seerr_user_links
                     WHERE LOWER(seerr_email) = LOWER(?1)
                     ORDER BY updated_at DESC
                     LIMIT 1",
                    params![clean_email],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                return Ok(Some(uid));
            }
        }

        if let Some(clean_user) = username.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(uid) = conn
                .query_row(
                    "SELECT mchub_user_id
                     FROM seerr_user_links
                     WHERE LOWER(seerr_username) = LOWER(?1)
                     ORDER BY updated_at DESC
                     LIMIT 1",
                    params![clean_user],
                    |row| row.get::<_, String>(0),
                )
                .optional()?
            {
                return Ok(Some(uid));
            }
        }

        Ok(None)
    }

    pub fn delete_seerr_user_link(&self, mchub_user_id: &str) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM seerr_user_links WHERE mchub_user_id = ?1",
            params![mchub_user_id],
        )?;
        Ok(())
    }

    pub fn find_user_by_name_or_display(&self, name: &str) -> ApiResult<Option<UserSummary>> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        let conn = self.conn()?;
        conn.query_row(
            "SELECT id, username, display_name, is_admin, primary_image_tag
             FROM users
             WHERE id NOT IN ('system-mchub-bot', 'system-former-member')
               AND (LOWER(username) = LOWER(?1) OR LOWER(display_name) = LOWER(?1))
             LIMIT 1",
            params![trimmed],
            |row| {
                Ok(build_user_summary(
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get::<_, i64>(3)? != 0,
                    row.get(4)?,
                ))
            },
        )
        .optional()
        .map_err(ApiError::from)
    }

    pub fn list_admin_user_ids(&self) -> ApiResult<Vec<String>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare("SELECT id FROM users WHERE is_admin = 1 ORDER BY id ASC")?;
        let rows = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_session(
        &self,
        token_hash: &str,
        user_id: &str,
        jf_token_enc: &[u8],
        jf_device_id: &str,
        seerr_cookies_enc: Option<&[u8]>,
        seerr_username: Option<&str>,
        seerr_email: Option<&str>,
        seerr_last_error: Option<&str>,
        expires_at: &str,
        user_agent: Option<&str>,
        ip_prefix: Option<&str>,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        let now = now_iso();
        conn.execute(
            "INSERT INTO sessions (
                token_hash, user_id, jf_token_enc, jf_device_id,
                seerr_cookies_enc, seerr_username, seerr_email, seerr_last_error,
                created_at, expires_at, last_seen_at, user_agent, ip_prefix
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                token_hash,
                user_id,
                jf_token_enc,
                jf_device_id,
                seerr_cookies_enc,
                seerr_username,
                seerr_email,
                seerr_last_error,
                now,
                expires_at,
                now,
                user_agent,
                ip_prefix,
            ],
        )?;
        self.auth_cache.invalidate_token(token_hash);
        Ok(())
    }

    /// Loads a session, its owning user, and any active ban in a single prepared SQLite query on
    /// one pooled connection (used on `AuthSessionCache` miss).
    pub fn get_session_with_ban(
        &self,
        token_hash: &str,
    ) -> ApiResult<Option<(SessionRecord, Option<UserBan>)>> {
        let conn = self.conn()?;
        let row_opt = {
            let mut stmt = conn.prepare_cached(
                "SELECT
                    s.token_hash,
                    s.jf_token_enc,
                    s.jf_device_id,
                    s.seerr_cookies_enc,
                    s.seerr_username,
                    s.seerr_email,
                    s.seerr_last_error,
                    s.expires_at,
                    u.id,
                    u.username,
                    u.display_name,
                    u.is_admin,
                    u.primary_image_tag,
                    b.reason,
                    b.banned_until,
                    bb.id,
                    bb.username,
                    bb.display_name,
                    bb.is_admin,
                    bb.primary_image_tag,
                    b.created_at
                 FROM sessions s
                 JOIN users u ON u.id = s.user_id
                 LEFT JOIN user_bans b ON b.user_id = u.id
                 LEFT JOIN users bb ON bb.id = b.banned_by
                 WHERE s.token_hash = ?1",
            )?;
            stmt.query_row(params![token_hash], |row| {
                let user = build_user_summary(
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get::<_, i64>(11)? != 0,
                    row.get(12)?,
                );
                let ban = match row.get::<_, Option<String>>(13)? {
                    Some(reason) => {
                        let banned_by = match row.get::<_, Option<String>>(15)? {
                            Some(uid) => build_user_summary(
                                uid,
                                row.get::<_, Option<String>>(16)?.unwrap_or_default(),
                                row.get::<_, Option<String>>(17)?.unwrap_or_default(),
                                row.get::<_, Option<i64>>(18)?.unwrap_or(0) != 0,
                                row.get(19)?,
                            ),
                            None => build_user_summary(
                                "system".to_string(),
                                "admin".to_string(),
                                "Administrator".to_string(),
                                true,
                                None,
                            ),
                        };
                        Some(UserBan {
                            user: user.clone(),
                            reason,
                            banned_until: row.get(14)?,
                            banned_by,
                            created_at: row.get::<_, Option<String>>(20)?.unwrap_or_default(),
                        })
                    }
                    None => None,
                };
                let sess = SessionRecord {
                    token_hash: row.get(0)?,
                    user,
                    jf_token_enc: row.get(1)?,
                    jf_device_id: row.get(2)?,
                    seerr_cookies_enc: row.get(3)?,
                    seerr_username: row.get(4)?,
                    seerr_email: row.get(5)?,
                    seerr_last_error: row.get(6)?,
                    expires_at: row.get(7)?,
                };
                Ok((sess, ban))
            })
            .optional()?
        };

        let Some((sess, mut ban)) = row_opt else {
            return Ok(None);
        };

        if is_expired(&sess.expires_at) {
            let _ = conn.execute(
                "DELETE FROM sessions WHERE token_hash = ?1",
                params![token_hash],
            );
            self.auth_cache.invalidate_token(token_hash);
            return Ok(None);
        }

        if let Some(ref active_ban) = ban {
            if active_ban.banned_until.as_deref().is_some_and(is_expired) {
                let _ = conn.execute(
                    "DELETE FROM user_bans WHERE user_id = ?1",
                    params![&sess.user.id],
                );
                ban = None;
            }
        }

        Ok(Some((sess, ban)))
    }

    pub fn get_session(&self, token_hash: &str) -> ApiResult<Option<SessionRecord>> {
        let conn = self.conn()?;
        let record: Option<SessionRecord> = conn
            .prepare_cached(
                "SELECT
                    s.token_hash,
                    s.jf_token_enc,
                    s.jf_device_id,
                    s.seerr_cookies_enc,
                    s.seerr_username,
                    s.seerr_email,
                    s.seerr_last_error,
                    s.expires_at,
                    u.id,
                    u.username,
                    u.display_name,
                    u.is_admin,
                    u.primary_image_tag
                 FROM sessions s
                 JOIN users u ON u.id = s.user_id
                 WHERE s.token_hash = ?1",
            )?
            .query_row(params![token_hash], |row| {
                let user = build_user_summary(
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get::<_, i64>(11)? != 0,
                    row.get(12)?,
                );
                Ok(SessionRecord {
                    token_hash: row.get(0)?,
                    user,
                    jf_token_enc: row.get(1)?,
                    jf_device_id: row.get(2)?,
                    seerr_cookies_enc: row.get(3)?,
                    seerr_username: row.get(4)?,
                    seerr_email: row.get(5)?,
                    seerr_last_error: row.get(6)?,
                    expires_at: row.get(7)?,
                })
            })
            .optional()?;

        if let Some(ref sess) = record {
            if is_expired(&sess.expires_at) {
                let _ = conn.execute(
                    "DELETE FROM sessions WHERE token_hash = ?1",
                    params![token_hash],
                );
                self.auth_cache.invalidate_token(token_hash);
                return Ok(None);
            }
        }

        Ok(record)
    }

    pub fn update_session_jf_token(&self, token_hash: &str, jf_token_enc: &[u8]) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE sessions SET jf_token_enc = ?1 WHERE token_hash = ?2",
            params![jf_token_enc, token_hash],
        )?;
        self.auth_cache.invalidate_token(token_hash);
        Ok(())
    }

    pub fn update_session_seerr(
        &self,
        token_hash: &str,
        seerr_cookies_enc: Option<&[u8]>,
        seerr_username: Option<&str>,
        seerr_email: Option<&str>,
        seerr_last_error: Option<&str>,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "UPDATE sessions
             SET seerr_cookies_enc = ?1,
                 seerr_username = ?2,
                 seerr_email = ?3,
                 seerr_last_error = ?4
             WHERE token_hash = ?5",
            params![
                seerr_cookies_enc,
                seerr_username,
                seerr_email,
                seerr_last_error,
                token_hash,
            ],
        )?;
        self.auth_cache.invalidate_token(token_hash);
        Ok(())
    }

    /// Compare-and-swap re-encryption of `sessions.seerr_cookies_enc` so lazy legacy-key
    /// migration never clobbers a concurrent Seerr connect, disconnect, or cookie rotation.
    pub fn compare_and_swap_session_seerr_cookies(
        &self,
        token_hash: &str,
        expected_enc: &[u8],
        new_enc: &[u8],
    ) -> ApiResult<bool> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE sessions
             SET seerr_cookies_enc = ?1
             WHERE token_hash = ?2 AND seerr_cookies_enc = ?3",
            params![new_enc, token_hash, expected_enc],
        )?;
        if changed > 0 {
            self.auth_cache.invalidate_token(token_hash);
        }
        Ok(changed > 0)
    }

    pub fn delete_session(&self, token_hash: &str) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM sessions WHERE token_hash = ?1",
            params![token_hash],
        )?;
        self.auth_cache.invalidate_token(token_hash);
        Ok(())
    }

    pub fn list_user_sessions(&self, user_id: &str) -> ApiResult<Vec<UserSessionRow>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT
                token_hash,
                jf_token_enc,
                jf_device_id,
                seerr_cookies_enc,
                created_at,
                COALESCE(last_seen_at, created_at) AS last_seen_at,
                expires_at,
                user_agent,
                ip_prefix
             FROM sessions
             WHERE user_id = ?1
             ORDER BY COALESCE(last_seen_at, created_at) DESC, created_at DESC",
        )?;
        let rows = stmt
            .query_map(params![user_id], |row| {
                Ok(UserSessionRow {
                    token_hash: row.get(0)?,
                    jf_token_enc: row.get(1)?,
                    jf_device_id: row.get(2)?,
                    seerr_cookies_enc: row.get(3)?,
                    created_at: row.get(4)?,
                    last_seen_at: row.get(5)?,
                    expires_at: row.get(6)?,
                    user_agent: row.get(7)?,
                    ip_prefix: row.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut active = Vec::with_capacity(rows.len());
        for row in rows {
            if is_expired(&row.expires_at) {
                let _ = conn.execute(
                    "DELETE FROM sessions WHERE token_hash = ?1",
                    params![row.token_hash],
                );
                self.auth_cache.invalidate_token(&row.token_hash);
            } else {
                active.push(row);
            }
        }
        Ok(active)
    }

    pub fn touch_session_last_seen(&self, token_hash: &str) -> ApiResult<()> {
        let conn = self.conn()?;
        let now = now_iso();
        conn.execute(
            "UPDATE sessions SET last_seen_at = ?1 WHERE token_hash = ?2",
            params![now, token_hash],
        )?;
        Ok(())
    }

    /// Deletes all sessions for `user_id` except `keep_token_hash` and returns the removed
    /// session rows so callers can invalidate caches, disconnect WebSockets, and notify Jellyfin.
    pub fn delete_other_user_sessions(
        &self,
        user_id: &str,
        keep_token_hash: &str,
    ) -> ApiResult<Vec<UserSessionRow>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed: Vec<UserSessionRow> = {
            let mut stmt = tx.prepare(
                "SELECT
                    token_hash,
                    jf_token_enc,
                    jf_device_id,
                    seerr_cookies_enc,
                    created_at,
                    COALESCE(last_seen_at, created_at) AS last_seen_at,
                    expires_at,
                    user_agent,
                    ip_prefix
                 FROM sessions
                 WHERE user_id = ?1 AND token_hash != ?2",
            )?;
            let mapped = stmt
                .query_map(params![user_id, keep_token_hash], |row| {
                    Ok(UserSessionRow {
                        token_hash: row.get(0)?,
                        jf_token_enc: row.get(1)?,
                        jf_device_id: row.get(2)?,
                        seerr_cookies_enc: row.get(3)?,
                        created_at: row.get(4)?,
                        last_seen_at: row.get(5)?,
                        expires_at: row.get(6)?,
                        user_agent: row.get(7)?,
                        ip_prefix: row.get(8)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            mapped
        };
        tx.execute(
            "DELETE FROM sessions WHERE user_id = ?1 AND token_hash != ?2",
            params![user_id, keep_token_hash],
        )?;
        tx.commit()?;
        self.auth_cache
            .invalidate_other_user_sessions(user_id, keep_token_hash);
        Ok(removed)
    }

    /// Deletes every session for `user_id` (e.g. on account suspension) and returns the
    /// removed session rows so callers can invalidate caches, disconnect WebSockets, and notify Jellyfin.
    pub fn delete_all_user_sessions(&self, user_id: &str) -> ApiResult<Vec<UserSessionRow>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let removed: Vec<UserSessionRow> = {
            let mut stmt = tx.prepare(
                "SELECT
                    token_hash,
                    jf_token_enc,
                    jf_device_id,
                    seerr_cookies_enc,
                    created_at,
                    COALESCE(last_seen_at, created_at) AS last_seen_at,
                    expires_at,
                    user_agent,
                    ip_prefix
                 FROM sessions
                 WHERE user_id = ?1",
            )?;
            let mapped = stmt
                .query_map(params![user_id], |row| {
                    Ok(UserSessionRow {
                        token_hash: row.get(0)?,
                        jf_token_enc: row.get(1)?,
                        jf_device_id: row.get(2)?,
                        seerr_cookies_enc: row.get(3)?,
                        created_at: row.get(4)?,
                        last_seen_at: row.get(5)?,
                        expires_at: row.get(6)?,
                        user_agent: row.get(7)?,
                        ip_prefix: row.get(8)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            mapped
        };
        tx.execute("DELETE FROM sessions WHERE user_id = ?1", params![user_id])?;
        tx.commit()?;
        self.auth_cache.invalidate_user(user_id);
        Ok(removed)
    }

    pub fn prune_expired_sessions(&self) -> ApiResult<usize> {
        let conn = self.conn()?;
        let now = now_iso();
        let deleted = conn.execute("DELETE FROM sessions WHERE expires_at <= ?1", params![now])?;
        if deleted > 0 {
            self.auth_cache.clear();
        }
        Ok(deleted)
    }

    pub fn hub_counts(&self, online_users: u64) -> ApiResult<HubCounts> {
        let conn = self.conn()?;
        let (open_issues, investigating_issues, resolved_issues): (i64, i64, i64) = conn
            .query_row(
                "SELECT
                COALESCE(SUM(CASE WHEN status = 'open' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'investigating' THEN 1 ELSE 0 END), 0),
                COALESCE(SUM(CASE WHEN status = 'resolved' THEN 1 ELSE 0 END), 0)
             FROM issues",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )?;
        let total_messages: i64 =
            conn.query_row("SELECT COUNT(*) FROM chat_messages", [], |r| r.get(0))?;

        Ok(HubCounts {
            open_issues: open_issues.max(0) as u64,
            investigating_issues: investigating_issues.max(0) as u64,
            resolved_issues: resolved_issues.max(0) as u64,
            total_messages: total_messages.max(0) as u64,
            online_users,
        })
    }

    // ---- Chat ----

    pub fn list_channels(&self) -> ApiResult<Vec<ChannelSummary>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT
                c.slug,
                c.name,
                c.description,
                c.icon,
                c.sort_order,
                (SELECT COUNT(*) FROM chat_messages m WHERE m.channel_slug = c.slug) AS message_count,
                (SELECT COUNT(*) FROM chat_messages r
                 WHERE r.channel_slug = c.slug
                   AND r.parent_id IS NULL
                   AND (r.thread_title IS NOT NULL
                        OR EXISTS(SELECT 1 FROM chat_messages ch WHERE ch.parent_id = r.id))) AS thread_count,
                (SELECT MAX(m.created_at) FROM chat_messages m WHERE m.channel_slug = c.slug) AS last_message_at,
                c.archived_at,
                c.created_by
             FROM channels c
             WHERE c.archived_at IS NULL
             ORDER BY c.sort_order ASC, c.slug ASC",
        )?;

        let rows = stmt
            .query_map([], map_channel_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn list_all_channels(&self) -> ApiResult<Vec<ChannelSummary>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT
                c.slug,
                c.name,
                c.description,
                c.icon,
                c.sort_order,
                (SELECT COUNT(*) FROM chat_messages m WHERE m.channel_slug = c.slug) AS message_count,
                (SELECT COUNT(*) FROM chat_messages r
                 WHERE r.channel_slug = c.slug
                   AND r.parent_id IS NULL
                   AND (r.thread_title IS NOT NULL
                        OR EXISTS(SELECT 1 FROM chat_messages ch WHERE ch.parent_id = r.id))) AS thread_count,
                (SELECT MAX(m.created_at) FROM chat_messages m WHERE m.channel_slug = c.slug) AS last_message_at,
                c.archived_at,
                c.created_by
             FROM channels c
             ORDER BY (c.archived_at IS NOT NULL) ASC, c.sort_order ASC, c.slug ASC",
        )?;

        let rows = stmt
            .query_map([], map_channel_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_channel(&self, slug: &str) -> ApiResult<Option<ChannelSummary>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT
                c.slug,
                c.name,
                c.description,
                c.icon,
                c.sort_order,
                (SELECT COUNT(*) FROM chat_messages m WHERE m.channel_slug = c.slug) AS message_count,
                (SELECT COUNT(*) FROM chat_messages r
                 WHERE r.channel_slug = c.slug
                   AND r.parent_id IS NULL
                   AND (r.thread_title IS NOT NULL
                        OR EXISTS(SELECT 1 FROM chat_messages ch WHERE ch.parent_id = r.id))) AS thread_count,
                (SELECT MAX(m.created_at) FROM chat_messages m WHERE m.channel_slug = c.slug) AS last_message_at,
                c.archived_at,
                c.created_by
             FROM channels c
             WHERE c.slug = ?1",
            params![slug],
            map_channel_row,
        )
        .optional()
        .map_err(ApiError::from)
    }

    pub fn list_channels_for_user(&self, viewer_id: &str) -> ApiResult<Vec<ChannelSummary>> {
        let conn = self.conn()?;
        let sql = format!(
            "{CHANNEL_USER_SELECT} WHERE c.archived_at IS NULL ORDER BY c.sort_order ASC, c.slug ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params![viewer_id], map_channel_user_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_channel_for_user(
        &self,
        slug: &str,
        viewer_id: &str,
    ) -> ApiResult<Option<ChannelSummary>> {
        let conn = self.conn()?;
        let sql = format!("{CHANNEL_USER_SELECT} WHERE c.slug = ?2");
        conn.query_row(&sql, params![viewer_id, slug], map_channel_user_row)
            .optional()
            .map_err(ApiError::from)
    }

    pub fn create_channel(
        &self,
        name: &str,
        description: &str,
        icon: &str,
        created_by: &str,
    ) -> ApiResult<ChannelSummary> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let active_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM channels WHERE archived_at IS NULL",
            [],
            |r| r.get(0),
        )?;
        if active_count >= MAX_ACTIVE_CHANNELS as i64 {
            return Err(ApiError::Conflict(format!(
                "You can have at most {MAX_ACTIVE_CHANNELS} active channels. Archive one before creating another."
            )));
        }

        let base = slugify_channel_name(name);
        let mut candidate = base.clone();
        let mut suffix: u32 = 2;
        loop {
            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM channels WHERE slug = ?1",
                    params![candidate],
                    |_| Ok(true),
                )
                .optional()?
                .unwrap_or(false);
            if !exists {
                break;
            }
            let suffix_str = format!("-{suffix}");
            let max_prefix = MAX_CHANNEL_SLUG_CHARS.saturating_sub(suffix_str.len());
            let mut prefix: String = base.chars().take(max_prefix).collect();
            while prefix.ends_with('-') {
                prefix.pop();
            }
            if prefix.is_empty() {
                prefix = "channel".to_string();
            }
            candidate = format!("{prefix}{suffix_str}");
            suffix = suffix.saturating_add(1);
        }

        let next_order: i32 = tx.query_row(
            "SELECT COALESCE(MAX(sort_order), 0) + 1 FROM channels WHERE archived_at IS NULL",
            [],
            |r| r.get(0),
        )?;

        tx.execute(
            "INSERT INTO channels (slug, name, description, icon, sort_order, archived_at, created_by)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6)",
            params![candidate, name, description, icon, next_order, created_by],
        )?;

        tx.commit()?;
        drop(conn);

        self.get_channel(&candidate)?
            .ok_or_else(|| ApiError::Internal("Created channel could not be loaded".into()))
    }

    pub fn update_channel(
        &self,
        slug: &str,
        name: Option<&str>,
        description: Option<&str>,
        icon: Option<&str>,
        archived: Option<bool>,
    ) -> ApiResult<(ChannelSummary, Option<bool>)> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let existing: Option<(String, String, String, i32, Option<String>)> = tx
            .query_row(
                "SELECT name, description, icon, sort_order, archived_at
                 FROM channels WHERE slug = ?1",
                params![slug],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        let Some((cur_name, cur_desc, cur_icon, mut sort_order, mut archived_at)) = existing else {
            return Err(ApiError::NotFound(format!("Channel '{slug}' not found")));
        };

        let next_name = name.unwrap_or(&cur_name);
        let next_desc = description.unwrap_or(&cur_desc);
        let next_icon = icon.unwrap_or(&cur_icon);
        let mut archive_transition: Option<bool> = None;

        if let Some(want_archived) = archived {
            if want_archived && archived_at.is_none() {
                let active_count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM channels WHERE archived_at IS NULL",
                    [],
                    |r| r.get(0),
                )?;
                if active_count <= 1 {
                    return Err(ApiError::Conflict(
                        "You cannot archive the last active channel.".into(),
                    ));
                }
                archived_at = Some(now_iso());
                archive_transition = Some(true);
            } else if !want_archived && archived_at.is_some() {
                let active_count: i64 = tx.query_row(
                    "SELECT COUNT(*) FROM channels WHERE archived_at IS NULL",
                    [],
                    |r| r.get(0),
                )?;
                if active_count >= MAX_ACTIVE_CHANNELS as i64 {
                    return Err(ApiError::Conflict(format!(
                        "You can have at most {MAX_ACTIVE_CHANNELS} active channels. Archive another before restoring this one."
                    )));
                }
                sort_order = tx.query_row(
                    "SELECT COALESCE(MAX(sort_order), 0) + 1 FROM channels WHERE archived_at IS NULL",
                    [],
                    |r| r.get(0),
                )?;
                archived_at = None;
                archive_transition = Some(false);
            }
        }

        tx.execute(
            "UPDATE channels
             SET name = ?1, description = ?2, icon = ?3, sort_order = ?4, archived_at = ?5
             WHERE slug = ?6",
            params![
                next_name,
                next_desc,
                next_icon,
                sort_order,
                archived_at,
                slug
            ],
        )?;

        tx.commit()?;
        drop(conn);

        let updated = self
            .get_channel(slug)?
            .ok_or_else(|| ApiError::Internal("Updated channel could not be loaded".into()))?;
        Ok((updated, archive_transition))
    }

    pub fn reorder_channels(&self, slugs: &[String]) -> ApiResult<Vec<ChannelSummary>> {
        if slugs.is_empty() {
            return Err(ApiError::BadRequest(
                "Channel order list cannot be empty.".into(),
            ));
        }

        let mut seen = std::collections::HashSet::with_capacity(slugs.len());
        for slug in slugs {
            let trimmed = slug.trim();
            if trimmed.is_empty() || !is_valid_channel_slug(trimmed) {
                return Err(ApiError::BadRequest(format!(
                    "Invalid channel slug '{slug}'."
                )));
            }
            if !seen.insert(trimmed.to_string()) {
                return Err(ApiError::BadRequest(format!(
                    "Duplicate channel slug '{trimmed}' in reorder list."
                )));
            }
        }

        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let existing: Vec<(String, bool)> = {
            let mut stmt = tx.prepare(
                "SELECT slug, archived_at IS NOT NULL
                 FROM channels
                 ORDER BY (archived_at IS NOT NULL) ASC, sort_order ASC, slug ASC",
            )?;
            let rows = stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, bool>(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        let known: HashMap<&str, bool> = existing
            .iter()
            .map(|(s, archived)| (s.as_str(), *archived))
            .collect();

        for slug in slugs {
            let trimmed = slug.trim();
            if !known.contains_key(trimmed) {
                return Err(ApiError::BadRequest(format!(
                    "Unknown channel slug '{trimmed}'."
                )));
            }
        }

        for (slug, is_archived) in &existing {
            if !*is_archived && !seen.contains(slug.as_str()) {
                return Err(ApiError::BadRequest(
                    "Reorder list must include all active channels.".into(),
                ));
            }
        }

        let mut order: i32 = 1;
        for slug in slugs {
            tx.execute(
                "UPDATE channels SET sort_order = ?1 WHERE slug = ?2",
                params![order, slug.trim()],
            )?;
            order += 1;
        }
        for (slug, _) in &existing {
            if !seen.contains(slug.as_str()) {
                tx.execute(
                    "UPDATE channels SET sort_order = ?1 WHERE slug = ?2",
                    params![order, slug],
                )?;
                order += 1;
            }
        }

        tx.commit()?;
        drop(conn);

        self.list_all_channels()
    }

    pub fn get_channel_read_state(
        &self,
        viewer_id: &str,
        slug: &str,
    ) -> ApiResult<Option<(Option<String>, String)>> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT last_read_message_id, last_read_at
             FROM channel_read_state
             WHERE user_id = ?1 AND channel_slug = ?2",
            params![viewer_id, slug],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(ApiError::from)
    }

    pub fn mark_channel_read(
        &self,
        viewer_id: &str,
        slug: &str,
        message_id: Option<&str>,
    ) -> ApiResult<MarkChannelReadResponse> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let chan_archived: Option<Option<String>> = tx
            .query_row(
                "SELECT archived_at FROM channels WHERE slug = ?1",
                params![slug],
                |r| r.get(0),
            )
            .optional()?;
        let Some(archived_at) = chan_archived else {
            return Err(ApiError::NotFound(format!("Unknown channel '{slug}'")));
        };
        if archived_at.is_some() {
            return Ok(MarkChannelReadResponse {
                channel_slug: slug.to_string(),
                last_read_message_id: None,
                last_read_at: now_iso(),
                unread_count: 0,
            });
        }

        let (target_msg_id, target_ts, target_rowid): (Option<String>, String, i64) =
            if let Some(mid) = message_id.map(str::trim).filter(|s| !s.is_empty()) {
                let row: Option<(String, i64)> = tx
                    .query_row(
                        "SELECT created_at, rowid FROM chat_messages
                         WHERE id = ?1 AND channel_slug = ?2 AND parent_id IS NULL",
                        params![mid, slug],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((created_at, rowid)) = row else {
                    return Err(ApiError::NotFound(
                        "Message not found in this channel.".into(),
                    ));
                };
                (Some(mid.to_string()), created_at, rowid)
            } else {
                let latest: Option<(String, String, i64)> = tx
                    .query_row(
                        "SELECT id, created_at, rowid FROM chat_messages
                         WHERE channel_slug = ?1 AND parent_id IS NULL
                         ORDER BY created_at DESC, rowid DESC
                         LIMIT 1",
                        params![slug],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                match latest {
                    Some((id, ts, rowid)) => (Some(id), ts, rowid),
                    None => (None, now_iso(), 0),
                }
            };

        let existing: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT last_read_message_id, last_read_at
                 FROM channel_read_state
                 WHERE user_id = ?1 AND channel_slug = ?2",
                params![viewer_id, slug],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let (final_id, final_ts) = if let Some((ex_id, ex_ts)) = existing {
            let ex_rowid: i64 = match ex_id.as_deref() {
                Some(eid) => tx
                    .query_row(
                        "SELECT rowid FROM chat_messages WHERE id = ?1",
                        params![eid],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or(0),
                None => 0,
            };
            let regresses = ex_ts > target_ts || (ex_ts == target_ts && ex_rowid >= target_rowid);
            if regresses {
                (ex_id, ex_ts)
            } else {
                tx.execute(
                    "UPDATE channel_read_state
                     SET last_read_message_id = ?1, last_read_at = ?2
                     WHERE user_id = ?3 AND channel_slug = ?4",
                    params![target_msg_id, target_ts, viewer_id, slug],
                )?;
                (target_msg_id, target_ts)
            }
        } else {
            tx.execute(
                "INSERT INTO channel_read_state (user_id, channel_slug, last_read_message_id, last_read_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![viewer_id, slug, target_msg_id, target_ts],
            )?;
            (target_msg_id, target_ts)
        };

        let unread_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM chat_messages m
             WHERE m.channel_slug = ?1
               AND m.parent_id IS NULL
               AND m.user_id != ?2
               AND (
                   m.created_at > ?3
                   OR (
                       m.created_at = ?3
                       AND (
                           ?4 IS NULL
                           OR m.rowid > COALESCE(
                               (SELECT rm.rowid FROM chat_messages rm WHERE rm.id = ?4),
                               m.rowid
                           )
                       )
                   )
               )",
            params![slug, viewer_id, final_ts, final_id],
            |r| r.get(0),
        )?;

        tx.commit()?;

        Ok(MarkChannelReadResponse {
            channel_slug: slug.to_string(),
            last_read_message_id: final_id,
            last_read_at: final_ts,
            unread_count,
        })
    }

    pub fn list_channel_messages(
        &self,
        slug: &str,
        before: Option<&str>,
        query: Option<&str>,
        limit: i64,
    ) -> ApiResult<(Vec<ChatMessage>, Vec<ChatMessage>, bool)> {
        self.list_channel_messages_for_user(slug, before, query, limit, "")
    }

    pub fn list_channel_messages_for_user(
        &self,
        slug: &str,
        before: Option<&str>,
        query: Option<&str>,
        limit: i64,
        viewer_id: &str,
    ) -> ApiResult<(Vec<ChatMessage>, Vec<ChatMessage>, bool)> {
        let conn = self.conn()?;
        let eff_limit = if limit <= 0 {
            DEFAULT_CHAT_PAGE_LIMIT
        } else {
            limit.clamp(1, MAX_CHAT_PAGE_LIMIT)
        };

        let mut sql = format!("{MESSAGE_SELECT} WHERE m.channel_slug = ? AND m.parent_id IS NULL");
        let mut params_vec: Vec<Value> = vec![Value::Text(slug.to_string())];

        if let Some(before_raw) = before.map(str::trim).filter(|s| !s.is_empty()) {
            let (before_ts, before_id) = match before_raw.split_once('|') {
                Some((ts, id)) if !ts.trim().is_empty() && !id.trim().is_empty() => {
                    (ts.trim(), Some(id.trim()))
                }
                _ => (before_raw, None),
            };
            let tie_rowid: Option<i64> = match before_id {
                Some(bid) => conn
                    .query_row(
                        "SELECT rowid FROM chat_messages
                         WHERE id = ?1 AND channel_slug = ?2 AND parent_id IS NULL",
                        params![bid, slug],
                        |r| r.get(0),
                    )
                    .optional()?,
                None => None,
            };
            if let Some(rowid) = tie_rowid {
                sql.push_str(" AND (m.created_at < ? OR (m.created_at = ? AND m.rowid < ?))");
                params_vec.push(Value::Text(before_ts.to_string()));
                params_vec.push(Value::Text(before_ts.to_string()));
                params_vec.push(Value::Integer(rowid));
            } else {
                sql.push_str(" AND m.created_at < ?");
                params_vec.push(Value::Text(before_ts.to_string()));
            }
        }

        if let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(fts_q) = build_fts5_match_query(q) {
                sql.push_str(
                    " AND m.rowid IN (SELECT rowid FROM chat_messages_fts WHERE chat_messages_fts MATCH ?)",
                );
                params_vec.push(Value::Text(fts_q));
            } else {
                let pattern = escape_like(q);
                sql.push_str(
                    r#" AND (m.body LIKE ? ESCAPE '\' OR COALESCE(m.thread_title, '') LIKE ? ESCAPE '\' OR COALESCE(m.media_ref_json, '') LIKE ? ESCAPE '\')"#,
                );
                params_vec.push(Value::Text(pattern.clone()));
                params_vec.push(Value::Text(pattern.clone()));
                params_vec.push(Value::Text(pattern));
            }
        }

        sql.push_str(" ORDER BY m.created_at DESC, m.rowid DESC LIMIT ?");
        params_vec.push(Value::Integer(eff_limit + 1));

        let mut stmt = conn.prepare(&sql)?;
        let mut messages = stmt
            .query_map(params_from_iter(params_vec.iter()), map_message_row)?
            .collect::<Result<Vec<_>, _>>()?;

        let has_more = (messages.len() as i64) > eff_limit;
        if has_more {
            messages.truncate(eff_limit as usize);
        }
        messages.reverse();

        let pinned_sql = format!(
            "{MESSAGE_SELECT} WHERE m.channel_slug = ?1 AND m.parent_id IS NULL AND m.pinned = 1 ORDER BY m.created_at DESC, m.rowid DESC"
        );
        let mut pinned_stmt = conn.prepare(&pinned_sql)?;
        let mut pinned = pinned_stmt
            .query_map(params![slug], map_message_row)?
            .collect::<Result<Vec<_>, _>>()?;

        attach_reactions(&conn, &mut messages, viewer_id)?;
        attach_reactions(&conn, &mut pinned, viewer_id)?;

        Ok((messages, pinned, has_more))
    }

    pub fn search_chat_messages(
        &self,
        query: &str,
        channel: Option<&str>,
        limit: i64,
        offset: i64,
        viewer_id: &str,
    ) -> ApiResult<(Vec<ChatMessage>, bool)> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok((Vec::new(), false));
        }

        let conn = self.conn()?;
        let eff_limit = if limit <= 0 {
            DEFAULT_CHAT_PAGE_LIMIT
        } else {
            limit.clamp(1, MAX_CHAT_PAGE_LIMIT)
        };
        let eff_offset = offset.clamp(0, 10_000);
        let channel_slug = channel.map(str::trim).filter(|s| !s.is_empty());

        let mut params_vec: Vec<Value> = Vec::new();
        let fts_query = build_fts5_match_query(trimmed);
        let mut sql = String::from(MESSAGE_SELECT);
        if fts_query.is_some() {
            sql.push_str(" INNER JOIN chat_messages_fts ON chat_messages_fts.rowid = m.rowid");
        }
        if channel_slug.is_none() {
            sql.push_str(
                " INNER JOIN channels c ON c.slug = m.channel_slug AND c.archived_at IS NULL",
            );
        }

        let order_by = if let Some(fts_q) = fts_query {
            sql.push_str(" WHERE chat_messages_fts MATCH ?");
            params_vec.push(Value::Text(fts_q));
            " ORDER BY bm25(chat_messages_fts) ASC, m.created_at DESC, m.rowid DESC LIMIT ? OFFSET ?"
        } else {
            let pattern = escape_like(trimmed);
            sql.push_str(
                r#" WHERE (m.body LIKE ? ESCAPE '\' OR COALESCE(m.thread_title, '') LIKE ? ESCAPE '\' OR COALESCE(m.media_ref_json, '') LIKE ? ESCAPE '\')"#,
            );
            params_vec.push(Value::Text(pattern.clone()));
            params_vec.push(Value::Text(pattern.clone()));
            params_vec.push(Value::Text(pattern));
            " ORDER BY m.created_at DESC, m.rowid DESC LIMIT ? OFFSET ?"
        };

        if let Some(slug) = channel_slug {
            sql.push_str(" AND m.channel_slug = ?");
            params_vec.push(Value::Text(slug.to_string()));
        }

        sql.push_str(order_by);
        params_vec.push(Value::Integer(eff_limit + 1));
        params_vec.push(Value::Integer(eff_offset));

        let mut stmt = conn.prepare(&sql)?;
        let mut messages = stmt
            .query_map(params_from_iter(params_vec.iter()), map_message_row)?
            .collect::<Result<Vec<_>, _>>()?;

        let has_more = (messages.len() as i64) > eff_limit;
        if has_more {
            messages.truncate(eff_limit as usize);
        }

        attach_reactions(&conn, &mut messages, viewer_id)?;
        Ok((messages, has_more))
    }

    pub fn get_message(&self, id: &str) -> ApiResult<Option<ChatMessage>> {
        self.get_message_for_user(id, "")
    }

    pub fn get_message_for_user(
        &self,
        id: &str,
        viewer_id: &str,
    ) -> ApiResult<Option<ChatMessage>> {
        let conn = self.conn()?;
        let sql = format!("{MESSAGE_SELECT} WHERE m.id = ?1");
        let mut msg = conn
            .query_row(&sql, params![id], map_message_row)
            .optional()?;
        if let Some(ref mut m) = msg {
            attach_reactions(&conn, std::slice::from_mut(m), viewer_id)?;
        }
        Ok(msg)
    }

    pub fn list_thread_replies(
        &self,
        root_id: &str,
        limit: i64,
    ) -> ApiResult<(Vec<ChatMessage>, bool)> {
        self.list_thread_replies_for_user(root_id, limit, "")
    }

    pub fn list_thread_replies_for_user(
        &self,
        root_id: &str,
        limit: i64,
        viewer_id: &str,
    ) -> ApiResult<(Vec<ChatMessage>, bool)> {
        let conn = self.conn()?;
        let eff_limit = if limit <= 0 { 200 } else { limit.clamp(1, 500) };
        let sql = format!(
            "{MESSAGE_SELECT} WHERE m.parent_id = ?1 ORDER BY m.created_at DESC, m.rowid DESC LIMIT ?2"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt
            .query_map(params![root_id, eff_limit + 1], map_message_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let has_more = (rows.len() as i64) > eff_limit;
        if has_more {
            rows.truncate(eff_limit as usize);
        }
        // Keep the newest `eff_limit` replies, displayed oldest -> newest.
        rows.reverse();
        attach_reactions(&conn, &mut rows, viewer_id)?;
        Ok((rows, has_more))
    }

    pub fn insert_message(
        &self,
        channel_slug: &str,
        parent_id: Option<&str>,
        thread_title: Option<&str>,
        user_id: &str,
        body: &str,
        media_ref: Option<&MediaRef>,
    ) -> ApiResult<ChatMessage> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let chan_archived: Option<Option<String>> = tx
            .query_row(
                "SELECT archived_at FROM channels WHERE slug = ?1",
                params![channel_slug],
                |r| r.get(0),
            )
            .optional()?;
        let Some(archived_at) = chan_archived else {
            return Err(ApiError::NotFound(format!(
                "Unknown channel '{channel_slug}'"
            )));
        };
        if archived_at.is_some() {
            return Err(ApiError::Conflict(
                "This channel is archived and read-only.".into(),
            ));
        }

        let id = uuid::Uuid::new_v4().to_string();
        let mut now_dt = Utc::now();
        if parent_id.is_none() {
            // Keep top-level channel message timestamps strictly monotonic to the millisecond
            // so legacy `?before=<created_at>` cursors cannot skip same-ms page-boundary ties.
            let latest_ts: Option<String> = tx
                .query_row(
                    "SELECT MAX(created_at) FROM chat_messages
                     WHERE channel_slug = ?1 AND parent_id IS NULL",
                    params![channel_slug],
                    |r| r.get(0),
                )
                .optional()?
                .flatten();
            if let Some(max_ts) = latest_ts {
                if let Ok(parsed) = DateTime::parse_from_rfc3339(&max_ts) {
                    let max_utc = parsed.with_timezone(&Utc);
                    if now_dt <= max_utc {
                        now_dt = max_utc + Duration::milliseconds(1);
                    }
                }
            }
        }
        let now = now_dt.to_rfc3339_opts(SecondsFormat::Millis, true);
        let media_ref_json = match media_ref {
            Some(mr) => Some(serde_json::to_string(mr)?),
            None => None,
        };

        tx.execute(
            "INSERT INTO chat_messages (
                id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, ?8, NULL)",
            params![
                id,
                channel_slug,
                parent_id,
                thread_title,
                user_id,
                body,
                media_ref_json,
                now,
            ],
        )?;

        if parent_id.is_none() {
            tx.execute(
                "INSERT INTO channel_read_state (user_id, channel_slug, last_read_message_id, last_read_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(user_id, channel_slug) DO UPDATE SET
                     last_read_message_id = excluded.last_read_message_id,
                     last_read_at = excluded.last_read_at",
                params![user_id, channel_slug, id, now],
            )?;
        }

        tx.commit()?;
        drop(conn);

        self.get_message_for_user(&id, user_id)?
            .ok_or_else(|| ApiError::Internal("Inserted chat message could not be loaded".into()))
    }

    pub fn edit_message(&self, id: &str, body: &str) -> ApiResult<Option<ChatMessage>> {
        let conn = self.conn()?;
        let archived: Option<Option<String>> = conn
            .query_row(
                "SELECT c.archived_at
                 FROM chat_messages m
                 JOIN channels c ON c.slug = m.channel_slug
                 WHERE m.id = ?1",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(archived_at) = archived else {
            return Ok(None);
        };
        if archived_at.is_some() {
            return Err(ApiError::Conflict(
                "Cannot edit messages in an archived channel.".into(),
            ));
        }
        let now = now_iso();
        let changed = conn.execute(
            "UPDATE chat_messages SET body = ?1, edited_at = ?2 WHERE id = ?3",
            params![body, now, id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.get_message(id)
    }

    pub fn set_message_pinned(&self, id: &str, pinned: bool) -> ApiResult<Option<ChatMessage>> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE chat_messages SET pinned = ?1 WHERE id = ?2",
            params![bool_to_i64(pinned), id],
        )?;
        drop(conn);
        if changed == 0 {
            return Ok(None);
        }
        self.get_message(id)
    }

    pub fn delete_message(&self, id: &str) -> ApiResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let changed = tx.execute("DELETE FROM chat_messages WHERE id = ?1", params![id])?;
        if changed > 0 {
            let now = now_iso();
            cleanup_deleted_chat_thread_refs_tx(&tx, &[id], &now)?;
        }
        tx.commit()?;
        Ok(changed > 0)
    }

    /// Lists all chat messages authored by `user_id`, with thread replies ordered before
    /// top-level messages so per-message deletion counts and broadcasts every authored message.
    pub fn list_user_messages_for_purge(
        &self,
        user_id: &str,
    ) -> ApiResult<Vec<(String, String, Option<String>)>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, channel_slug, parent_id
             FROM chat_messages
             WHERE user_id = ?1
             ORDER BY CASE WHEN parent_id IS NULL THEN 1 ELSE 0 END ASC, created_at ASC",
        )?;
        let rows = stmt
            .query_map(params![user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn toggle_reaction(
        &self,
        message_id: &str,
        user_id: &str,
        reaction: &str,
    ) -> ApiResult<(MessageReactionsResponse, bool, i64)> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let meta: Option<(String, Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT m.channel_slug, m.parent_id, c.archived_at
                 FROM chat_messages m
                 JOIN channels c ON c.slug = m.channel_slug
                 WHERE m.id = ?1",
                params![message_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((channel_slug, parent_id, archived_at)) = meta else {
            return Err(ApiError::NotFound("Message not found.".into()));
        };
        if archived_at.is_some() {
            return Err(ApiError::Conflict(
                "Cannot react to messages in an archived channel.".into(),
            ));
        }

        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM chat_reactions WHERE message_id = ?1 AND user_id = ?2 AND reaction = ?3",
                params![message_id, user_id, reaction],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);

        let added = if exists {
            tx.execute(
                "DELETE FROM chat_reactions WHERE message_id = ?1 AND user_id = ?2 AND reaction = ?3",
                params![message_id, user_id, reaction],
            )?;
            false
        } else {
            let now = now_iso();
            tx.execute(
                "INSERT INTO chat_reactions (message_id, user_id, reaction, created_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![message_id, user_id, reaction, now],
            )?;
            true
        };

        let reactions = query_message_reactions(&tx, message_id, user_id)?;
        let reaction_count = reactions
            .iter()
            .find(|r| r.reaction == reaction)
            .map(|r| r.count)
            .unwrap_or(0);

        tx.commit()?;

        Ok((
            MessageReactionsResponse {
                message_id: message_id.to_string(),
                channel_slug,
                parent_id,
                reactions,
            },
            added,
            reaction_count,
        ))
    }

    pub fn thread_participant_ids(&self, root_id: &str) -> ApiResult<Vec<String>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT DISTINCT user_id FROM chat_messages
             WHERE (id = ?1 OR parent_id = ?1)
               AND user_id NOT IN ('system-mchub-bot', 'system-former-member')",
        )?;
        let rows = stmt
            .query_map(params![root_id], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    // ---- Issues ----

    pub fn issue_counts(&self) -> ApiResult<IssueCounts> {
        let conn = self.conn()?;
        let (open, investigating, resolved, wont_fix, total): (i64, i64, i64, i64, i64) = conn
            .query_row(
                "SELECT
                    COALESCE(SUM(CASE WHEN status = 'open' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status = 'investigating' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status = 'resolved' THEN 1 ELSE 0 END), 0),
                    COALESCE(SUM(CASE WHEN status = 'wont_fix' THEN 1 ELSE 0 END), 0),
                    COUNT(*)
                 FROM issues",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )?;
        let total_votes: i64 =
            conn.query_row("SELECT COUNT(*) FROM issue_votes", [], |r| r.get(0))?;

        Ok(IssueCounts {
            open,
            investigating,
            resolved,
            wont_fix,
            total,
            total_votes,
        })
    }

    pub fn list_issues(
        &self,
        filter: &IssueFilter,
        viewer_id: &str,
    ) -> ApiResult<(Vec<IssueSummary>, i64, bool)> {
        let conn = self.conn()?;

        let mut where_clauses: Vec<&'static str> = Vec::new();
        let mut where_params: Vec<Value> = Vec::new();

        if let Some(status) = filter.status {
            where_clauses.push("i.status = ?");
            where_params.push(Value::Text(status.as_str().to_string()));
        }
        if let Some(kind) = filter.media_kind {
            where_clauses.push("i.media_kind = ?");
            where_params.push(Value::Text(kind.as_str().to_string()));
        }
        if let Some(platform) = filter.platform {
            where_clauses.push("i.platform = ?");
            where_params.push(Value::Text(platform.as_str().to_string()));
        }
        if let Some(severity) = filter.severity {
            where_clauses.push("i.severity = ?");
            where_params.push(Value::Text(severity.as_str().to_string()));
        }
        if let Some(ref reporter_id) = filter.reporter_id {
            if !reporter_id.trim().is_empty() {
                where_clauses.push("i.reporter_id = ?");
                where_params.push(Value::Text(reporter_id.trim().to_string()));
            }
        }
        if let Some(ref q) = filter.query {
            let trimmed = q.trim();
            if !trimmed.is_empty() {
                if let Some(fts_q) = build_fts5_match_query(trimmed) {
                    where_clauses
                        .push("i.rowid IN (SELECT rowid FROM issues_fts WHERE issues_fts MATCH ?)");
                    where_params.push(Value::Text(fts_q));
                } else {
                    let pattern = escape_like(trimmed);
                    where_clauses.push(
                        r#"(i.summary LIKE ? ESCAPE '\'
                            OR i.media_title LIKE ? ESCAPE '\'
                            OR COALESCE(i.media_detail, '') LIKE ? ESCAPE '\'
                            OR COALESCE(i.symptom, '') LIKE ? ESCAPE '\'
                            OR i.description LIKE ? ESCAPE '\'
                            OR COALESCE(i.platform_details, '') LIKE ? ESCAPE '\')"#,
                    );
                    for _ in 0..6 {
                        where_params.push(Value::Text(pattern.clone()));
                    }
                }
            }
        }

        let where_sql = if where_clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", where_clauses.join(" AND "))
        };

        let count_sql = format!("SELECT COUNT(*) FROM issues i{where_sql}");
        let total_matching: i64 =
            conn.query_row(&count_sql, params_from_iter(where_params.iter()), |r| {
                r.get(0)
            })?;

        let order_sql = match filter.sort.trim().to_ascii_lowercase().as_str() {
            "votes" => " ORDER BY vote_count DESC, i.created_at DESC, i.rowid DESC",
            "updated" => " ORDER BY i.updated_at DESC, i.created_at DESC, i.rowid DESC",
            _ => " ORDER BY i.created_at DESC, i.rowid DESC",
        };

        let eff_limit = if filter.limit <= 0 {
            DEFAULT_ISSUE_PAGE_LIMIT
        } else {
            filter.limit.clamp(1, MAX_ISSUE_PAGE_LIMIT)
        };
        let eff_offset = filter.offset.max(0);

        let select_sql = format!("{ISSUE_SELECT}{where_sql}{order_sql} LIMIT ? OFFSET ?");
        let mut select_params: Vec<Value> = Vec::with_capacity(where_params.len() + 3);
        select_params.push(Value::Text(viewer_id.to_string()));
        select_params.extend(where_params);
        select_params.push(Value::Integer(eff_limit + 1));
        select_params.push(Value::Integer(eff_offset));

        let mut stmt = conn.prepare(&select_sql)?;
        let mut issues = stmt
            .query_map(params_from_iter(select_params.iter()), map_issue_row)?
            .collect::<Result<Vec<_>, _>>()?;

        let has_more = (issues.len() as i64) > eff_limit;
        if has_more {
            issues.truncate(eff_limit as usize);
        }

        Ok((issues, total_matching, has_more))
    }

    pub fn get_issue(&self, id: &str, viewer_id: &str) -> ApiResult<Option<IssueSummary>> {
        let conn = self.conn()?;
        let sql = format!("{ISSUE_SELECT} WHERE i.id = ?");
        conn.query_row(&sql, params![viewer_id, id], map_issue_row)
            .optional()
            .map_err(ApiError::from)
    }

    pub fn create_issue(
        &self,
        reporter_id: &str,
        req: &CreateIssueRequest,
        summary: &str,
    ) -> ApiResult<IssueSummary> {
        self.create_issue_with_snapshot(reporter_id, req, summary, None)
    }

    pub fn create_issue_with_snapshot(
        &self,
        reporter_id: &str,
        req: &CreateIssueRequest,
        summary: &str,
        snapshot: Option<&PlaybackSnapshot>,
    ) -> ApiResult<IssueSummary> {
        let conn = self.conn()?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        let snapshot_json = snapshot.and_then(|s| serde_json::to_string(s).ok());

        conn.execute(
            "INSERT INTO issues (
                id, reporter_id, platform, platform_details, media_kind, media_item_id,
                media_title, media_detail, symptom, summary, description, severity, status,
                admin_note, resolved_by, playback_snapshot_json, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'open', NULL, NULL, ?13, ?14, ?14)",
            params![
                id,
                reporter_id,
                req.platform.as_str(),
                req.platform_details.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                req.media_kind.as_str(),
                req.media_item_id.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                req.media_title.trim(),
                req.media_detail.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                req.symptom.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                summary.trim(),
                req.description.trim(),
                req.severity.as_str(),
                snapshot_json,
                now,
            ],
        )?;
        drop(conn);

        self.get_issue(&id, reporter_id)?
            .ok_or_else(|| ApiError::Internal("Inserted issue could not be loaded".into()))
    }

    pub fn get_issue_playback_snapshot(
        &self,
        issue_id: &str,
    ) -> ApiResult<Option<PlaybackSnapshot>> {
        let conn = self.conn()?;
        let raw: Option<Option<String>> = conn
            .query_row(
                "SELECT playback_snapshot_json FROM issues WHERE id = ?1",
                params![issue_id],
                |r| r.get(0),
            )
            .optional()?;
        match raw.flatten() {
            Some(json) => Ok(serde_json::from_str::<PlaybackSnapshot>(&json).ok()),
            None => Ok(None),
        }
    }

    pub fn find_duplicate_issues(
        &self,
        media_item_id: Option<&str>,
        media_title: &str,
        media_kind: Option<MediaKind>,
        viewer_id: &str,
    ) -> ApiResult<Vec<IssueSummary>> {
        let item_id = media_item_id.map(str::trim).filter(|s| !s.is_empty());
        let clean_title = media_title.trim();

        let mut branches = Vec::new();
        let mut params_vec: Vec<Value> = vec![Value::Text(viewer_id.to_string())];

        if let Some(iid) = item_id {
            branches.push("i.media_item_id = ?");
            params_vec.push(Value::Text(iid.to_string()));
        }
        if clean_title.chars().count() >= 2 {
            branches.push("LOWER(TRIM(i.media_title)) = LOWER(?)");
            params_vec.push(Value::Text(clean_title.to_string()));
            if clean_title.chars().count() >= 4 {
                branches.push(r#"i.media_title LIKE ? ESCAPE '\'"#);
                params_vec.push(Value::Text(escape_like(clean_title)));
            }
        }

        if branches.is_empty() {
            return Ok(Vec::new());
        }

        let kind_clause = if let Some(kind) = media_kind {
            params_vec.push(Value::Text(kind.as_str().to_string()));
            "\n               AND i.media_kind = ?"
        } else {
            ""
        };

        let sql = format!(
            "{ISSUE_SELECT}
             WHERE i.status IN ('open', 'investigating')
               AND i.merged_into_id IS NULL
               AND ({}){kind_clause}
             ORDER BY
               (CASE
                  WHEN i.media_item_id = ? THEN 0
                  WHEN LOWER(TRIM(i.media_title)) = LOWER(?) THEN 1
                  ELSE 2
                END) ASC,
               vote_count DESC,
               i.updated_at DESC
             LIMIT 5",
            branches.join(" OR ")
        );
        params_vec.push(Value::Text(item_id.unwrap_or("").to_string()));
        params_vec.push(Value::Text(clean_title.to_string()));

        let conn = self.conn()?;
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(params_from_iter(params_vec.iter()), map_issue_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_issue_summary_title(&self, issue_id: &str) -> ApiResult<Option<String>> {
        let conn = self.conn()?;
        let summary: Option<String> = conn
            .query_row(
                "SELECT summary FROM issues WHERE id = ?1",
                params![issue_id],
                |r| r.get(0),
            )
            .optional()?;
        Ok(summary)
    }

    pub fn merged_target_conflict(&self, target_id: &str, action: &str) -> ApiResult<ApiError> {
        let conn = self.conn()?;
        merged_conflict_tx(&conn, target_id, action)
    }

    pub fn set_issue_screenshot(
        &self,
        issue_id: &str,
        rel_path: &str,
        mime: &str,
        bytes: i64,
    ) -> ApiResult<Option<String>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let prev: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT screenshot_path, merged_into_id FROM issues WHERE id = ?1",
                params![issue_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((old_path, merged_into_id)) = prev else {
            return Err(ApiError::NotFound("Issue not found".into()));
        };
        if let Some(ref target_id) = merged_into_id {
            return Err(merged_conflict_tx(&tx, target_id, "change screenshots")?);
        }
        let now = now_iso();
        tx.execute(
            "UPDATE issues
             SET screenshot_path = ?1, screenshot_mime = ?2, screenshot_bytes = ?3, updated_at = ?4
             WHERE id = ?5",
            params![rel_path, mime, bytes, now, issue_id],
        )?;
        tx.commit()?;
        Ok(old_path)
    }

    pub fn clear_issue_screenshot(&self, issue_id: &str) -> ApiResult<Option<String>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let prev: Option<(Option<String>, Option<String>)> = tx
            .query_row(
                "SELECT screenshot_path, merged_into_id FROM issues WHERE id = ?1",
                params![issue_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((old_path, merged_into_id)) = prev else {
            return Err(ApiError::NotFound("Issue not found".into()));
        };
        if let Some(ref target_id) = merged_into_id {
            return Err(merged_conflict_tx(&tx, target_id, "change screenshots")?);
        }
        if old_path.is_some() {
            let now = now_iso();
            tx.execute(
                "UPDATE issues
                 SET screenshot_path = NULL, screenshot_mime = NULL, screenshot_bytes = NULL, updated_at = ?1
                 WHERE id = ?2",
                params![now, issue_id],
            )?;
        }
        tx.commit()?;
        Ok(old_path)
    }

    pub fn get_issue_screenshot_meta(
        &self,
        issue_id: &str,
    ) -> ApiResult<Option<(String, String, i64)>> {
        let conn = self.conn()?;
        let row: Option<(Option<String>, Option<String>, Option<i64>)> = conn
            .query_row(
                "SELECT screenshot_path, screenshot_mime, screenshot_bytes FROM issues WHERE id = ?1",
                params![issue_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        match row {
            Some((Some(path), Some(mime), Some(bytes))) => Ok(Some((path, mime, bytes))),
            _ => Ok(None),
        }
    }

    pub fn claim_outage_alert(&self, issue_id: &str) -> ApiResult<bool> {
        let conn = self.conn()?;
        let now = now_iso();
        let changed = conn.execute(
            "UPDATE issues
             SET alert_outage_notified_at = ?1
             WHERE id = ?2
               AND alert_outage_notified_at IS NULL",
            params![now, issue_id],
        )?;
        Ok(changed > 0)
    }

    pub fn claim_vote_threshold_alert(
        &self,
        issue_id: &str,
        threshold: i64,
        _mark_pending: bool,
    ) -> ApiResult<bool> {
        let conn = self.conn()?;
        let now = now_iso();
        let changed = conn.execute(
            "UPDATE issues
             SET alert_vote_notified_at = ?1,
                 alert_vote_pending = 0,
                 alert_vote_attempts = 0,
                 alert_vote_next_retry_at = NULL
             WHERE id = ?2
               AND alert_vote_notified_at IS NULL
               AND (SELECT COUNT(*) FROM issue_votes WHERE issue_id = ?2) >= ?3",
            params![now, issue_id, threshold],
        )?;
        Ok(changed > 0)
    }

    pub fn enqueue_alert_outbox(
        &self,
        event_kind: &str,
        channel: &str,
        payload_json: &str,
        dedupe_key: &str,
    ) -> ApiResult<Option<String>> {
        let conn = self.conn()?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO alert_outbox (
                id, event_kind, channel, payload_json, dedupe_key,
                status, attempts, next_attempt_at, last_error, created_at, delivered_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, NULL, ?6, NULL)",
            params![id, event_kind, channel, payload_json, dedupe_key, now],
        )?;
        if inserted > 0 {
            Ok(Some(id))
        } else {
            Ok(None)
        }
    }

    /// Atomically inserts a completed or failed first-attempt `alert_outbox` record (used by
    /// direct admin test alerts) so the background worker cannot pick up and double-send the row
    /// between enqueue and outcome recording.
    /// Returns `Ok(Some((id, still_pending)))`, or `Ok(None)` if `dedupe_key` already existed.
    #[allow(clippy::too_many_arguments)]
    pub fn insert_alert_outbox_with_outcome(
        &self,
        event_kind: &str,
        channel: &str,
        payload_json: &str,
        dedupe_key: &str,
        failure: Option<(&str, Option<i64>)>,
        max_attempts: i64,
        backoff_fn: impl Fn(i64) -> i64,
    ) -> ApiResult<Option<(String, bool)>> {
        let conn = self.conn()?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        let (status, next_attempt_at, last_error, delivered_at, still_pending) = match failure {
            None => ("delivered", now.clone(), None, Some(now.clone()), false),
            Some((sanitized_error, _)) if 1 >= max_attempts => {
                ("failed", now.clone(), Some(sanitized_error), None, false)
            }
            Some((sanitized_error, retry_after_secs)) => {
                let delay_secs = retry_after_secs
                    .unwrap_or_else(|| backoff_fn(1))
                    .clamp(1, 86_400);
                let next_at = (Utc::now() + Duration::seconds(delay_secs))
                    .to_rfc3339_opts(SecondsFormat::Millis, true);
                ("pending", next_at, Some(sanitized_error), None, true)
            }
        };
        let inserted = conn.execute(
            "INSERT OR IGNORE INTO alert_outbox (
                id, event_kind, channel, payload_json, dedupe_key,
                status, attempts, next_attempt_at, last_error, created_at, delivered_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 1, ?7, ?8, ?9, ?10)",
            params![
                id,
                event_kind,
                channel,
                payload_json,
                dedupe_key,
                status,
                next_attempt_at,
                last_error,
                now,
                delivered_at,
            ],
        )?;
        if inserted > 0 {
            Ok(Some((id, still_pending)))
        } else {
            Ok(None)
        }
    }

    /// Expands migrated legacy vote-threshold outbox rows (`channel = 'all'`) into
    /// independent per-channel rows for each currently configured alert channel.
    pub fn expand_migrated_outbox_rows(
        &self,
        configured_channels: &[String],
        batch_limit: i64,
    ) -> ApiResult<usize> {
        if configured_channels.is_empty() {
            return Ok(0);
        }
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_iso();
        let eff_limit = batch_limit.clamp(1, 100);
        let rows: Vec<(String, String, String, String, i64, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, event_kind, payload_json, dedupe_key, attempts, created_at
                 FROM alert_outbox
                 WHERE status = 'pending'
                   AND channel = 'all'
                   AND next_attempt_at <= ?1
                 ORDER BY next_attempt_at ASC, created_at ASC
                 LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![now, eff_limit], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        let mut expanded = 0usize;
        for (old_id, event_kind, payload_json, old_dedupe_key, attempts, created_at) in rows {
            let base_key = old_dedupe_key
                .strip_suffix(":all")
                .unwrap_or(&old_dedupe_key);
            for ch in configured_channels {
                let new_id = uuid::Uuid::new_v4().to_string();
                let dedupe_key = format!("{base_key}:{ch}");
                tx.execute(
                    "INSERT OR IGNORE INTO alert_outbox (
                        id, event_kind, channel, payload_json, dedupe_key,
                        status, attempts, next_attempt_at, last_error, created_at, delivered_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, 'pending', ?6, ?7, NULL, ?8, NULL)",
                    params![
                        new_id,
                        event_kind,
                        ch,
                        payload_json,
                        dedupe_key,
                        attempts.max(0),
                        now,
                        created_at,
                    ],
                )?;
            }
            tx.execute("DELETE FROM alert_outbox WHERE id = ?1", params![old_id])?;
            expanded += 1;
        }
        tx.commit()?;
        Ok(expanded)
    }

    pub fn list_due_alert_outbox(&self, limit: i64) -> ApiResult<Vec<AlertOutboxRow>> {
        let conn = self.conn()?;
        let now = now_iso();
        let eff_limit = limit.clamp(1, 100);
        let mut stmt = conn.prepare(
            "SELECT id, event_kind, channel, payload_json, dedupe_key, status,
                    attempts, next_attempt_at, last_error, created_at, delivered_at
             FROM alert_outbox
             WHERE status = 'pending'
               AND channel != 'all'
               AND next_attempt_at <= ?1
             ORDER BY next_attempt_at ASC, created_at ASC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![now, eff_limit], map_alert_outbox_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn get_alert_outbox_rows_by_ids(&self, ids: &[String]) -> ApiResult<Vec<AlertOutboxRow>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let mut out = Vec::with_capacity(ids.len());
        let mut stmt = conn.prepare(
            "SELECT id, event_kind, channel, payload_json, dedupe_key, status,
                    attempts, next_attempt_at, last_error, created_at, delivered_at
             FROM alert_outbox
             WHERE id = ?1",
        )?;
        for id in ids {
            if let Some(row) = stmt
                .query_row(params![id], map_alert_outbox_row)
                .optional()?
            {
                out.push(row);
            }
        }
        Ok(out)
    }

    pub fn mark_alert_outbox_delivered(&self, id: &str) -> ApiResult<bool> {
        let conn = self.conn()?;
        let now = now_iso();
        let changed = conn.execute(
            "UPDATE alert_outbox
             SET status = 'delivered',
                 attempts = attempts + 1,
                 last_error = NULL,
                 delivered_at = ?1
             WHERE id = ?2
               AND status = 'pending'",
            params![now, id],
        )?;
        Ok(changed > 0)
    }

    /// Records a failed outbox delivery attempt.
    /// Returns `Ok(true)` if the row remains `pending` for a future retry, or `Ok(false)` if
    /// max attempts were reached and the row transitioned to terminal `failed`.
    pub fn record_alert_outbox_failure(
        &self,
        id: &str,
        sanitized_error: &str,
        retry_after_secs: Option<i64>,
        max_attempts: i64,
        backoff_fn: impl Fn(i64) -> i64,
    ) -> ApiResult<bool> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let prev_attempts: Option<i64> = tx
            .query_row(
                "SELECT attempts FROM alert_outbox WHERE id = ?1 AND status = 'pending'",
                params![id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(prev) = prev_attempts else {
            return Ok(false);
        };
        let next_attempts = prev + 1;
        let now = now_iso();
        if next_attempts >= max_attempts {
            tx.execute(
                "UPDATE alert_outbox
                 SET status = 'failed',
                     attempts = ?1,
                     last_error = ?2,
                     next_attempt_at = ?3
                 WHERE id = ?4",
                params![next_attempts, sanitized_error, now, id],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        let delay_secs = retry_after_secs
            .unwrap_or_else(|| backoff_fn(next_attempts))
            .clamp(1, 86_400);
        let next_attempt_at = (Utc::now() + Duration::seconds(delay_secs))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        tx.execute(
            "UPDATE alert_outbox
             SET attempts = ?1,
                 last_error = ?2,
                 next_attempt_at = ?3
             WHERE id = ?4",
            params![next_attempts, sanitized_error, next_attempt_at, id],
        )?;
        tx.commit()?;
        Ok(true)
    }

    pub fn alert_outbox_health(&self) -> ApiResult<AlertOutboxHealth> {
        let conn = self.conn()?;
        let pending_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM alert_outbox WHERE status = 'pending'",
            [],
            |r| r.get(0),
        )?;
        let cutoff_24h =
            (Utc::now() - Duration::hours(24)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let failed_last_24h: i64 = conn.query_row(
            "SELECT COUNT(*)
             FROM alert_outbox
             WHERE status = 'failed'
               AND next_attempt_at >= ?1",
            params![cutoff_24h],
            |r| r.get(0),
        )?;
        // A final failure stops counting once the same channel has delivered something since.
        // `next_attempt_at` is the time of failure only on `failed` rows; on `pending` rows it is
        // the next retry, so those errors carry no date.
        let last_err: Option<(String, Option<String>)> = conn
            .query_row(
                "SELECT o.last_error,
                        CASE WHEN o.status = 'failed' THEN o.next_attempt_at END
                 FROM alert_outbox o
                 WHERE o.status != 'delivered'
                   AND o.last_error IS NOT NULL
                   AND o.last_error != ''
                   AND NOT (o.status = 'failed' AND EXISTS (
                       SELECT 1 FROM alert_outbox later
                       WHERE later.status = 'delivered'
                         AND later.channel = o.channel
                         AND later.delivered_at > o.next_attempt_at))
                 ORDER BY o.created_at DESC, o.rowid DESC
                 LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (last_error, last_error_at) = match last_err {
            Some((e, ts)) => (Some(e), ts),
            None => (None, None),
        };
        Ok(AlertOutboxHealth {
            pending_count,
            failed_last_24h,
            last_error,
            last_error_at,
        })
    }

    /// Deletes finished alerts past their retention. Alerts still waiting to retry are never
    /// touched, and each channel keeps its newest delivery: `alert_outbox_health` needs it to
    /// know that an older failure on that channel is over.
    pub fn prune_alert_outbox(&self, delivered_days: i64, failed_days: i64) -> ApiResult<usize> {
        let conn = self.conn()?;
        let cutoff = |days: i64| {
            (Utc::now() - Duration::days(days.max(1))).to_rfc3339_opts(SecondsFormat::Millis, true)
        };
        let delivered = conn.execute(
            "DELETE FROM alert_outbox
             WHERE status = 'delivered'
               AND delivered_at < ?1
               AND EXISTS (
                   SELECT 1 FROM alert_outbox newer
                   WHERE newer.status = 'delivered'
                     AND newer.channel = alert_outbox.channel
                     AND newer.delivered_at > alert_outbox.delivered_at)",
            params![cutoff(delivered_days)],
        )?;
        let failed = conn.execute(
            "DELETE FROM alert_outbox
             WHERE status = 'failed'
               AND next_attempt_at < ?1",
            params![cutoff(failed_days)],
        )?;
        Ok(delivered + failed)
    }

    /// Resolves an issue ID through any `merged_into_id` chain to its canonical issue ID.
    /// Returns `Ok(None)` if the starting issue (or its merge target) does not exist.
    pub fn resolve_canonical_issue_id(&self, issue_id: &str) -> ApiResult<Option<String>> {
        let conn = self.conn()?;
        let mut current = issue_id.to_string();
        for _ in 0..5 {
            let row: Option<Option<String>> = conn
                .query_row(
                    "SELECT merged_into_id FROM issues WHERE id = ?1",
                    params![current],
                    |r| r.get(0),
                )
                .optional()?;
            match row {
                None => return Ok(None),
                Some(None) => return Ok(Some(current)),
                Some(Some(next_id)) => {
                    if next_id == current {
                        return Ok(Some(current));
                    }
                    current = next_id;
                }
            }
        }
        Ok(Some(current))
    }

    pub fn merge_issue(
        &self,
        source_id: &str,
        target_id: &str,
        actor: &UserSummary,
        note: Option<&str>,
    ) -> ApiResult<(MergeIssueResponse, Vec<String>)> {
        if source_id == target_id {
            return Err(ApiError::BadRequest(
                "Cannot merge an issue into itself".into(),
            ));
        }

        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let src_row: Option<(String, Option<String>, String)> = tx
            .query_row(
                "SELECT reporter_id, merged_into_id, summary FROM issues WHERE id = ?1",
                params![source_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((src_reporter_id, src_merged_into, src_summary)) = src_row else {
            return Err(ApiError::NotFound("Source issue not found".into()));
        };
        if src_merged_into.is_some() {
            return Err(ApiError::Conflict(
                "Source issue has already been merged into another ticket".into(),
            ));
        }

        let tgt_row: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT merged_into_id, summary FROM issues WHERE id = ?1",
                params![target_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((tgt_merged_into, tgt_summary)) = tgt_row else {
            return Err(ApiError::NotFound("Target issue not found".into()));
        };
        if tgt_merged_into.is_some() {
            return Err(ApiError::BadRequest(
                "Target issue is itself merged; choose the canonical ticket instead".into(),
            ));
        }

        let mut watcher_stmt = tx.prepare(
            "SELECT reporter_id FROM issues WHERE id = ?1
             UNION
             SELECT user_id FROM issue_votes WHERE issue_id = ?1",
        )?;
        let watcher_ids = watcher_stmt
            .query_map(params![source_id], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        drop(watcher_stmt);

        let now = now_iso();
        let mut votes_added: i64 = 0;
        for uid in &watcher_ids {
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO issue_votes (issue_id, user_id, created_at) VALUES (?1, ?2, ?3)",
                params![target_id, uid, now],
            )?;
            votes_added += inserted as i64;
        }
        // Ensure reporter vote is counted even if watcher list was somehow empty
        if !watcher_ids.contains(&src_reporter_id) {
            let inserted = tx.execute(
                "INSERT OR IGNORE INTO issue_votes (issue_id, user_id, created_at) VALUES (?1, ?2, ?3)",
                params![target_id, src_reporter_id, now],
            )?;
            votes_added += inserted as i64;
        }

        let clean_note = note.map(str::trim).filter(|s| !s.is_empty());
        let src_admin_note = match clean_note {
            Some(extra) => {
                format!("Merged duplicate into canonical ticket ({tgt_summary}): {extra}")
            }
            None => format!("Merged duplicate into canonical ticket: {tgt_summary}"),
        };
        tx.execute(
            "UPDATE issues
             SET status = 'wont_fix',
                 merged_into_id = ?1,
                 resolved_by = ?2,
                 admin_note = ?3,
                 updated_at = ?4
             WHERE id = ?5",
            params![
                target_id,
                actor.display_name,
                src_admin_note,
                now,
                source_id
            ],
        )?;
        tx.execute(
            "UPDATE issues SET updated_at = ?1 WHERE id = ?2",
            params![now, target_id],
        )?;

        let src_comment = format!("Merged into canonical ticket [{tgt_summary}].");
        let tgt_comment = match clean_note {
            Some(extra) => {
                format!("Merged duplicate ticket [{src_summary}] (+{votes_added} vote(s)): {extra}")
            }
            None => {
                format!("Merged duplicate ticket [{src_summary}] (+{votes_added} vote(s)).")
            }
        };
        tx.execute(
            "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            params![
                uuid::Uuid::new_v4().to_string(),
                source_id,
                actor.id,
                src_comment,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            params![
                uuid::Uuid::new_v4().to_string(),
                target_id,
                actor.id,
                tgt_comment,
                now
            ],
        )?;

        tx.commit()?;
        drop(conn);

        let source = self
            .get_issue(source_id, &actor.id)?
            .ok_or_else(|| ApiError::Internal("Merged source issue could not be loaded".into()))?;
        let target = self
            .get_issue(target_id, &actor.id)?
            .ok_or_else(|| ApiError::Internal("Merged target issue could not be loaded".into()))?;

        Ok((
            MergeIssueResponse {
                source,
                target,
                votes_added,
            },
            watcher_ids,
        ))
    }

    pub fn unmerge_issue(
        &self,
        source_id: &str,
        actor: &UserSummary,
    ) -> ApiResult<(IssueSummary, IssueComment, IssueCounts)> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let src_row: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT merged_into_id, summary FROM issues WHERE id = ?1",
                params![source_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((merged_into_id, src_summary)) = src_row else {
            return Err(ApiError::NotFound("Issue not found.".into()));
        };
        let Some(prev_target_id) = merged_into_id else {
            return Err(ApiError::Conflict("This issue is not merged.".into()));
        };

        let prev_target_summary: Option<String> = tx
            .query_row(
                "SELECT summary FROM issues WHERE id = ?1",
                params![prev_target_id],
                |r| r.get(0),
            )
            .optional()?;

        let now = now_iso();
        tx.execute(
            "UPDATE issues
             SET merged_into_id = NULL,
                 status = 'open',
                 resolved_by = NULL,
                 alert_outage_notified_at = NULL,
                 admin_note = CASE
                     WHEN admin_note LIKE 'Merged duplicate into canonical ticket%' THEN NULL
                     ELSE admin_note
                 END,
                 updated_at = ?1
             WHERE id = ?2",
            params![now, source_id],
        )?;

        let comment_id = uuid::Uuid::new_v4().to_string();
        let comment_body = match prev_target_summary.as_deref() {
            Some(ts) => format!("Unmerged from #{prev_target_id} ({ts}) and reopened."),
            None => format!("Unmerged from #{prev_target_id} and reopened."),
        };
        tx.execute(
            "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
             VALUES (?1, ?2, ?3, ?4, 1, ?5)",
            params![comment_id, source_id, actor.id, comment_body, now],
        )?;

        let comment = tx.query_row(
            "SELECT
                c.id,
                c.issue_id,
                c.body,
                c.is_status_note,
                c.created_at,
                u.id,
                u.username,
                u.display_name,
                u.is_admin,
                u.primary_image_tag
             FROM issue_comments c
             JOIN users u ON u.id = c.user_id
             WHERE c.id = ?1",
            params![comment_id],
            map_issue_comment_row,
        )?;

        let audit_meta = serde_json::json!({ "previous_target_id": prev_target_id });
        insert_audit_tx(
            &tx,
            Some(actor),
            "issue_unmerged",
            "issue",
            source_id,
            &format!("Unmerged [{src_summary}] from #{prev_target_id} and reopened"),
            Some(&audit_meta),
            &now,
        )?;

        tx.commit()?;
        drop(conn);

        let reopened = self
            .get_issue(source_id, &actor.id)?
            .ok_or_else(|| ApiError::Internal("Unmerged issue could not be loaded".into()))?;
        let counts = self.issue_counts()?;
        Ok((reopened, comment, counts))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn update_issue(
        &self,
        id: &str,
        actor_id: &str,
        actor_name: &str,
        status: Option<IssueStatus>,
        severity: Option<IssueSeverity>,
        admin_note: Option<Option<&str>>,
        status_note_body: Option<&str>,
    ) -> ApiResult<Option<(IssueSummary, Option<IssueComment>)>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        struct ExistingIssueRow {
            status: String,
            severity: String,
            admin_note: Option<String>,
            resolved_by: Option<String>,
            merged_into_id: Option<String>,
        }

        let existing = tx
            .query_row(
                "SELECT status, severity, admin_note, resolved_by, merged_into_id FROM issues WHERE id = ?1",
                params![id],
                |r| {
                    Ok(ExistingIssueRow {
                        status: r.get(0)?,
                        severity: r.get(1)?,
                        admin_note: r.get(2)?,
                        resolved_by: r.get(3)?,
                        merged_into_id: r.get(4)?,
                    })
                },
            )
            .optional()?;

        let Some(ExistingIssueRow {
            status: cur_status_str,
            severity: cur_sev_str,
            admin_note: cur_admin_note,
            resolved_by: cur_resolved_by,
            merged_into_id,
        }) = existing
        else {
            return Ok(None);
        };
        if let Some(ref target_id) = merged_into_id {
            return Err(merged_conflict_tx(
                &tx,
                target_id,
                "change status or details",
            )?);
        }

        let cur_status = IssueStatus::parse(&cur_status_str).unwrap_or(IssueStatus::Open);
        let cur_sev = IssueSeverity::parse(&cur_sev_str).unwrap_or(IssueSeverity::Normal);

        let next_status = status.unwrap_or(cur_status);
        let next_sev = severity.unwrap_or(cur_sev);
        let next_admin_note: Option<String> = match admin_note {
            None => cur_admin_note,
            Some(None) => None,
            Some(Some(note)) => {
                let trimmed = note.trim();
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_string())
                }
            }
        };
        let next_resolved_by: Option<String> = if next_status != cur_status {
            match next_status {
                IssueStatus::Resolved | IssueStatus::WontFix => Some(actor_name.to_string()),
                IssueStatus::Open | IssueStatus::Investigating => None,
            }
        } else {
            cur_resolved_by
        };

        let reopened_episode = matches!(cur_status, IssueStatus::Resolved | IssueStatus::WontFix)
            && matches!(next_status, IssueStatus::Open | IssueStatus::Investigating);

        let now = now_iso();
        if reopened_episode {
            tx.execute(
                "UPDATE issues
                 SET status = ?1,
                     severity = ?2,
                     admin_note = ?3,
                     resolved_by = ?4,
                     alert_outage_notified_at = NULL,
                     updated_at = ?5
                 WHERE id = ?6",
                params![
                    next_status.as_str(),
                    next_sev.as_str(),
                    next_admin_note,
                    next_resolved_by,
                    now,
                    id,
                ],
            )?;
        } else {
            tx.execute(
                "UPDATE issues
                 SET status = ?1,
                     severity = ?2,
                     admin_note = ?3,
                     resolved_by = ?4,
                     updated_at = ?5
                 WHERE id = ?6",
                params![
                    next_status.as_str(),
                    next_sev.as_str(),
                    next_admin_note,
                    next_resolved_by,
                    now,
                    id,
                ],
            )?;
        }

        let inserted_comment = if let Some(note_body) =
            status_note_body.map(str::trim).filter(|s| !s.is_empty())
        {
            let comment_id = uuid::Uuid::new_v4().to_string();
            tx.execute(
                    "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                    params![comment_id, id, actor_id, note_body, now],
                )?;
            let comment = tx.query_row(
                "SELECT
                        c.id,
                        c.issue_id,
                        c.body,
                        c.is_status_note,
                        c.created_at,
                        u.id,
                        u.username,
                        u.display_name,
                        u.is_admin,
                        u.primary_image_tag
                     FROM issue_comments c
                     JOIN users u ON u.id = c.user_id
                     WHERE c.id = ?1",
                params![comment_id],
                map_issue_comment_row,
            )?;
            Some(comment)
        } else {
            None
        };

        let issue_sql = format!("{ISSUE_SELECT} WHERE i.id = ?");
        let updated = tx
            .query_row(&issue_sql, params![actor_id, id], map_issue_row)
            .optional()?;

        tx.commit()?;
        Ok(updated.map(|issue| (issue, inserted_comment)))
    }

    pub fn delete_issue(&self, id: &str) -> ApiResult<bool> {
        Ok(self.delete_issue_returning_screenshot(id)?.is_some())
    }

    pub fn delete_issue_returning_screenshot(&self, id: &str) -> ApiResult<Option<Option<String>>> {
        Ok(self
            .delete_issue_with_cleanup(id, None)?
            .map(|r| r.screenshot_path))
    }

    /// Deletes an issue in a single transaction, reopening any merged duplicate sources
    /// (clearing `merged_into_id` and setting status back to `open`), removing watchers
    /// (`issue_votes`), and recording audit log entries atomically.
    pub fn delete_issue_with_cleanup(
        &self,
        id: &str,
        actor: Option<&UserSummary>,
    ) -> ApiResult<Option<DeletedIssueResult>> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let target_row: Option<(Option<String>, String)> = tx
            .query_row(
                "SELECT screenshot_path, summary FROM issues WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let Some((old_path, deleted_summary)) = target_row else {
            return Ok(None);
        };

        let merged_sources: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, summary FROM issues WHERE merged_into_id = ?1 ORDER BY created_at ASC",
            )?;
            let rows = stmt.query_map(params![id], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<Result<Vec<_>, _>>()?
        };

        let now = now_iso();
        let mut reopened_source_ids = Vec::with_capacity(merged_sources.len());
        for (src_id, src_summary) in &merged_sources {
            tx.execute(
                "UPDATE issues
                 SET merged_into_id = NULL,
                     status = 'open',
                     resolved_by = NULL,
                     alert_outage_notified_at = NULL,
                     admin_note = CASE
                         WHEN admin_note LIKE 'Merged duplicate into canonical ticket%' THEN NULL
                         ELSE admin_note
                     END,
                     updated_at = ?1
                 WHERE id = ?2",
                params![now, src_id],
            )?;
            if let Some(u) = actor {
                let note = format!(
                    "Reopened automatically because canonical ticket [{deleted_summary}] was deleted."
                );
                tx.execute(
                    "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
                     VALUES (?1, ?2, ?3, ?4, 1, ?5)",
                    params![uuid::Uuid::new_v4().to_string(), src_id, u.id, note, now],
                )?;
            }
            let reopen_meta = serde_json::json!({ "deleted_canonical_id": id });
            insert_audit_tx(
                &tx,
                actor,
                "issue_unmerged",
                "issue",
                src_id,
                &format!(
                    "Reopened [{src_summary}] after canonical ticket [{deleted_summary}] was deleted"
                ),
                Some(&reopen_meta),
                &now,
            )?;
            reopened_source_ids.push(src_id.clone());
        }

        // Explicitly remove watchers/votes before deleting the issue row.
        tx.execute("DELETE FROM issue_votes WHERE issue_id = ?1", params![id])?;
        tx.execute("DELETE FROM issues WHERE id = ?1", params![id])?;
        cleanup_deleted_issue_refs_tx(&tx, id, &now)?;

        if actor.is_some_and(|u| u.is_admin) {
            let summary = if reopened_source_ids.is_empty() {
                format!("Deleted issue [{deleted_summary}]")
            } else {
                format!(
                    "Deleted issue [{deleted_summary}] (reopened {} merged duplicate(s))",
                    reopened_source_ids.len()
                )
            };
            let meta = if reopened_source_ids.is_empty() {
                None
            } else {
                Some(serde_json::json!({ "reopened_source_ids": reopened_source_ids }))
            };
            insert_audit_tx(
                &tx,
                actor,
                "issue_deleted",
                "issue",
                id,
                &summary,
                meta.as_ref(),
                &now,
            )?;
        }

        tx.commit()?;
        Ok(Some(DeletedIssueResult {
            screenshot_path: old_path,
            reopened_source_ids,
        }))
    }

    pub fn toggle_issue_vote(&self, issue_id: &str, user_id: &str) -> ApiResult<VoteResponse> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let exists: bool = tx
            .query_row(
                "SELECT 1 FROM issues WHERE id = ?1",
                params![issue_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !exists {
            return Err(ApiError::NotFound("Issue not found".into()));
        }

        let already_voted: bool = tx
            .query_row(
                "SELECT 1 FROM issue_votes WHERE issue_id = ?1 AND user_id = ?2",
                params![issue_id, user_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);

        let viewer_voted = if already_voted {
            tx.execute(
                "DELETE FROM issue_votes WHERE issue_id = ?1 AND user_id = ?2",
                params![issue_id, user_id],
            )?;
            false
        } else {
            let now = now_iso();
            tx.execute(
                "INSERT INTO issue_votes (issue_id, user_id, created_at) VALUES (?1, ?2, ?3)",
                params![issue_id, user_id, now],
            )?;
            true
        };

        let vote_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM issue_votes WHERE issue_id = ?1",
            params![issue_id],
            |r| r.get(0),
        )?;

        tx.commit()?;

        Ok(VoteResponse {
            issue_id: issue_id.to_string(),
            vote_count,
            viewer_voted,
        })
    }

    pub fn list_issue_comments(&self, issue_id: &str) -> ApiResult<Vec<IssueComment>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT
                c.id,
                c.issue_id,
                c.body,
                c.is_status_note,
                c.created_at,
                u.id,
                u.username,
                u.display_name,
                u.is_admin,
                u.primary_image_tag
             FROM issue_comments c
             JOIN users u ON u.id = c.user_id
             WHERE c.issue_id = ?1
             ORDER BY c.created_at ASC, c.rowid ASC
             LIMIT 500",
        )?;

        let rows = stmt
            .query_map(params![issue_id], map_issue_comment_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn insert_issue_comment(
        &self,
        issue_id: &str,
        user_id: &str,
        body: &str,
        is_status_note: bool,
    ) -> ApiResult<IssueComment> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let row: Option<Option<String>> = tx
            .query_row(
                "SELECT merged_into_id FROM issues WHERE id = ?1",
                params![issue_id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(merged_into_id) = row else {
            return Err(ApiError::NotFound("Issue not found".into()));
        };
        if !is_status_note {
            if let Some(ref target_id) = merged_into_id {
                return Err(merged_conflict_tx(&tx, target_id, "comment")?);
            }
        }

        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        tx.execute(
            "INSERT INTO issue_comments (id, issue_id, user_id, body, is_status_note, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                issue_id,
                user_id,
                body,
                bool_to_i64(is_status_note),
                now
            ],
        )?;
        tx.execute(
            "UPDATE issues SET updated_at = ?1 WHERE id = ?2",
            params![now, issue_id],
        )?;

        let comment = tx.query_row(
            "SELECT
                c.id,
                c.issue_id,
                c.body,
                c.is_status_note,
                c.created_at,
                u.id,
                u.username,
                u.display_name,
                u.is_admin,
                u.primary_image_tag
             FROM issue_comments c
             JOIN users u ON u.id = c.user_id
             WHERE c.id = ?1",
            params![id],
            map_issue_comment_row,
        )?;

        tx.commit()?;
        Ok(comment)
    }

    pub fn issue_watcher_ids(&self, issue_id: &str) -> ApiResult<Vec<String>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT reporter_id FROM issues
              WHERE id = ?1 AND reporter_id NOT IN ('system-mchub-bot', 'system-former-member')
             UNION
             SELECT user_id FROM issue_votes
              WHERE issue_id = ?1 AND user_id NOT IN ('system-mchub-bot', 'system-former-member')",
        )?;
        let rows = stmt
            .query_map(params![issue_id], |r| r.get(0))?
            .collect::<Result<Vec<String>, _>>()?;
        Ok(rows)
    }

    // ---- Announcements ----

    pub fn list_active_announcements(&self, viewer_id: &str) -> ApiResult<Vec<Announcement>> {
        let conn = self.conn()?;
        let now = now_iso();
        let mut stmt = conn.prepare(
            "SELECT
                a.id,
                a.title,
                a.body,
                a.tone,
                a.active,
                a.expires_at,
                a.created_at,
                u.id,
                u.username,
                u.display_name,
                u.is_admin,
                u.primary_image_tag,
                EXISTS(
                    SELECT 1 FROM announcement_dismissals d
                    WHERE d.announcement_id = a.id AND d.user_id = ?1
                ) AS dismissed
             FROM announcements a
             JOIN users u ON u.id = a.author_id
             WHERE a.active = 1
               AND (a.expires_at IS NULL OR a.expires_at > ?2)
             ORDER BY a.created_at DESC, a.rowid DESC",
        )?;
        let rows = stmt
            .query_map(params![viewer_id, now], map_announcement_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn create_announcement(
        &self,
        author_id: &str,
        title: &str,
        body: &str,
        tone: AnnouncementTone,
        expires_at: Option<&str>,
    ) -> ApiResult<Announcement> {
        let conn = self.conn()?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        conn.execute(
            "INSERT INTO announcements (id, title, body, tone, author_id, active, expires_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7)",
            params![id, title, body, tone.as_str(), author_id, expires_at, now],
        )?;
        conn.query_row(
            "SELECT
                a.id,
                a.title,
                a.body,
                a.tone,
                a.active,
                a.expires_at,
                a.created_at,
                u.id,
                u.username,
                u.display_name,
                u.is_admin,
                u.primary_image_tag,
                0 AS dismissed
             FROM announcements a
             JOIN users u ON u.id = a.author_id
             WHERE a.id = ?1",
            params![id],
            map_announcement_row,
        )
        .map_err(ApiError::from)
    }

    pub fn deactivate_announcement(&self, id: &str) -> ApiResult<bool> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "UPDATE announcements SET active = 0 WHERE id = ?1 AND active = 1",
            params![id],
        )?;
        Ok(changed > 0)
    }

    pub fn dismiss_announcement(&self, id: &str, user_id: &str) -> ApiResult<bool> {
        let conn = self.conn()?;
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM announcements WHERE id = ?1",
                params![id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !exists {
            return Ok(false);
        }
        let now = now_iso();
        conn.execute(
            "INSERT OR IGNORE INTO announcement_dismissals (announcement_id, user_id, dismissed_at)
             VALUES (?1, ?2, ?3)",
            params![id, user_id, now],
        )?;
        Ok(true)
    }

    // ---- Notifications ----

    pub fn create_notification(
        &self,
        user_id: &str,
        kind: NotificationKind,
        title: &str,
        body: &str,
        link_path: &str,
        actor_id: Option<&str>,
    ) -> ApiResult<NotificationItem> {
        let conn = self.conn()?;
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        conn.execute(
            "INSERT INTO notifications (id, user_id, kind, title, body, link_path, actor_id, read_at, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
            params![id, user_id, kind.as_str(), title, body, link_path, actor_id, now],
        )?;
        conn.query_row(
            "SELECT
                n.id,
                n.kind,
                n.title,
                n.body,
                n.link_path,
                n.read_at,
                n.created_at,
                a.id,
                a.username,
                a.display_name,
                a.is_admin,
                a.primary_image_tag
             FROM notifications n
             LEFT JOIN users a ON a.id = n.actor_id
             WHERE n.id = ?1",
            params![id],
            map_notification_row,
        )
        .map_err(ApiError::from)
    }

    pub fn list_notifications(
        &self,
        user_id: &str,
        limit: i64,
    ) -> ApiResult<(Vec<NotificationItem>, i64)> {
        let conn = self.conn()?;
        let eff_limit = limit.clamp(1, 100);
        let mut stmt = conn.prepare(
            "SELECT
                n.id,
                n.kind,
                n.title,
                n.body,
                n.link_path,
                n.read_at,
                n.created_at,
                a.id,
                a.username,
                a.display_name,
                a.is_admin,
                a.primary_image_tag
             FROM notifications n
             LEFT JOIN users a ON a.id = n.actor_id
             WHERE n.user_id = ?1
             ORDER BY n.created_at DESC, n.rowid DESC
             LIMIT ?2",
        )?;
        let rows = stmt
            .query_map(params![user_id, eff_limit], map_notification_row)?
            .collect::<Result<Vec<_>, _>>()?;
        let unread_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM notifications WHERE user_id = ?1 AND read_at IS NULL",
            params![user_id],
            |r| r.get(0),
        )?;
        Ok((rows, unread_count))
    }

    pub fn unread_notifications_count(&self, user_id: &str) -> ApiResult<i64> {
        let conn = self.conn()?;
        conn.query_row(
            "SELECT COUNT(*) FROM notifications WHERE user_id = ?1 AND read_at IS NULL",
            params![user_id],
            |r| r.get(0),
        )
        .map_err(ApiError::from)
    }

    pub fn mark_notification_read(
        &self,
        user_id: &str,
        notification_id: &str,
    ) -> ApiResult<(bool, i64)> {
        let conn = self.conn()?;
        let exists: bool = conn
            .query_row(
                "SELECT 1 FROM notifications WHERE id = ?1 AND user_id = ?2",
                params![notification_id, user_id],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !exists {
            return Ok((false, 0));
        }
        let now = now_iso();
        conn.execute(
            "UPDATE notifications SET read_at = COALESCE(read_at, ?1) WHERE id = ?2 AND user_id = ?3",
            params![now, notification_id, user_id],
        )?;
        let unread_count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM notifications WHERE user_id = ?1 AND read_at IS NULL",
            params![user_id],
            |r| r.get(0),
        )?;
        Ok((true, unread_count))
    }

    pub fn mark_all_notifications_read(&self, user_id: &str) -> ApiResult<usize> {
        let conn = self.conn()?;
        let now = now_iso();
        let changed = conn.execute(
            "UPDATE notifications SET read_at = ?1 WHERE user_id = ?2 AND read_at IS NULL",
            params![now, user_id],
        )?;
        Ok(changed)
    }

    pub fn get_notification_prefs(
        &self,
        user_id: &str,
    ) -> ApiResult<(NotificationPrefs, Option<String>)> {
        let conn = self.conn()?;
        let mut prefs = NotificationPrefs::default();
        let mut latest_updated: Option<String> = None;
        let mut stmt = conn.prepare(
            "SELECT kind, in_app, updated_at
             FROM user_notification_prefs
             WHERE user_id = ?1",
        )?;
        let rows = stmt.query_map(params![user_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)? != 0,
                row.get::<_, String>(2)?,
            ))
        })?;
        for row in rows {
            let (kind_raw, enabled, updated_at) = row?;
            if let Some(kind) = NotificationKind::parse(&kind_raw) {
                prefs.set_kind(kind, enabled);
            }
            if latest_updated
                .as_deref()
                .is_none_or(|cur| updated_at.as_str() > cur)
            {
                latest_updated = Some(updated_at);
            }
        }
        Ok((prefs, latest_updated))
    }

    pub fn is_notification_kind_enabled(
        &self,
        user_id: &str,
        kind: NotificationKind,
    ) -> ApiResult<bool> {
        if user_id == SYSTEM_BOT_USER_ID || user_id == FORMER_MEMBER_USER_ID {
            return Ok(false);
        }
        if kind == NotificationKind::Moderation {
            // Moderation outcomes are always delivered (no user-facing toggle).
            return Ok(true);
        }
        let conn = self.conn()?;
        let enabled = conn
            .query_row(
                "SELECT in_app FROM user_notification_prefs WHERE user_id = ?1 AND kind = ?2",
                params![user_id, kind.as_str()],
                |r| Ok(r.get::<_, i64>(0)? != 0),
            )
            .optional()?
            .unwrap_or(true);
        Ok(enabled)
    }

    pub fn update_notification_prefs(
        &self,
        user_id: &str,
        req: &UpdateNotificationPrefsRequest,
    ) -> ApiResult<(NotificationPrefs, String)> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_iso();

        let updates = [
            (NotificationKind::Mention, req.mention),
            (NotificationKind::ThreadReply, req.thread_reply),
            (NotificationKind::IssueStatus, req.issue_status),
            (NotificationKind::IssueComment, req.issue_comment),
            (NotificationKind::SeerrAvailable, req.seerr_available),
        ];

        for (kind, maybe_enabled) in updates {
            if let Some(enabled) = maybe_enabled {
                tx.execute(
                    "INSERT INTO user_notification_prefs (user_id, kind, in_app, updated_at)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(user_id, kind) DO UPDATE SET
                        in_app = excluded.in_app,
                        updated_at = excluded.updated_at",
                    params![user_id, kind.as_str(), bool_to_i64(enabled), now],
                )?;
            }
        }

        let mut prefs = NotificationPrefs::default();
        {
            let mut stmt =
                tx.prepare("SELECT kind, in_app FROM user_notification_prefs WHERE user_id = ?1")?;
            let rows = stmt.query_map(params![user_id], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)? != 0))
            })?;
            for row in rows {
                let (kind_raw, enabled) = row?;
                if let Some(kind) = NotificationKind::parse(&kind_raw) {
                    prefs.set_kind(kind, enabled);
                }
            }
        }

        tx.commit()?;
        Ok((prefs, now))
    }

    // ---- Web Push Subscriptions ----

    pub fn count_web_push_subscriptions(&self, user_id: &str) -> ApiResult<usize> {
        let conn = self.conn()?;
        Ok(count_web_push_subscriptions_on(&conn, user_id)?)
    }

    pub fn list_web_push_subscriptions(
        &self,
        user_id: &str,
    ) -> ApiResult<Vec<StoredWebPushSubscription>> {
        let conn = self.conn()?;
        let now = now_iso();
        let mut stmt = conn.prepare(
            "SELECT id, user_id, endpoint_hash, endpoint_enc, p256dh_enc, auth_enc,
                    user_agent, created_at, last_used_at
             FROM web_push_subscriptions
             WHERE user_id = ?1
               AND NOT EXISTS (
                   SELECT 1 FROM user_bans b
                   WHERE b.user_id = web_push_subscriptions.user_id
                     AND (
                         b.banned_until IS NULL
                         OR COALESCE(
                             unixepoch(b.banned_until, 'subsec') > unixepoch('now', 'subsec'),
                             b.banned_until > ?2
                         )
                     )
               )
             ORDER BY created_at DESC, rowid DESC
             LIMIT 20",
        )?;
        let rows = stmt
            .query_map(params![user_id, now], |row| {
                Ok(StoredWebPushSubscription {
                    id: row.get(0)?,
                    user_id: row.get(1)?,
                    endpoint_hash: row.get(2)?,
                    endpoint_enc: row.get(3)?,
                    p256dh_enc: row.get(4)?,
                    auth_enc: row.get(5)?,
                    user_agent: row.get(6)?,
                    created_at: row.get(7)?,
                    last_used_at: row.get(8)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_web_push_subscription(
        &self,
        user_id: &str,
        endpoint_hash: &str,
        endpoint_enc: &[u8],
        p256dh_enc: &[u8],
        auth_enc: &[u8],
        user_agent: Option<&str>,
    ) -> ApiResult<usize> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let active_ban_until: Option<Option<String>> = tx
            .query_row(
                "SELECT banned_until FROM user_bans WHERE user_id = ?1",
                params![user_id],
                |row| row.get(0),
            )
            .optional()?;
        if active_ban_until.is_some_and(|until| !until.as_deref().is_some_and(is_expired)) {
            return Err(ApiError::Forbidden("Account is suspended.".into()));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        tx.execute(
            "INSERT INTO web_push_subscriptions (
                 id, user_id, endpoint_hash, endpoint_enc, p256dh_enc, auth_enc,
                 user_agent, created_at, last_used_at
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)
             ON CONFLICT(endpoint_hash) DO UPDATE SET
                 user_id = excluded.user_id,
                 endpoint_enc = excluded.endpoint_enc,
                 p256dh_enc = excluded.p256dh_enc,
                 auth_enc = excluded.auth_enc,
                 user_agent = excluded.user_agent,
                 last_used_at = excluded.last_used_at",
            params![
                id,
                user_id,
                endpoint_hash,
                endpoint_enc,
                p256dh_enc,
                auth_enc,
                user_agent,
                now,
            ],
        )?;
        tx.execute(
            "DELETE FROM web_push_subscriptions
             WHERE id IN (
                 SELECT id FROM web_push_subscriptions
                 WHERE user_id = ?1
                 ORDER BY COALESCE(last_used_at, created_at) DESC, rowid DESC
                 LIMIT -1 OFFSET ?2
             )",
            params![user_id, MAX_WEB_PUSH_SUBSCRIPTIONS_PER_USER as i64],
        )?;
        let count = count_web_push_subscriptions_on(&tx, user_id)?;
        tx.commit()?;
        Ok(count)
    }

    pub fn delete_web_push_subscription_for_user(
        &self,
        user_id: &str,
        endpoint_hash: &str,
    ) -> ApiResult<usize> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM web_push_subscriptions WHERE user_id = ?1 AND endpoint_hash = ?2",
            params![user_id, endpoint_hash],
        )?;
        let remaining = count_web_push_subscriptions_on(&tx, user_id)?;
        tx.commit()?;
        Ok(remaining)
    }

    pub fn delete_web_push_subscription_by_id(&self, id: &str) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM web_push_subscriptions WHERE id = ?1",
            params![id],
        )?;
        Ok(())
    }

    pub fn delete_all_web_push_subscriptions_for_user(&self, user_id: &str) -> ApiResult<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM web_push_subscriptions WHERE user_id = ?1",
            params![user_id],
        )?;
        Ok(())
    }

    // ---- Retention Pruning ----

    fn delete_in_batches(&self, sql: &str, cutoff: &str) -> ApiResult<usize> {
        let mut total = 0usize;
        for _ in 0..RETENTION_MAX_BATCHES_PER_TABLE {
            let conn = self.conn()?;
            let deleted = conn.execute(sql, params![cutoff, RETENTION_BATCH_SIZE])?;
            total += deleted;
            if (deleted as i64) < RETENTION_BATCH_SIZE {
                break;
            }
        }
        Ok(total)
    }

    pub fn prune_retention(&self, policy: &RetentionPolicy) -> ApiResult<RetentionPruneSummary> {
        let now = Utc::now();
        let read_notif_cutoff = (now - Duration::days(policy.notif_read_days.max(1)))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let unread_notif_cutoff = (now - Duration::days(policy.notif_unread_days.max(1)))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let audit_cutoff = (now - Duration::days(policy.audit_days.max(1)))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let draft_cutoff = (now - Duration::days(policy.draft_days.max(1)))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let device_cutoff = (now - Duration::days(policy.device_days.max(1)))
            .to_rfc3339_opts(SecondsFormat::Millis, true);

        let read_notifications = self.delete_in_batches(
            "DELETE FROM notifications WHERE rowid IN (
                SELECT rowid FROM notifications
                 WHERE read_at IS NOT NULL AND created_at < ?1
                 LIMIT ?2
             )",
            &read_notif_cutoff,
        )?;

        let unread_notifications = self.delete_in_batches(
            "DELETE FROM notifications WHERE rowid IN (
                SELECT rowid FROM notifications
                 WHERE read_at IS NULL AND created_at < ?1
                 LIMIT ?2
             )",
            &unread_notif_cutoff,
        )?;

        let audit_entries = self.delete_in_batches(
            "DELETE FROM admin_audit_log WHERE rowid IN (
                SELECT rowid FROM admin_audit_log
                 WHERE created_at < ?1
                 LIMIT ?2
             )",
            &audit_cutoff,
        )?;

        let drafts = self.delete_in_batches(
            "DELETE FROM user_drafts WHERE rowid IN (
                SELECT rowid FROM user_drafts
                 WHERE updated_at < ?1
                 LIMIT ?2
             )",
            &draft_cutoff,
        )?;

        let devices = self.delete_in_batches(
            "DELETE FROM user_devices WHERE rowid IN (
                SELECT rowid FROM user_devices
                 WHERE last_seen_at < ?1
                 LIMIT ?2
             )",
            &device_cutoff,
        )?;

        Ok(RetentionPruneSummary {
            read_notifications,
            unread_notifications,
            audit_entries,
            drafts,
            devices,
        })
    }

    // ---- Account Data Export & Deletion ----

    pub fn export_user_data(
        &self,
        user_id: &str,
        current_session_hash: &str,
    ) -> ApiResult<Option<AccountExport>> {
        let profile = {
            let conn = self.conn()?;
            conn.query_row(
                "SELECT id, username, display_name, is_admin, created_at, updated_at
                 FROM users
                 WHERE id = ?1",
                params![user_id],
                |row| {
                    Ok(AccountExportProfile {
                        id: row.get(0)?,
                        username: row.get(1)?,
                        display_name: row.get(2)?,
                        is_admin: row.get::<_, i64>(3)? != 0,
                        created_at: row.get(4)?,
                        updated_at: row.get(5)?,
                    })
                },
            )
            .optional()?
        };

        let Some(profile) = profile else {
            return Ok(None);
        };

        // Sessions (sanitized identically to GET /api/hub/auth/sessions: no raw tokens, hashes, or encrypted blobs)
        let session_rows = self.list_user_sessions(user_id)?;
        let mut sessions: Vec<AuthSessionInfo> = session_rows
            .into_iter()
            .map(|row| AuthSessionInfo {
                id: crate::crypto::Crypto::session_public_id(&row.token_hash),
                created_at: row.created_at,
                last_seen_at: row.last_seen_at,
                expires_at: row.expires_at,
                device_label: crate::auth::derive_device_label(row.user_agent.as_deref()),
                ip_prefix: row.ip_prefix,
                is_current: row.token_hash == current_session_hash,
            })
            .collect();
        sessions.sort_by(|a, b| {
            b.is_current
                .cmp(&a.is_current)
                .then_with(|| b.last_seen_at.cmp(&a.last_seen_at))
                .then_with(|| b.created_at.cmp(&a.created_at))
        });

        let devices = self.list_user_devices(user_id)?;
        let workspace_state = self.get_workspace_state(user_id)?;
        let drafts = self.list_user_drafts(user_id)?;
        let (notification_prefs, _) = self.get_notification_prefs(user_id)?;

        let conn = self.conn()?;

        // User's chat messages
        let chat_messages = {
            let mut stmt = conn.prepare(
                "SELECT id, channel_slug, parent_id, thread_title, body, media_ref_json, pinned, created_at, edited_at
                 FROM chat_messages
                 WHERE user_id = ?1
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let rows = stmt
                .query_map(params![user_id], |row| {
                    let media_raw: Option<String> = row.get(5)?;
                    let media_ref = media_raw
                        .as_deref()
                        .and_then(|s| serde_json::from_str::<MediaRef>(s).ok());
                    Ok(AccountExportChatMessage {
                        id: row.get(0)?,
                        channel_slug: row.get(1)?,
                        parent_id: row.get(2)?,
                        thread_title: row.get(3)?,
                        body: row.get(4)?,
                        media_ref,
                        pinned: row.get::<_, i64>(6)? != 0,
                        created_at: row.get(7)?,
                        edited_at: row.get(8)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        // User's chat reactions
        let chat_reactions = {
            let mut stmt = conn.prepare(
                "SELECT message_id, reaction, created_at
                 FROM chat_reactions
                 WHERE user_id = ?1
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt
                .query_map(params![user_id], |row| {
                    Ok(AccountExportReaction {
                        message_id: row.get(0)?,
                        reaction: row.get(1)?,
                        created_at: row.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        // Problems reported by user
        let reported_issues = {
            let mut stmt = conn.prepare(
                "SELECT id, platform, platform_details, media_kind, media_item_id, media_title,
                        media_detail, symptom, summary, description, severity, status, admin_note,
                        resolved_by, merged_into_id, (screenshot_path IS NOT NULL) AS has_screenshot,
                        created_at, updated_at
                 FROM issues
                 WHERE reporter_id = ?1
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let rows = stmt
                .query_map(params![user_id], |row| {
                    let platform_raw: String = row.get(1)?;
                    let media_kind_raw: String = row.get(3)?;
                    let severity_raw: String = row.get(10)?;
                    let status_raw: String = row.get(11)?;
                    Ok(AccountExportIssue {
                        id: row.get(0)?,
                        platform: Platform::parse(&platform_raw).unwrap_or(Platform::Other),
                        platform_details: row.get(2)?,
                        media_kind: MediaKind::parse(&media_kind_raw).unwrap_or(MediaKind::General),
                        media_item_id: row.get(4)?,
                        media_title: row.get(5)?,
                        media_detail: row.get(6)?,
                        symptom: row.get(7)?,
                        summary: row.get(8)?,
                        description: row.get(9)?,
                        severity: IssueSeverity::parse(&severity_raw)
                            .unwrap_or(IssueSeverity::Normal),
                        status: IssueStatus::parse(&status_raw).unwrap_or(IssueStatus::Open),
                        admin_note: row.get(12)?,
                        resolved_by: row.get(13)?,
                        merged_into_id: row.get(14)?,
                        has_screenshot: row.get::<_, i64>(15)? != 0,
                        created_at: row.get(16)?,
                        updated_at: row.get(17)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        // User's issue comments
        let issue_comments = {
            let mut stmt = conn.prepare(
                "SELECT id, issue_id, body, is_status_note, created_at
                 FROM issue_comments
                 WHERE user_id = ?1
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let rows = stmt
                .query_map(params![user_id], |row| {
                    Ok(AccountExportIssueComment {
                        id: row.get(0)?,
                        issue_id: row.get(1)?,
                        body: row.get(2)?,
                        is_status_note: row.get::<_, i64>(3)? != 0,
                        created_at: row.get(4)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        // User's issue votes
        let issue_votes = {
            let mut stmt = conn.prepare(
                "SELECT issue_id, created_at
                 FROM issue_votes
                 WHERE user_id = ?1
                 ORDER BY created_at ASC",
            )?;
            let rows = stmt
                .query_map(params![user_id], |row| {
                    Ok(AccountExportIssueVote {
                        issue_id: row.get(0)?,
                        created_at: row.get(1)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        // User's notifications (up to 10,000)
        let notifications = {
            let mut stmt = conn.prepare(
                "SELECT
                    n.id, n.kind, n.title, n.body, n.link_path, n.read_at, n.created_at,
                    a.id, a.username, a.display_name, a.is_admin, a.primary_image_tag
                 FROM notifications n
                 LEFT JOIN users a ON a.id = n.actor_id
                 WHERE n.user_id = ?1
                 ORDER BY n.created_at DESC, n.rowid DESC
                 LIMIT 10000",
            )?;
            let rows = stmt
                .query_map(params![user_id], map_notification_row)?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        Ok(Some(AccountExport {
            schema_version: 1,
            exported_at: now_iso(),
            profile,
            sessions,
            devices,
            workspace_state,
            drafts,
            chat_messages,
            chat_reactions,
            reported_issues,
            issue_comments,
            issue_votes,
            notifications,
            notification_prefs,
        }))
    }

    pub fn delete_user_mchub_data(&self, user_id: &str) -> ApiResult<DeletedUserData> {
        if user_id == SYSTEM_BOT_USER_ID || user_id == FORMER_MEMBER_USER_ID {
            return Err(ApiError::BadRequest(
                "System accounts cannot be deleted.".into(),
            ));
        }

        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_iso();

        let user_names: Option<(String, String)> = tx
            .query_row(
                "SELECT username, display_name FROM users WHERE id = ?1",
                params![user_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((username, display_name)) = user_names else {
            return Err(ApiError::NotFound("Account not found.".into()));
        };

        // Capture sessions so caller can invalidate caches, close WS sockets, and notify Jellyfin.
        let sessions = {
            let mut stmt = tx.prepare(
                "SELECT token_hash, jf_token_enc, jf_device_id, seerr_cookies_enc, created_at,
                        COALESCE(last_seen_at, created_at) AS last_seen_at,
                        expires_at, user_agent, ip_prefix
                 FROM sessions
                 WHERE user_id = ?1",
            )?;
            let rows = stmt
                .query_map(params![user_id], |row| {
                    Ok(UserSessionRow {
                        token_hash: row.get(0)?,
                        jf_token_enc: row.get(1)?,
                        jf_device_id: row.get(2)?,
                        seerr_cookies_enc: row.get(3)?,
                        created_at: row.get(4)?,
                        last_seen_at: row.get(5)?,
                        expires_at: row.get(6)?,
                        user_agent: row.get(7)?,
                        ip_prefix: row.get(8)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        // Ensure tombstone user exists before reassigning authored content.
        tx.execute(
            "INSERT OR IGNORE INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES (?1, 'former-member', ?2, 0, NULL, ?3, ?3)",
            params![FORMER_MEMBER_USER_ID, FORMER_MEMBER_DISPLAY_NAME, now],
        )?;

        // Anonymize chat messages: author -> Former member, body -> tombstone, strip media tags & thread titles.
        let anonymized_chat_count = tx.execute(
            "UPDATE chat_messages
             SET user_id = ?1,
                 body = ?2,
                 media_ref_json = NULL,
                 thread_title = NULL,
                 edited_at = NULL
             WHERE user_id = ?3",
            params![FORMER_MEMBER_USER_ID, MESSAGE_REMOVED_BODY, user_id],
        )?;

        // Anonymize issue comments: author -> Former member, body -> tombstone.
        let anonymized_comment_count = tx.execute(
            "UPDATE issue_comments
             SET user_id = ?1,
                 body = ?2
             WHERE user_id = ?3",
            params![FORMER_MEMBER_USER_ID, MESSAGE_REMOVED_BODY, user_id],
        )?;

        // Keep reported issues for the household, but anonymize the reporter (and resolved_by if it named this user).
        let anonymized_reported_issues = tx.execute(
            "UPDATE issues
             SET reporter_id = ?1,
                 playback_snapshot_json = NULL
             WHERE reporter_id = ?2",
            params![FORMER_MEMBER_USER_ID, user_id],
        )?;
        let resolved_issue_ids: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT id FROM issues WHERE resolved_by = ?1 OR resolved_by = ?2")?;
            let rows = stmt
                .query_map(params![display_name, username], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        let anonymized_resolved_issues = if resolved_issue_ids.is_empty() {
            0
        } else {
            tx.execute(
                "UPDATE issues
                 SET resolved_by = ?1
                 WHERE resolved_by = ?2 OR resolved_by = ?3",
                params![FORMER_MEMBER_DISPLAY_NAME, display_name, username],
            )?
        };
        let anonymized_issue_count = anonymized_reported_issues + anonymized_resolved_issues;

        // Preserve household announcements and satisfy user_mutes.muted_by FK before removing user row.
        tx.execute(
            "UPDATE announcements SET author_id = ?1 WHERE author_id = ?2",
            params![FORMER_MEMBER_USER_ID, user_id],
        )?;
        tx.execute(
            "UPDATE user_mutes SET muted_by = ?1 WHERE muted_by = ?2",
            params![FORMER_MEMBER_USER_ID, user_id],
        )?;

        // Delete personal records.
        tx.execute("DELETE FROM sessions WHERE user_id = ?1", params![user_id])?;
        tx.execute(
            "DELETE FROM user_drafts WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM user_draft_revisions WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM user_workspace_state WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM user_devices WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM notifications WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "UPDATE notifications SET actor_id = NULL WHERE actor_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM user_notification_prefs WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM web_push_subscriptions WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM seerr_user_links WHERE mchub_user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM chat_reactions WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM channel_read_state WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM issue_votes WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM announcement_dismissals WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM user_mutes WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM music_skips WHERE user_id = ?1",
            params![user_id],
        )?;

        // Remove the McHub profile row itself so signing in again starts fresh.
        tx.execute("DELETE FROM users WHERE id = ?1", params![user_id])?;

        // Record a privacy-preserving audit entry containing no personal content.
        let audit_id = uuid::Uuid::new_v4().to_string();
        tx.execute(
            "INSERT INTO admin_audit_log
                (id, actor_id, actor_name, action, target_type, target_id, summary, metadata_json, created_at)
             VALUES (?1, NULL, ?2, 'account_data_deleted', 'account', 'redacted', 'A member deleted their McHub data.', NULL, ?3)",
            params![audit_id, FORMER_MEMBER_DISPLAY_NAME, now],
        )?;

        let former_member = build_user_summary(
            FORMER_MEMBER_USER_ID.to_string(),
            "former-member".to_string(),
            FORMER_MEMBER_DISPLAY_NAME.to_string(),
            false,
            None,
        );

        tx.commit()?;
        self.auth_cache.invalidate_user(user_id);
        Ok(DeletedUserData {
            sessions,
            anonymized_chat_count,
            anonymized_comment_count,
            anonymized_issue_count,
            resolved_issue_ids,
            former_member,
        })
    }

    // ---- Mutes, Audit Log, Usage Insights & Backups ----

    pub fn get_active_mute(&self, user_id: &str) -> ApiResult<Option<UserMute>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                "SELECT
                    u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag,
                    m.muted_until, m.reason,
                    mb.id, mb.username, mb.display_name, mb.is_admin, mb.primary_image_tag,
                    m.created_at
                 FROM user_mutes m
                 JOIN users u ON u.id = m.user_id
                 JOIN users mb ON mb.id = m.muted_by
                 WHERE m.user_id = ?1",
                params![user_id],
                map_user_mute_row,
            )
            .optional()?;
        if let Some(ref mute) = row {
            if is_expired(&mute.muted_until) {
                let _ = conn.execute(
                    "DELETE FROM user_mutes WHERE user_id = ?1",
                    params![user_id],
                );
                return Ok(None);
            }
        }
        Ok(row)
    }

    pub fn list_active_mutes(&self) -> ApiResult<Vec<UserMute>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT
                u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag,
                m.muted_until, m.reason,
                mb.id, mb.username, mb.display_name, mb.is_admin, mb.primary_image_tag,
                m.created_at
             FROM user_mutes m
             JOIN users u ON u.id = m.user_id
             JOIN users mb ON mb.id = m.muted_by
             ORDER BY m.created_at DESC",
        )?;
        let rows = stmt
            .query_map([], map_user_mute_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter(|m| !is_expired(&m.muted_until))
            .collect())
    }

    pub fn upsert_user_mute(
        &self,
        user_id: &str,
        muted_until: &str,
        reason: Option<&str>,
        muted_by: &str,
    ) -> ApiResult<UserMute> {
        let conn = self.conn()?;
        let now = now_iso();
        let clean_reason = reason.map(str::trim).filter(|s| !s.is_empty());
        conn.execute(
            "INSERT INTO user_mutes (user_id, muted_until, reason, muted_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(user_id) DO UPDATE SET
                muted_until = excluded.muted_until,
                reason = excluded.reason,
                muted_by = excluded.muted_by,
                created_at = excluded.created_at",
            params![user_id, muted_until, clean_reason, muted_by, now],
        )?;
        drop(conn);
        self.get_active_mute(user_id)?
            .ok_or_else(|| ApiError::Internal("Inserted mute could not be loaded".into()))
    }

    pub fn delete_user_mute(&self, user_id: &str) -> ApiResult<bool> {
        let conn = self.conn()?;
        let changed = conn.execute(
            "DELETE FROM user_mutes WHERE user_id = ?1",
            params![user_id],
        )?;
        Ok(changed > 0)
    }

    pub fn prune_expired_mutes(&self) -> ApiResult<usize> {
        let conn = self.conn()?;
        let now = now_iso();
        let changed = conn.execute(
            "DELETE FROM user_mutes WHERE muted_until <= ?1",
            params![now],
        )?;
        Ok(changed)
    }

    // ---- Message Reports & Account Suspensions (Bans) ----

    #[allow(clippy::too_many_arguments)]
    pub fn create_message_report(
        &self,
        message_id: &str,
        channel_slug: &str,
        author_id: &str,
        message_excerpt: &str,
        reporter_id: &str,
        reason: ReportReason,
        note: Option<&str>,
    ) -> ApiResult<MessageReportResponse> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let existing: Option<(String, String, Option<String>, String)> = tx
            .query_row(
                "SELECT id, reason, note, created_at
                 FROM message_reports
                 WHERE message_id = ?1 AND reporter_id = ?2 AND status = 'open'",
                params![message_id, reporter_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;

        if let Some((id, existing_reason, existing_note, created_at)) = existing {
            return Ok(MessageReportResponse {
                id,
                message_id: message_id.to_string(),
                reason: ReportReason::parse(&existing_reason).unwrap_or(reason),
                note: existing_note,
                status: ReportStatus::Open,
                created_at,
                already_reported: true,
            });
        }

        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        let clean_note = note.map(str::trim).filter(|s| !s.is_empty());
        tx.execute(
            "INSERT INTO message_reports
                (id, message_id, channel_slug, author_id, message_excerpt, reporter_id, reason, note, status, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'open', ?9)",
            params![
                id,
                message_id,
                channel_slug,
                author_id,
                message_excerpt,
                reporter_id,
                reason.as_str(),
                clean_note,
                now,
            ],
        )?;
        tx.commit()?;

        Ok(MessageReportResponse {
            id,
            message_id: message_id.to_string(),
            reason,
            note: clean_note.map(str::to_string),
            status: ReportStatus::Open,
            created_at: now,
            already_reported: false,
        })
    }

    pub fn count_open_report_targets(&self) -> ApiResult<i64> {
        let conn = self.conn()?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(DISTINCT message_id) FROM message_reports WHERE status = 'open'",
            [],
            |r| r.get(0),
        )?;
        Ok(count)
    }

    pub fn list_admin_reports(
        &self,
        status: ReportStatus,
        limit: i64,
    ) -> ApiResult<Vec<AdminMessageReport>> {
        let conn = self.conn()?;
        let order_clause = match status {
            ReportStatus::Open => "r.created_at DESC",
            ReportStatus::Resolved => {
                "COALESCE(r.resolved_at, r.created_at) DESC, r.created_at DESC"
            }
        };
        let sql = format!(
            "SELECT
                r.id,
                r.message_id,
                r.channel_slug,
                r.message_excerpt,
                (m.id IS NULL) AS message_deleted,
                au.id, au.username, au.display_name, au.is_admin, au.primary_image_tag,
                r.reason,
                r.note,
                r.status,
                r.resolution_action,
                ru.id, ru.username, ru.display_name, ru.is_admin, ru.primary_image_tag,
                r.resolved_at,
                r.created_at
             FROM message_reports r
             JOIN users au ON au.id = r.author_id
             LEFT JOIN users ru ON ru.id = r.resolved_by
             LEFT JOIN chat_messages m ON m.id = r.message_id
             WHERE r.status = ?1
             ORDER BY {order_clause}
             LIMIT ?2"
        );
        let row_limit = (limit.clamp(1, 200) * 5).min(1000);
        let mut stmt = conn.prepare(&sql)?;
        struct RawReportRow {
            id: String,
            message_id: String,
            channel_slug: String,
            message_excerpt: String,
            message_deleted: bool,
            author: UserSummary,
            reason: ReportReason,
            note: Option<String>,
            status: ReportStatus,
            resolution_action: Option<ReportResolveAction>,
            resolved_by: Option<UserSummary>,
            resolved_at: Option<String>,
            created_at: String,
        }
        let raw_rows = stmt
            .query_map(params![status.as_str(), row_limit], |row| {
                let author = build_user_summary(
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get::<_, i64>(8)? != 0,
                    row.get(9)?,
                );
                let reason_raw: String = row.get(10)?;
                let status_raw: String = row.get(12)?;
                let action_raw: Option<String> = row.get(13)?;
                let resolved_by_id: Option<String> = row.get(14)?;
                let resolved_by = match resolved_by_id {
                    Some(uid) => Some(build_user_summary(
                        uid,
                        row.get::<_, Option<String>>(15)?.unwrap_or_default(),
                        row.get::<_, Option<String>>(16)?.unwrap_or_default(),
                        row.get::<_, Option<i64>>(17)?.unwrap_or(0) != 0,
                        row.get(18)?,
                    )),
                    None => None,
                };
                Ok(RawReportRow {
                    id: row.get(0)?,
                    message_id: row.get(1)?,
                    channel_slug: row.get(2)?,
                    message_excerpt: row.get(3)?,
                    message_deleted: row.get::<_, i64>(4)? != 0,
                    author,
                    reason: ReportReason::parse(&reason_raw).unwrap_or(ReportReason::Other),
                    note: row.get(11)?,
                    status: ReportStatus::parse(&status_raw).unwrap_or(status),
                    resolution_action: action_raw.as_deref().and_then(ReportResolveAction::parse),
                    resolved_by,
                    resolved_at: row.get(19)?,
                    created_at: row.get(20)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let mut grouped: Vec<AdminMessageReport> = Vec::new();
        let mut group_idx: HashMap<(String, Option<String>), usize> = HashMap::new();
        let cap = limit.clamp(1, 200) as usize;

        for row in raw_rows {
            let key = match status {
                ReportStatus::Open => (row.message_id.clone(), None),
                ReportStatus::Resolved => (row.message_id.clone(), row.resolved_at.clone()),
            };
            if let Some(&idx) = group_idx.get(&key) {
                let entry = &mut grouped[idx];
                entry.reporter_count += 1;
                if !entry.reasons.contains(&row.reason) {
                    entry.reasons.push(row.reason);
                }
                if let Some(note) = row.note {
                    if !note.trim().is_empty() && !entry.notes.contains(&note) {
                        entry.notes.push(note);
                    }
                }
            } else {
                if grouped.len() >= cap {
                    continue;
                }
                let mut notes = Vec::new();
                if let Some(note) = row.note {
                    if !note.trim().is_empty() {
                        notes.push(note);
                    }
                }
                let idx = grouped.len();
                grouped.push(AdminMessageReport {
                    id: row.id,
                    message_id: row.message_id,
                    channel_slug: row.channel_slug,
                    message_excerpt: row.message_excerpt,
                    message_deleted: row.message_deleted,
                    author: row.author,
                    reporter_count: 1,
                    reasons: vec![row.reason],
                    notes,
                    status: row.status,
                    resolution_action: row.resolution_action,
                    resolved_by: row.resolved_by,
                    resolved_at: row.resolved_at,
                    created_at: row.created_at,
                });
                group_idx.insert(key, idx);
            }
        }

        Ok(grouped)
    }

    pub fn get_open_report_batch_by_report_id(
        &self,
        report_id: &str,
    ) -> ApiResult<Option<OpenReportBatch>> {
        let conn = self.conn()?;
        get_open_report_batch_by_report_id_tx(&conn, report_id)
    }

    pub fn resolve_open_reports_for_message(
        &self,
        message_id: &str,
        action: ReportResolveAction,
        resolved_by: &str,
    ) -> ApiResult<usize> {
        let conn = self.conn()?;
        let now = now_iso();
        resolve_open_reports_for_message_tx(&conn, message_id, action, resolved_by, &now)
    }

    pub fn resolve_report_atomic(
        &self,
        report_id: &str,
        action: ReportResolveAction,
        applied_mute_hours: Option<i64>,
        actor: &UserSummary,
    ) -> ApiResult<ResolvedReportOutcome> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let batch = get_open_report_batch_by_report_id_tx(&tx, report_id)?
            .ok_or_else(|| ApiError::NotFound("Report not found.".into()))?;
        let now = now_iso();

        if action == ReportResolveAction::MuteAuthor {
            if batch.author.id == actor.id || batch.author.is_admin {
                return Err(ApiError::BadRequest("Cannot timeout an admin user.".into()));
            }
            let hours = applied_mute_hours.unwrap_or(24);
            let muted_until =
                (Utc::now() + Duration::hours(hours)).to_rfc3339_opts(SecondsFormat::Millis, true);
            tx.execute(
                "INSERT INTO user_mutes (user_id, muted_until, reason, muted_by, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(user_id) DO UPDATE SET
                    muted_until = excluded.muted_until,
                    reason = excluded.reason,
                    muted_by = excluded.muted_by,
                    created_at = excluded.created_at",
                params![
                    batch.author.id,
                    muted_until,
                    Some("Timed out following a message report"),
                    actor.id,
                    now,
                ],
            )?;
        }

        let deleted_msg = if action == ReportResolveAction::DeleteMessage {
            let existing: Option<(String, String, Option<String>)> = tx
                .query_row(
                    "SELECT id, channel_slug, parent_id FROM chat_messages WHERE id = ?1",
                    params![batch.message_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            match existing {
                Some(msg)
                    if tx.execute("DELETE FROM chat_messages WHERE id = ?1", params![msg.0])?
                        > 0 =>
                {
                    cleanup_deleted_chat_thread_refs_tx(&tx, &[msg.0.as_str()], &now)?;
                    Some(msg)
                }
                _ => None,
            }
        } else {
            None
        };

        let resolved_count =
            resolve_open_reports_for_message_tx(&tx, &batch.message_id, action, &actor.id, &now)?;
        let open_count: i64 = tx.query_row(
            "SELECT COUNT(DISTINCT message_id) FROM message_reports WHERE status = 'open'",
            [],
            |r| r.get(0),
        )?;

        let action_desc = match action {
            ReportResolveAction::Dismiss => "dismissed".to_string(),
            ReportResolveAction::DeleteMessage => "deleted message".to_string(),
            ReportResolveAction::MuteAuthor => {
                format!("timed out author for {}h", applied_mute_hours.unwrap_or(24))
            }
        };
        let summary = format!(
            "Resolved {} report(s) on message by {} in #{} ({action_desc})",
            resolved_count.max(batch.open_report_count),
            batch.author.display_name,
            batch.channel_slug
        );
        let metadata = serde_json::json!({
            "report_id": report_id,
            "action": action.as_str(),
            "resolved_count": resolved_count,
            "mute_hours": applied_mute_hours,
        });
        insert_audit_tx(
            &tx,
            Some(actor),
            "report_resolved",
            "chat_message",
            &batch.message_id,
            &summary,
            Some(&metadata),
            &now,
        )?;

        tx.commit()?;
        Ok(ResolvedReportOutcome {
            batch,
            resolved_count,
            open_count,
            deleted_msg,
        })
    }

    pub fn purge_user_messages_atomic(
        &self,
        target_user_id: &str,
        actor: &UserSummary,
    ) -> ApiResult<PurgedUserMessagesOutcome> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let target: Option<(String, String, String)> = tx
            .query_row(
                "SELECT id, username, display_name FROM users WHERE id = ?1",
                params![target_user_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((resolved_user_id, username, display_name)) = target else {
            return Err(ApiError::NotFound("User not found.".into()));
        };

        let messages: Vec<PurgedMessageRef> = {
            let mut stmt = tx.prepare(
                "SELECT id, channel_slug, parent_id
                 FROM chat_messages
                 WHERE user_id = ?1
                 ORDER BY CASE WHEN parent_id IS NULL THEN 1 ELSE 0 END ASC, created_at ASC",
            )?;
            let rows = stmt
                .query_map(params![resolved_user_id], |r| {
                    Ok(PurgedMessageRef {
                        id: r.get(0)?,
                        channel_slug: r.get(1)?,
                        parent_id: r.get(2)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };

        tx.execute(
            "DELETE FROM chat_messages WHERE user_id = ?1 AND parent_id IS NOT NULL",
            params![resolved_user_id],
        )?;
        tx.execute(
            "DELETE FROM chat_messages WHERE user_id = ?1 AND parent_id IS NULL",
            params![resolved_user_id],
        )?;

        let deleted_count = messages.len();
        let now = now_iso();
        if !messages.is_empty() {
            let deleted_ids: Vec<&str> = messages.iter().map(|m| m.id.as_str()).collect();
            cleanup_deleted_chat_thread_refs_tx(&tx, &deleted_ids, &now)?;
        }
        let summary =
            format!("Purged {deleted_count} chat message(s) by {display_name} (@{username})");
        let metadata = serde_json::json!({ "deleted_count": deleted_count });
        insert_audit_tx(
            &tx,
            Some(actor),
            "user_messages_purged",
            "user",
            &resolved_user_id,
            &summary,
            Some(&metadata),
            &now,
        )?;

        tx.commit()?;
        Ok(PurgedUserMessagesOutcome {
            user_id: resolved_user_id,
            messages,
        })
    }

    pub fn get_active_ban(&self, user_id: &str) -> ApiResult<Option<UserBan>> {
        let conn = self.conn()?;
        let row = conn
            .query_row(
                "SELECT
                    u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag,
                    b.reason, b.banned_until,
                    bb.id, bb.username, bb.display_name, bb.is_admin, bb.primary_image_tag,
                    b.created_at
                 FROM user_bans b
                 JOIN users u ON u.id = b.user_id
                 LEFT JOIN users bb ON bb.id = b.banned_by
                 WHERE b.user_id = ?1",
                params![user_id],
                map_user_ban_row,
            )
            .optional()?;
        if let Some(ref ban) = row {
            if ban.banned_until.as_deref().is_some_and(is_expired) {
                let _ = conn.execute("DELETE FROM user_bans WHERE user_id = ?1", params![user_id]);
                return Ok(None);
            }
        }
        Ok(row)
    }

    pub fn list_active_bans(&self) -> ApiResult<Vec<UserBan>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT
                u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag,
                b.reason, b.banned_until,
                bb.id, bb.username, bb.display_name, bb.is_admin, bb.primary_image_tag,
                b.created_at
             FROM user_bans b
             JOIN users u ON u.id = b.user_id
             LEFT JOIN users bb ON bb.id = b.banned_by
             ORDER BY b.created_at DESC",
        )?;
        let rows = stmt
            .query_map([], map_user_ban_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows
            .into_iter()
            .filter(|b| !b.banned_until.as_deref().is_some_and(is_expired))
            .collect())
    }

    pub fn upsert_user_ban(
        &self,
        user_id: &str,
        reason: &str,
        banned_until: Option<&str>,
        banned_by: &str,
    ) -> ApiResult<UserBan> {
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let now = now_iso();
        let clean_reason = reason.trim();
        tx.execute(
            "INSERT INTO user_bans (user_id, reason, banned_until, banned_by, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(user_id) DO UPDATE SET
                reason = excluded.reason,
                banned_until = excluded.banned_until,
                banned_by = excluded.banned_by,
                created_at = excluded.created_at",
            params![user_id, clean_reason, banned_until, banned_by, now],
        )?;
        tx.execute(
            "DELETE FROM web_push_subscriptions WHERE user_id = ?1",
            params![user_id],
        )?;
        tx.execute(
            "DELETE FROM seerr_user_links WHERE mchub_user_id = ?1",
            params![user_id],
        )?;
        tx.commit()?;
        drop(conn);
        self.auth_cache.invalidate_user(user_id);
        self.get_active_ban(user_id)?
            .ok_or_else(|| ApiError::Internal("Inserted ban could not be loaded".into()))
    }

    pub fn delete_user_ban(&self, user_id: &str) -> ApiResult<bool> {
        let conn = self.conn()?;
        let changed = conn.execute("DELETE FROM user_bans WHERE user_id = ?1", params![user_id])?;
        self.auth_cache.invalidate_user(user_id);
        Ok(changed > 0)
    }

    pub fn prune_expired_bans(&self) -> ApiResult<usize> {
        let conn = self.conn()?;
        let now = now_iso();
        let changed = conn.execute(
            "DELETE FROM user_bans WHERE banned_until IS NOT NULL AND banned_until <= ?1",
            params![now],
        )?;
        if changed > 0 {
            self.auth_cache.clear();
        }
        Ok(changed)
    }

    pub fn record_audit(
        &self,
        actor: Option<&UserSummary>,
        action: &str,
        target_type: &str,
        target_id: &str,
        summary: &str,
        metadata: Option<&serde_json::Value>,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        let now = now_iso();
        insert_audit_tx(
            &conn,
            actor,
            action,
            target_type,
            target_id,
            summary,
            metadata,
            &now,
        )
    }

    pub fn list_audit_entries(&self, limit: i64) -> ApiResult<Vec<AdminAuditEntry>> {
        let conn = self.conn()?;
        let eff_limit = limit.clamp(1, 200);
        let mut stmt = conn.prepare(
            "SELECT id, actor_name, action, target_type, target_id, summary, metadata_json, created_at
             FROM admin_audit_log
             ORDER BY created_at DESC, rowid DESC
             LIMIT ?1",
        )?;
        let rows = stmt
            .query_map(params![eff_limit], |row| {
                Ok(AdminAuditEntry {
                    id: row.get(0)?,
                    actor_name: row.get(1)?,
                    action: row.get(2)?,
                    target_type: row.get(3)?,
                    target_id: row.get(4)?,
                    summary: row.get(5)?,
                    metadata_json: row.get(6)?,
                    created_at: row.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn count_recent_ingest_posts(&self, days: i64) -> ApiResult<i64> {
        let conn = self.conn()?;
        let cutoff = (Utc::now() - Duration::days(days.clamp(1, 365)))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM chat_messages WHERE user_id = 'system-mchub-bot' AND created_at >= ?1",
            params![cutoff],
            |r| r.get(0),
        )?;
        Ok(count)
    }

    pub fn usage_insights(&self, window_days: i64) -> ApiResult<UsageInsightsResponse> {
        let eff_days = window_days.clamp(1, 365);
        let cutoff =
            (Utc::now() - Duration::days(eff_days)).to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut conn = self.conn()?;
        let tx = conn.transaction()?;

        let (total_tickets, open_tickets, outage_tickets, merged_tickets, avg_res_raw): (
            i64,
            i64,
            i64,
            i64,
            Option<f64>,
        ) = tx.query_row(
            "SELECT
                 COUNT(*),
                 COALESCE(SUM(CASE WHEN LOWER(TRIM(status, char(32, 9, 10, 11, 12, 13))) NOT IN ('resolved', 'wont_fix') THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN LOWER(TRIM(severity, char(32, 9, 10, 11, 12, 13))) = 'outage' THEN 1 ELSE 0 END), 0),
                 COALESCE(SUM(CASE WHEN merged_into_id IS NOT NULL THEN 1 ELSE 0 END), 0),
                 AVG(CASE
                     WHEN LOWER(TRIM(status, char(32, 9, 10, 11, 12, 13))) = 'resolved'
                      AND unixepoch(created_at, 'subsec') IS NOT NULL
                      AND unixepoch(updated_at, 'subsec') IS NOT NULL
                     THEN MAX(
                         0,
                         CAST(ROUND((unixepoch(updated_at, 'subsec') - unixepoch(created_at, 'subsec')) * 1000.0) AS INTEGER) / 1000
                     ) / 3600.0
                 END)
             FROM issues
             WHERE created_at >= ?1",
            params![cutoff],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;

        if total_tickets == 0 {
            return Ok(UsageInsightsResponse {
                window_days: eff_days,
                total_tickets: 0,
                open_tickets: 0,
                outage_tickets: 0,
                merged_tickets: 0,
                avg_resolution_hours: None,
                by_platform: Vec::new(),
                by_symptom: Vec::new(),
                by_media_kind: Vec::new(),
                top_media_titles: Vec::new(),
            });
        }

        let avg_resolution_hours = avg_res_raw.map(|avg| (avg * 10.0).round() / 10.0);

        let mut top_symptoms: HashMap<Platform, String> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT norm_platform, clean_symptom
                 FROM (
                     SELECT
                         norm_platform,
                         clean_symptom,
                         ROW_NUMBER() OVER (
                             PARTITION BY norm_platform
                             ORDER BY cnt DESC, clean_symptom ASC
                         ) AS rn
                     FROM (
                         SELECT
                             CASE
                                 WHEN LOWER(TRIM(platform, char(32, 9, 10, 11, 12, 13))) IN (
                                     'apple_tv', 'roku', 'fire_tv', 'android_tv', 'ios',
                                     'android', 'web', 'smart_tv', 'desktop', 'kodi'
                                 ) THEN LOWER(TRIM(platform, char(32, 9, 10, 11, 12, 13)))
                                 ELSE 'other'
                             END AS norm_platform,
                             TRIM(symptom, char(32, 9, 10, 11, 12, 13)) AS clean_symptom,
                             COUNT(*) AS cnt
                         FROM issues
                         WHERE created_at >= ?1
                           AND symptom IS NOT NULL
                           AND TRIM(symptom, char(32, 9, 10, 11, 12, 13)) != ''
                         GROUP BY norm_platform, clean_symptom
                     )
                 )
                 WHERE rn = 1",
            )?;
            let mut rows = stmt.query(params![cutoff])?;
            while let Some(row) = rows.next()? {
                let platform_raw: String = row.get(0)?;
                let symptom: String = row.get(1)?;
                let platform = Platform::parse(&platform_raw).unwrap_or(Platform::Other);
                top_symptoms.insert(platform, symptom);
            }
        }

        let mut by_platform: Vec<PlatformInsightRow> = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT
                     CASE
                         WHEN LOWER(TRIM(platform, char(32, 9, 10, 11, 12, 13))) IN (
                             'apple_tv', 'roku', 'fire_tv', 'android_tv', 'ios',
                             'android', 'web', 'smart_tv', 'desktop', 'kodi'
                         ) THEN LOWER(TRIM(platform, char(32, 9, 10, 11, 12, 13)))
                         ELSE 'other'
                     END AS norm_platform,
                     COUNT(*) AS ticket_count,
                     COALESCE(SUM(CASE WHEN LOWER(TRIM(status, char(32, 9, 10, 11, 12, 13))) NOT IN ('resolved', 'wont_fix') THEN 1 ELSE 0 END), 0) AS open_count
                 FROM issues
                 WHERE created_at >= ?1
                 GROUP BY norm_platform",
            )?;
            let mut rows = stmt.query(params![cutoff])?;
            while let Some(row) = rows.next()? {
                let platform_raw: String = row.get(0)?;
                let ticket_count: i64 = row.get(1)?;
                let open_count: i64 = row.get(2)?;
                let platform = Platform::parse(&platform_raw).unwrap_or(Platform::Other);
                let share_pct = (ticket_count * 100 + total_tickets / 2) / total_tickets;
                by_platform.push(PlatformInsightRow {
                    platform,
                    ticket_count,
                    open_count,
                    share_pct,
                    top_symptom: top_symptoms.remove(&platform),
                });
            }
        }
        by_platform.sort_by(|a, b| {
            b.ticket_count
                .cmp(&a.ticket_count)
                .then_with(|| b.open_count.cmp(&a.open_count))
                .then_with(|| a.platform.label().cmp(b.platform.label()))
        });

        let query_top_labels = |sql: &str| -> ApiResult<Vec<LabelCountRow>> {
            let mut stmt = tx.prepare(sql)?;
            let rows = stmt.query_map(params![cutoff], |row| {
                Ok(LabelCountRow {
                    label: row.get(0)?,
                    count: row.get(1)?,
                })
            })?;
            rows.collect::<Result<Vec<_>, _>>().map_err(ApiError::from)
        };

        let by_symptom = query_top_labels(
            "SELECT
                 TRIM(symptom, char(32, 9, 10, 11, 12, 13)) AS label,
                 COUNT(*) AS cnt
             FROM issues
             WHERE created_at >= ?1
               AND symptom IS NOT NULL
               AND TRIM(symptom, char(32, 9, 10, 11, 12, 13)) != ''
             GROUP BY label
             ORDER BY cnt DESC, label ASC
             LIMIT 8",
        )?;

        let mut kind_map: HashMap<&'static str, i64> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT
                     LOWER(TRIM(media_kind, char(32, 9, 10, 11, 12, 13))) AS norm_kind,
                     COUNT(*) AS cnt
                 FROM issues
                 WHERE created_at >= ?1
                 GROUP BY norm_kind",
            )?;
            let mut rows = stmt.query(params![cutoff])?;
            while let Some(row) = rows.next()? {
                let kind_raw: String = row.get(0)?;
                let count: i64 = row.get(1)?;
                let label = MediaKind::parse(&kind_raw)
                    .unwrap_or(MediaKind::General)
                    .label();
                *kind_map.entry(label).or_insert(0) += count;
            }
        }
        let mut by_media_kind: Vec<LabelCountRow> = kind_map
            .into_iter()
            .map(|(label, count)| LabelCountRow {
                label: label.to_string(),
                count,
            })
            .collect();
        by_media_kind.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.label.cmp(&b.label)));
        by_media_kind.truncate(8);

        let top_media_titles = query_top_labels(
            "SELECT
                 TRIM(media_title, char(32, 9, 10, 11, 12, 13)) AS label,
                 COUNT(*) AS cnt
             FROM issues
             WHERE created_at >= ?1
               AND TRIM(media_title, char(32, 9, 10, 11, 12, 13)) != ''
             GROUP BY label
             ORDER BY cnt DESC, label ASC
             LIMIT 8",
        )?;

        Ok(UsageInsightsResponse {
            window_days: eff_days,
            total_tickets,
            open_tickets,
            outage_tickets,
            merged_tickets,
            avg_resolution_hours,
            by_platform,
            by_symptom,
            by_media_kind,
            top_media_titles,
        })
    }

    pub fn get_workspace_state(&self, user_id: &str) -> ApiResult<UserWorkspaceState> {
        let conn = self.conn()?;
        load_workspace_state_conn(&conn, user_id)
    }

    pub fn update_workspace_state(
        &self,
        user_id: &str,
        patch: &UpdateWorkspaceStateRequest,
    ) -> ApiResult<UserWorkspaceState> {
        self.update_workspace_state_tracked(user_id, patch)
            .map(|outcome| outcome.state)
    }

    /// Applies a workspace patch and also reports whether the sending device's row in
    /// `user_devices` changed in a way other devices can see (label, form factor, path,
    /// summary, a new row, or a pruned row). Callers use it to skip `DevicesUpdated`
    /// fan-out for patches that only touch preferences or bump `last_seen_at`.
    pub fn update_workspace_state_tracked(
        &self,
        user_id: &str,
        patch: &UpdateWorkspaceStateRequest,
    ) -> ApiResult<WorkspaceUpdateOutcome> {
        let device_id = patch.device_id.trim();
        if !is_safe_device_id(device_id) {
            return Err(ApiError::BadRequest(
                "Invalid device_id in workspace sync update.".to_string(),
            ));
        }
        let device_label = sanitize_device_label(&patch.device_label);

        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let mut state = load_workspace_state_conn(&tx, user_id)?;

        if let Some(ref path) = patch.last_path {
            state.last_path = sanitize_sync_path(path);
        }
        if let Some(ref summary) = patch.last_activity_summary {
            state.last_activity_summary = sanitize_activity_summary(summary);
        }
        if let Some(ref theme) = patch.theme {
            state.theme = match theme.trim().to_ascii_lowercase().as_str() {
                "light" => "light".to_string(),
                _ => "dark".to_string(),
            };
        }
        if let Some(ref text_size) = patch.text_size {
            let trimmed = text_size.trim().to_ascii_lowercase();
            state.text_size = if trimmed.is_empty() {
                "normal".to_string()
            } else {
                clamp_chars(&trimmed, 32)
            };
        }
        if let Some(ref q) = patch.home_search_query {
            state.home_search_query = clamp_chars(q.trim(), MAX_SEARCH_QUERY_CHARS);
        }
        if let Some(ref kind) = patch.home_search_kind {
            state.home_search_kind = normalize_home_search_kind(kind);
        }
        if let Some(ref ch) = patch.discuss_channel {
            let trimmed = ch.trim();
            if is_valid_channel_slug(trimmed) {
                let exists: bool = tx
                    .query_row(
                        "SELECT 1 FROM channels WHERE slug = ?1",
                        params![trimmed],
                        |_| Ok(true),
                    )
                    .optional()?
                    .unwrap_or(false);
                if exists {
                    state.discuss_channel = trimmed.to_string();
                }
            }
        }
        if let Some(ref thread_opt) = patch.discuss_thread_id {
            state.discuss_thread_id = thread_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| clamp_chars(s, 64));
        }
        if let Some(ref status_filter) = patch.issues_status_filter {
            state.issues_status_filter = clamp_chars(status_filter.trim(), 32);
        }
        if let Some(ref media_filter) = patch.issues_media_filter {
            state.issues_media_filter = clamp_chars(media_filter.trim(), 32);
        }
        if let Some(ref platform_filter) = patch.issues_platform_filter {
            state.issues_platform_filter = clamp_chars(platform_filter.trim(), 32);
        }
        if let Some(ref sort) = patch.issues_sort {
            let trimmed = sort.trim();
            state.issues_sort = if trimmed.is_empty() {
                "newest".to_string()
            } else {
                clamp_chars(trimmed, 32)
            };
        }
        if let Some(mine_only) = patch.issues_mine_only {
            state.issues_mine_only = mine_only;
        }
        if let Some(ref q) = patch.issues_search_query {
            state.issues_search_query = clamp_chars(q.trim(), MAX_SEARCH_QUERY_CHARS);
        }
        if let Some(ref detail_opt) = patch.issues_detail_id {
            state.issues_detail_id = detail_opt
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|s| clamp_chars(s, 64));
        }
        if let Some(follow) = patch.follow_live_devices {
            state.follow_live_devices = follow;
        }
        if let Some(player_prefs) = patch.player_prefs {
            state.player_prefs = Some(player_prefs.sanitized());
        }

        // Prevent stale or deleted issue/thread IDs from being stored or resurrected.
        heal_workspace_state_conn(&tx, &mut state)?;

        let player_prefs_json = match state.player_prefs {
            Some(prefs) => {
                let encoded = serde_json::to_string(&prefs.sanitized()).map_err(|e| {
                    ApiError::Internal(format!("Failed to serialize synced player prefs: {e}"))
                })?;
                if encoded.len() > MAX_SYNCED_PLAYER_PREFS_BYTES {
                    return Err(ApiError::BadRequest(
                        "Synced player preferences payload exceeds allowed size.".to_string(),
                    ));
                }
                Some(encoded)
            }
            None => None,
        };

        let now = now_iso();
        state.revision += 1;
        state.last_device_id = device_id.to_string();
        state.last_device_label = device_label.clone();
        state.updated_at = now.clone();

        tx.execute(
            "INSERT INTO user_workspace_state (
                user_id, revision, last_path, last_activity_summary, last_device_id,
                last_device_label, theme, text_size, home_search_query, home_search_kind,
                discuss_channel, discuss_thread_id, issues_status_filter, issues_media_filter,
                issues_platform_filter, issues_sort, issues_mine_only, issues_search_query,
                issues_detail_id, follow_live_devices, updated_at, player_prefs_json
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22
             )
             ON CONFLICT(user_id) DO UPDATE SET
                revision = excluded.revision,
                last_path = excluded.last_path,
                last_activity_summary = excluded.last_activity_summary,
                last_device_id = excluded.last_device_id,
                last_device_label = excluded.last_device_label,
                theme = excluded.theme,
                text_size = excluded.text_size,
                home_search_query = excluded.home_search_query,
                home_search_kind = excluded.home_search_kind,
                discuss_channel = excluded.discuss_channel,
                discuss_thread_id = excluded.discuss_thread_id,
                issues_status_filter = excluded.issues_status_filter,
                issues_media_filter = excluded.issues_media_filter,
                issues_platform_filter = excluded.issues_platform_filter,
                issues_sort = excluded.issues_sort,
                issues_mine_only = excluded.issues_mine_only,
                issues_search_query = excluded.issues_search_query,
                issues_detail_id = excluded.issues_detail_id,
                follow_live_devices = excluded.follow_live_devices,
                updated_at = excluded.updated_at,
                player_prefs_json = excluded.player_prefs_json",
            params![
                user_id,
                state.revision,
                state.last_path,
                state.last_activity_summary,
                state.last_device_id,
                state.last_device_label,
                state.theme,
                state.text_size,
                state.home_search_query,
                state.home_search_kind,
                state.discuss_channel,
                state.discuss_thread_id,
                state.issues_status_filter,
                state.issues_media_filter,
                state.issues_platform_filter,
                state.issues_sort,
                bool_to_i64(state.issues_mine_only),
                state.issues_search_query,
                state.issues_detail_id,
                bool_to_i64(state.follow_live_devices),
                state.updated_at,
                player_prefs_json,
            ],
        )?;

        let update_device_activity =
            patch.last_path.is_some() || patch.last_activity_summary.is_some();
        let device_presence_changed = upsert_device_presence_conn(
            &tx,
            user_id,
            device_id,
            &device_label,
            patch.form_factor,
            &state.last_path,
            &state.last_activity_summary,
            &now,
            update_device_activity,
        )?;

        tx.commit()?;
        Ok(WorkspaceUpdateOutcome {
            state,
            device_presence_changed,
        })
    }

    pub fn upsert_device_presence(
        &self,
        user_id: &str,
        device_id: &str,
        device_label: &str,
        form_factor: DeviceFormFactor,
        active_path: &str,
        active_summary: &str,
    ) -> ApiResult<()> {
        let device_id = device_id.trim();
        if !is_safe_device_id(device_id) {
            return Err(ApiError::BadRequest("Invalid device_id.".to_string()));
        }
        let label = sanitize_device_label(device_label);
        let mut path = sanitize_sync_path(active_path);
        let mut summary = sanitize_activity_summary(active_summary);
        let now = now_iso();

        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        heal_path_and_summary_conn(&tx, &mut path, &mut summary)?;
        upsert_device_presence_conn(
            &tx,
            user_id,
            device_id,
            &label,
            form_factor,
            &path,
            &summary,
            &now,
            true,
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn heal_device_path_and_summary(
        &self,
        path: &mut String,
        summary: &mut String,
    ) -> ApiResult<()> {
        let conn = self.conn()?;
        heal_path_and_summary_conn(&conn, path, summary)
    }

    pub fn list_user_devices(&self, user_id: &str) -> ApiResult<Vec<ConnectedDevice>> {
        let conn = self.conn()?;
        let mut rows = {
            let mut stmt = conn.prepare(
                "SELECT device_id, device_label, form_factor, active_path, active_summary, last_seen_at
                 FROM user_devices
                 WHERE user_id = ?1
                 ORDER BY last_seen_at DESC, device_id ASC
                 LIMIT 20",
            )?;
            let mapped = stmt.query_map(params![user_id], |row| {
                let form_raw: String = row.get(2)?;
                Ok(ConnectedDevice {
                    device_id: row.get(0)?,
                    device_label: row.get(1)?,
                    form_factor: DeviceFormFactor::parse(&form_raw),
                    active_path: row.get(3)?,
                    active_summary: row.get(4)?,
                    online: false,
                    last_seen_at: row.get(5)?,
                })
            })?;
            mapped.collect::<Result<Vec<_>, _>>()?
        };

        let mut issue_candidates = HashSet::new();
        let mut thread_candidates = HashSet::new();
        for dev in &rows {
            for iid in extract_all_query_params(&dev.active_path, "/issues", &["id", "issue"]) {
                issue_candidates.insert(iid);
            }
            for tid in extract_all_query_params(&dev.active_path, "/discuss", &["thread"]) {
                thread_candidates.insert(tid);
            }
        }

        let existing_issues = existing_issue_ids_conn(&conn, &issue_candidates)?;
        let existing_threads = existing_chat_thread_root_ids_conn(&conn, &thread_candidates)?;

        for dev in &mut rows {
            for path_iid in extract_all_query_params(&dev.active_path, "/issues", &["id", "issue"])
            {
                if !existing_issues.contains(&path_iid) {
                    if let Some(cleaned) = strip_query_param_if_matches(
                        &dev.active_path,
                        "/issues",
                        &["id", "issue"],
                        &path_iid,
                    ) {
                        dev.active_path = cleaned;
                        if extract_query_param(&dev.active_path, "/issues", &["id", "issue"])
                            .is_none()
                        {
                            reset_issue_detail_summary(&mut dev.active_summary);
                        }
                    }
                }
            }
            for path_tid in extract_all_query_params(&dev.active_path, "/discuss", &["thread"]) {
                if !existing_threads.contains(&path_tid) {
                    if let Some(cleaned) = strip_query_param_if_matches(
                        &dev.active_path,
                        "/discuss",
                        &["thread"],
                        &path_tid,
                    ) {
                        dev.active_path = cleaned;
                    }
                }
            }
        }
        Ok(rows)
    }

    pub fn list_user_drafts(&self, user_id: &str) -> ApiResult<Vec<SyncedDraft>> {
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT scope, payload_json, updated_by_device_id, updated_by_device_label, revision, updated_at
             FROM user_drafts
             WHERE user_id = ?1
             ORDER BY updated_at DESC, scope ASC",
        )?;
        let rows = stmt
            .query_map(params![user_id], |row| {
                Ok(SyncedDraft {
                    scope: row.get(0)?,
                    payload_json: row.get(1)?,
                    updated_by_device_id: row.get(2)?,
                    updated_by_device_label: row.get(3)?,
                    revision: row.get(4)?,
                    updated_at: row.get(5)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn upsert_user_draft(
        &self,
        user_id: &str,
        req: &UpsertDraftRequest,
    ) -> ApiResult<SyncedDraft> {
        let scope = req.scope.trim();
        if !is_valid_draft_scope(scope) {
            return Err(ApiError::BadRequest("Invalid draft scope.".to_string()));
        }
        let device_id = req.device_id.trim();
        if !is_safe_device_id(device_id) {
            return Err(ApiError::BadRequest("Invalid device_id.".to_string()));
        }
        if req.payload_json.chars().count() > MAX_DRAFT_JSON_CHARS {
            return Err(ApiError::BadRequest(format!(
                "Draft payload exceeds {MAX_DRAFT_JSON_CHARS} characters."
            )));
        }
        let device_label = sanitize_device_label(&req.device_label);
        let now = now_iso();

        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let next_rev = next_monotonic_draft_revision(&tx, user_id, scope)?;

        tx.execute(
            "INSERT INTO user_drafts (
                user_id, scope, payload_json, updated_by_device_id, updated_by_device_label,
                revision, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(user_id, scope) DO UPDATE SET
                payload_json = excluded.payload_json,
                updated_by_device_id = excluded.updated_by_device_id,
                updated_by_device_label = excluded.updated_by_device_label,
                revision = excluded.revision,
                updated_at = excluded.updated_at",
            params![
                user_id,
                scope,
                req.payload_json,
                device_id,
                device_label,
                next_rev,
                now,
            ],
        )?;
        tx.commit()?;

        Ok(SyncedDraft {
            scope: scope.to_string(),
            payload_json: req.payload_json.clone(),
            updated_by_device_id: device_id.to_string(),
            updated_by_device_label: device_label,
            revision: next_rev,
            updated_at: now,
        })
    }

    pub fn delete_user_draft(&self, user_id: &str, scope: &str) -> ApiResult<i64> {
        let scope = scope.trim();
        if !is_valid_draft_scope(scope) {
            return Err(ApiError::BadRequest("Invalid draft scope.".to_string()));
        }
        let mut conn = self.conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let next_rev = next_monotonic_draft_revision(&tx, user_id, scope)?;
        tx.execute(
            "DELETE FROM user_drafts WHERE user_id = ?1 AND scope = ?2",
            params![user_id, scope],
        )?;
        tx.commit()?;
        Ok(next_rev)
    }

    pub fn vacuum_into(&self, dest: &Path) -> ApiResult<()> {
        let dest_str = dest
            .to_str()
            .ok_or_else(|| ApiError::Internal("Backup path must be valid UTF-8".into()))?;
        let conn = self.conn()?;
        conn.execute("VACUUM INTO ?1", params![dest_str])?;
        Ok(())
    }
}

fn clamp_chars(raw: &str, max_chars: usize) -> String {
    raw.chars().take(max_chars).collect()
}

fn sanitize_device_label(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "Browser".to_string()
    } else {
        clamp_chars(trimmed, MAX_DEVICE_LABEL_CHARS)
    }
}

fn sanitize_sync_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || !trimmed.starts_with('/')
        || trimmed.starts_with("//")
        || trimmed.starts_with("/\\")
        || trimmed.chars().any(char::is_control)
    {
        "/".to_string()
    } else {
        clamp_chars(trimmed, MAX_SYNC_PATH_CHARS)
    }
}

fn sanitize_activity_summary(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len().min(MAX_ACTIVITY_SUMMARY_CHARS * 4));
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            if !prev_space {
                cleaned.push(' ');
                prev_space = true;
            }
        } else {
            cleaned.push(ch);
            prev_space = false;
        }
    }
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "Home".to_string()
    } else {
        clamp_chars(trimmed, MAX_ACTIVITY_SUMMARY_CHARS)
    }
}

fn parse_stored_player_prefs(raw: Option<String>) -> Option<SyncedPlayerPrefs> {
    let text = raw?;
    let trimmed = text.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SYNCED_PLAYER_PREFS_BYTES {
        return None;
    }
    serde_json::from_str::<SyncedPlayerPrefs>(trimmed)
        .ok()
        .map(SyncedPlayerPrefs::sanitized)
}

/// Home stores the "All" filter as `""`; fold legacy `all`/`any` into it so the
/// chip highlights and search requests stay valid across synced devices.
fn normalize_home_search_kind(raw: &str) -> String {
    if MediaKind::is_all_filter(raw) {
        String::new()
    } else {
        clamp_chars(raw.trim(), 32)
    }
}

const ISSUE_DETAIL_ACTIVITY_SUMMARY: &str = "Help & Fixes · Viewing report";
const ISSUES_ACTIVITY_SUMMARY: &str = "Help & Fixes";

fn path_matches_base(base: &str, expected_base: &str) -> bool {
    base == expected_base || base.strip_suffix('/') == Some(expected_base)
}

fn extract_query_param(path: &str, expected_base: &str, param_names: &[&str]) -> Option<String> {
    let without_frag = path.split_once('#').map_or(path, |(before, _)| before);
    let (base, query) = without_frag.split_once('?')?;
    if !path_matches_base(base, expected_base) {
        return None;
    }
    for (key, val) in url::form_urlencoded::parse(query.as_bytes()) {
        if param_names.contains(&key.as_ref()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

fn extract_all_query_params(path: &str, expected_base: &str, param_names: &[&str]) -> Vec<String> {
    let without_frag = path.split_once('#').map_or(path, |(before, _)| before);
    let Some((base, query)) = without_frag.split_once('?') else {
        return Vec::new();
    };
    if !path_matches_base(base, expected_base) {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (key, val) in url::form_urlencoded::parse(query.as_bytes()) {
        if param_names.contains(&key.as_ref()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                out.push(trimmed.to_string());
            }
        }
    }
    out
}

fn strip_query_param_if_matches(
    path: &str,
    expected_base: &str,
    param_names: &[&str],
    target_value: &str,
) -> Option<String> {
    let target = target_value.trim();
    if target.is_empty() {
        return None;
    }
    let (without_frag, frag) = match path.split_once('#') {
        Some((before, f)) => (before, Some(f)),
        None => (path, None),
    };
    let (base, query) = without_frag.split_once('?')?;
    if !path_matches_base(base, expected_base) {
        return None;
    }

    let mut matched = false;
    let mut kept = Vec::new();
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        if let Some((key, val)) = url::form_urlencoded::parse(part.as_bytes()).next() {
            if param_names.contains(&key.as_ref()) && val.trim() == target {
                matched = true;
                continue;
            }
        }
        kept.push(part);
    }

    if !matched {
        return None;
    }

    let mut out = String::with_capacity(path.len());
    out.push_str(base);
    if !kept.is_empty() {
        out.push('?');
        out.push_str(&kept.join("&"));
    }
    if let Some(f) = frag {
        out.push('#');
        out.push_str(f);
    }
    Some(out)
}

fn reset_issue_detail_summary(summary: &mut String) {
    if summary == ISSUE_DETAIL_ACTIVITY_SUMMARY {
        *summary = ISSUES_ACTIVITY_SUMMARY.to_string();
    }
}

fn issue_exists_conn(conn: &Connection, issue_id: &str) -> ApiResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM issues WHERE id = ?1",
            params![issue_id],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false))
}

fn chat_thread_root_exists_conn(conn: &Connection, message_id: &str) -> ApiResult<bool> {
    Ok(conn
        .query_row(
            "SELECT 1 FROM chat_messages WHERE id = ?1 AND parent_id IS NULL",
            params![message_id],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false))
}

fn existing_issue_ids_conn(
    conn: &Connection,
    candidate_ids: &HashSet<String>,
) -> ApiResult<HashSet<String>> {
    let mut existing = HashSet::new();
    if candidate_ids.is_empty() {
        return Ok(existing);
    }
    let all_ids: Vec<&str> = candidate_ids.iter().map(String::as_str).collect();
    for chunk in all_ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!("SELECT id FROM issues WHERE id IN ({placeholders})");
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            existing.insert(row?);
        }
    }
    Ok(existing)
}

fn existing_chat_thread_root_ids_conn(
    conn: &Connection,
    candidate_ids: &HashSet<String>,
) -> ApiResult<HashSet<String>> {
    let mut existing = HashSet::new();
    if candidate_ids.is_empty() {
        return Ok(existing);
    }
    let all_ids: Vec<&str> = candidate_ids.iter().map(String::as_str).collect();
    for chunk in all_ids.chunks(500) {
        let placeholders = vec!["?"; chunk.len()].join(", ");
        let sql = format!(
            "SELECT id FROM chat_messages WHERE parent_id IS NULL AND id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(chunk.iter().copied()), |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            existing.insert(row?);
        }
    }
    Ok(existing)
}

fn heal_path_and_summary_conn(
    conn: &Connection,
    path: &mut String,
    summary: &mut String,
) -> ApiResult<()> {
    for path_iid in extract_all_query_params(path, "/issues", &["id", "issue"]) {
        if !issue_exists_conn(conn, &path_iid)? {
            if let Some(cleaned) =
                strip_query_param_if_matches(path, "/issues", &["id", "issue"], &path_iid)
            {
                *path = cleaned;
                if extract_query_param(path, "/issues", &["id", "issue"]).is_none() {
                    reset_issue_detail_summary(summary);
                }
            }
        }
    }

    for path_tid in extract_all_query_params(path, "/discuss", &["thread"]) {
        if !chat_thread_root_exists_conn(conn, &path_tid)? {
            if let Some(cleaned) =
                strip_query_param_if_matches(path, "/discuss", &["thread"], &path_tid)
            {
                *path = cleaned;
            }
        }
    }

    Ok(())
}

fn heal_workspace_state_conn(conn: &Connection, state: &mut UserWorkspaceState) -> ApiResult<()> {
    if let Some(iid) = state.issues_detail_id.clone() {
        if !issue_exists_conn(conn, &iid)? {
            state.issues_detail_id = None;
            if let Some(cleaned) =
                strip_query_param_if_matches(&state.last_path, "/issues", &["id", "issue"], &iid)
            {
                state.last_path = cleaned;
                reset_issue_detail_summary(&mut state.last_activity_summary);
            } else if extract_query_param(&state.last_path, "/issues", &["id", "issue"]).is_none() {
                reset_issue_detail_summary(&mut state.last_activity_summary);
            }
        }
    }

    if let Some(tid) = state.discuss_thread_id.clone() {
        if !chat_thread_root_exists_conn(conn, &tid)? {
            state.discuss_thread_id = None;
            if let Some(cleaned) =
                strip_query_param_if_matches(&state.last_path, "/discuss", &["thread"], &tid)
            {
                state.last_path = cleaned;
            }
        }
    }

    heal_path_and_summary_conn(conn, &mut state.last_path, &mut state.last_activity_summary)?;
    Ok(())
}

fn cleanup_deleted_issue_refs_tx(
    tx: &rusqlite::Transaction<'_>,
    issue_id: &str,
    now: &str,
) -> ApiResult<()> {
    let workspace_rows: Vec<(String, Option<String>, String, String)> = {
        let mut stmt = tx.prepare_cached(
            "SELECT user_id, issues_detail_id, last_path, last_activity_summary
             FROM user_workspace_state
             WHERE issues_detail_id = ?1
                OR (
                    (last_path LIKE '/issues?%' OR last_path LIKE '/issues/?%')
                    AND (instr(last_path, ?1) > 0 OR instr(last_path, '%') > 0)
                )",
        )?;
        let rows = stmt.query_map(params![issue_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    if !workspace_rows.is_empty() {
        let mut update_ws = tx.prepare_cached(
            "UPDATE user_workspace_state
             SET issues_detail_id = ?1,
                 last_path = ?2,
                 last_activity_summary = ?3,
                 revision = revision + 1,
                 updated_at = ?4
             WHERE user_id = ?5",
        )?;
        for (user_id, detail_id, last_path, mut summary) in workspace_rows {
            let detail_matched = detail_id.as_deref() == Some(issue_id);
            let cleaned_path =
                strip_query_param_if_matches(&last_path, "/issues", &["id", "issue"], issue_id);
            if !detail_matched && cleaned_path.is_none() {
                continue;
            }
            let path_was_cleaned = cleaned_path.is_some();
            let new_detail_id = if detail_matched { None } else { detail_id };
            let new_last_path = cleaned_path.unwrap_or(last_path);
            if path_was_cleaned
                || extract_query_param(&new_last_path, "/issues", &["id", "issue"]).is_none()
            {
                reset_issue_detail_summary(&mut summary);
            }
            update_ws.execute(params![new_detail_id, new_last_path, summary, now, user_id])?;
        }
    }

    let device_rows: Vec<(String, String, String, String)> = {
        let mut stmt = tx.prepare_cached(
            "SELECT user_id, device_id, active_path, active_summary
             FROM user_devices
             WHERE (active_path LIKE '/issues?%' OR active_path LIKE '/issues/?%')
               AND (instr(active_path, ?1) > 0 OR instr(active_path, '%') > 0)",
        )?;
        let rows = stmt.query_map(params![issue_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    if !device_rows.is_empty() {
        let mut update_dev = tx.prepare_cached(
            "UPDATE user_devices
             SET active_path = ?1,
                 active_summary = ?2
             WHERE user_id = ?3 AND device_id = ?4",
        )?;
        for (user_id, device_id, active_path, mut active_summary) in device_rows {
            let Some(cleaned_path) =
                strip_query_param_if_matches(&active_path, "/issues", &["id", "issue"], issue_id)
            else {
                continue;
            };
            if extract_query_param(&cleaned_path, "/issues", &["id", "issue"]).is_none() {
                reset_issue_detail_summary(&mut active_summary);
            }
            update_dev.execute(params![cleaned_path, active_summary, user_id, device_id])?;
        }
    }

    Ok(())
}

fn cleanup_deleted_chat_thread_refs_tx(
    tx: &rusqlite::Transaction<'_>,
    deleted_ids: &[&str],
    now: &str,
) -> ApiResult<()> {
    if deleted_ids.is_empty() {
        return Ok(());
    }
    let deleted_set: HashSet<&str> = deleted_ids.iter().copied().collect();

    let workspace_rows: Vec<(String, Option<String>, String)> = if deleted_ids.len() == 1 {
        let target = deleted_ids[0];
        let mut stmt = tx.prepare_cached(
            "SELECT user_id, discuss_thread_id, last_path
             FROM user_workspace_state
             WHERE discuss_thread_id = ?1
                OR (
                    (last_path LIKE '/discuss?%' OR last_path LIKE '/discuss/?%')
                    AND (instr(last_path, ?1) > 0 OR instr(last_path, '%') > 0)
                )",
        )?;
        let rows = stmt.query_map(params![target], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    } else {
        let mut stmt = tx.prepare_cached(
            "SELECT user_id, discuss_thread_id, last_path
             FROM user_workspace_state
             WHERE discuss_thread_id IS NOT NULL
                OR (
                    (last_path LIKE '/discuss?%' OR last_path LIKE '/discuss/?%')
                    AND (instr(last_path, 'thread=') > 0 OR instr(last_path, '%') > 0)
                )",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    if !workspace_rows.is_empty() {
        let mut update_ws = tx.prepare_cached(
            "UPDATE user_workspace_state
             SET discuss_thread_id = ?1,
                 last_path = ?2,
                 revision = revision + 1,
                 updated_at = ?3
             WHERE user_id = ?4",
        )?;
        for (user_id, thread_id, mut last_path) in workspace_rows {
            let thread_matched = thread_id
                .as_deref()
                .is_some_and(|tid| deleted_set.contains(tid));
            let mut path_changed = false;
            for tid in extract_all_query_params(&last_path, "/discuss", &["thread"]) {
                if deleted_set.contains(tid.as_str()) {
                    if let Some(cleaned) =
                        strip_query_param_if_matches(&last_path, "/discuss", &["thread"], &tid)
                    {
                        last_path = cleaned;
                        path_changed = true;
                    }
                }
            }
            if !thread_matched && !path_changed {
                continue;
            }
            let new_thread_id = if thread_matched { None } else { thread_id };
            update_ws.execute(params![new_thread_id, last_path, now, user_id])?;
        }
    }

    let device_rows: Vec<(String, String, String)> = if deleted_ids.len() == 1 {
        let target = deleted_ids[0];
        let mut stmt = tx.prepare_cached(
            "SELECT user_id, device_id, active_path
             FROM user_devices
             WHERE (active_path LIKE '/discuss?%' OR active_path LIKE '/discuss/?%')
               AND (instr(active_path, ?1) > 0 OR instr(active_path, '%') > 0)",
        )?;
        let rows = stmt.query_map(params![target], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    } else {
        let mut stmt = tx.prepare_cached(
            "SELECT user_id, device_id, active_path
             FROM user_devices
             WHERE (active_path LIKE '/discuss?%' OR active_path LIKE '/discuss/?%')
               AND (instr(active_path, 'thread=') > 0 OR instr(active_path, '%') > 0)",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    if !device_rows.is_empty() {
        let mut update_dev = tx.prepare_cached(
            "UPDATE user_devices
             SET active_path = ?1
             WHERE user_id = ?2 AND device_id = ?3",
        )?;
        for (user_id, device_id, mut active_path) in device_rows {
            let mut path_changed = false;
            for tid in extract_all_query_params(&active_path, "/discuss", &["thread"]) {
                if deleted_set.contains(tid.as_str()) {
                    if let Some(cleaned) =
                        strip_query_param_if_matches(&active_path, "/discuss", &["thread"], &tid)
                    {
                        active_path = cleaned;
                        path_changed = true;
                    }
                }
            }
            if !path_changed {
                continue;
            }
            update_dev.execute(params![active_path, user_id, device_id])?;
        }
    }

    Ok(())
}

fn load_workspace_state_conn(conn: &Connection, user_id: &str) -> ApiResult<UserWorkspaceState> {
    let row = conn
        .query_row(
            "SELECT
                revision, last_path, last_activity_summary, last_device_id, last_device_label,
                theme, text_size, home_search_query, home_search_kind, discuss_channel,
                discuss_thread_id, issues_status_filter, issues_media_filter, issues_platform_filter,
                issues_sort, issues_mine_only, issues_search_query, issues_detail_id,
                follow_live_devices, updated_at, player_prefs_json
             FROM user_workspace_state
             WHERE user_id = ?1",
            params![user_id],
            |r| {
                let player_prefs_raw: Option<String> = r.get(20)?;
                Ok(UserWorkspaceState {
                    revision: r.get(0)?,
                    last_path: r.get(1)?,
                    last_activity_summary: r.get(2)?,
                    last_device_id: r.get(3)?,
                    last_device_label: r.get(4)?,
                    theme: r.get(5)?,
                    text_size: r.get(6)?,
                    home_search_query: r.get(7)?,
                    home_search_kind: normalize_home_search_kind(&r.get::<_, String>(8)?),
                    discuss_channel: r.get(9)?,
                    discuss_thread_id: r.get(10)?,
                    issues_status_filter: r.get(11)?,
                    issues_media_filter: r.get(12)?,
                    issues_platform_filter: r.get(13)?,
                    issues_sort: r.get(14)?,
                    issues_mine_only: r.get::<_, i64>(15)? != 0,
                    issues_search_query: r.get(16)?,
                    issues_detail_id: r.get(17)?,
                    follow_live_devices: r.get::<_, i64>(18)? != 0,
                    player_prefs: parse_stored_player_prefs(player_prefs_raw),
                    updated_at: r.get(19)?,
                })
            },
        )
        .optional()?;
    match row {
        Some(mut state) => {
            heal_workspace_state_conn(conn, &mut state)?;
            Ok(state)
        }
        None => Ok(UserWorkspaceState::default()),
    }
}

/// Upserts a device presence row and prunes the user's oldest rows beyond 20.
///
/// Returns `true` when the result is visible to other devices: a new row, a changed label,
/// form factor, active path or summary, or a pruned row. A `last_seen_at` bump alone
/// returns `false`.
#[allow(clippy::too_many_arguments)]
fn upsert_device_presence_conn(
    conn: &Connection,
    user_id: &str,
    device_id: &str,
    device_label: &str,
    form_factor: DeviceFormFactor,
    active_path: &str,
    active_summary: &str,
    last_seen_at: &str,
    update_activity: bool,
) -> ApiResult<bool> {
    let previous: Option<(String, String, String, String)> = conn
        .query_row(
            "SELECT device_label, form_factor, active_path, active_summary
             FROM user_devices WHERE user_id = ?1 AND device_id = ?2",
            params![user_id, device_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let mut visible_change = match &previous {
        None => true,
        Some((prev_label, prev_form_factor, prev_path, prev_summary)) => {
            let next_form_factor = if form_factor == DeviceFormFactor::Unknown {
                prev_form_factor.as_str()
            } else {
                form_factor.as_str()
            };
            prev_label != device_label
                || prev_form_factor != next_form_factor
                || (update_activity && (prev_path != active_path || prev_summary != active_summary))
        }
    };

    conn.execute(
        "INSERT INTO user_devices (
            user_id, device_id, device_label, form_factor, active_path, active_summary, last_seen_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(user_id, device_id) DO UPDATE SET
            device_label = excluded.device_label,
            form_factor = CASE
                WHEN excluded.form_factor = 'unknown' THEN user_devices.form_factor
                ELSE excluded.form_factor
            END,
            active_path = CASE
                WHEN ?8 != 0 THEN excluded.active_path
                ELSE user_devices.active_path
            END,
            active_summary = CASE
                WHEN ?8 != 0 THEN excluded.active_summary
                ELSE user_devices.active_summary
            END,
            last_seen_at = excluded.last_seen_at",
        params![
            user_id,
            device_id,
            device_label,
            form_factor.as_str(),
            active_path,
            active_summary,
            last_seen_at,
            bool_to_i64(update_activity),
        ],
    )?;

    let pruned = conn.execute(
        "DELETE FROM user_devices
         WHERE user_id = ?1
           AND device_id NOT IN (
               SELECT device_id FROM user_devices
               WHERE user_id = ?1
               ORDER BY last_seen_at DESC, device_id ASC
               LIMIT 20
           )",
        params![user_id],
    )?;
    if pruned > 0 {
        visible_change = true;
    }
    Ok(visible_change)
}

fn next_monotonic_draft_revision(
    conn: &Connection,
    user_id: &str,
    scope: &str,
) -> rusqlite::Result<i64> {
    let draft_rev: Option<i64> = conn
        .query_row(
            "SELECT revision FROM user_drafts WHERE user_id = ?1 AND scope = ?2",
            params![user_id, scope],
            |r| r.get(0),
        )
        .optional()?;
    let tracked_rev: Option<i64> = conn
        .query_row(
            "SELECT revision FROM user_draft_revisions WHERE user_id = ?1 AND scope = ?2",
            params![user_id, scope],
            |r| r.get(0),
        )
        .optional()?;
    let next_rev = draft_rev.unwrap_or(0).max(tracked_rev.unwrap_or(0)) + 1;
    conn.execute(
        "INSERT INTO user_draft_revisions (user_id, scope, revision)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(user_id, scope) DO UPDATE SET
             revision = excluded.revision",
        params![user_id, scope, next_rev],
    )?;
    Ok(next_rev)
}

fn take_pre_migration_backup(
    conn: &Connection,
    db_path: &Path,
    from_version: i64,
    to_version: i64,
) -> anyhow::Result<()> {
    let parent = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let backups_dir = parent.join("backups");
    std::fs::create_dir_all(&backups_dir).with_context(|| {
        format!(
            "Failed to create pre-migration backup directory {}",
            backups_dir.display()
        )
    })?;
    tighten_dir_permissions(&backups_dir);

    let stamp = Utc::now().format("%Y%m%d-%H%M%S");
    let short_id: String = uuid::Uuid::new_v4().to_string().chars().take(6).collect();
    let filename =
        format!("pre-migration-v{from_version}-to-v{to_version}-{stamp}-{short_id}.sqlite");
    let tmp_path = backups_dir.join(format!("{filename}.tmp"));
    let final_path = backups_dir.join(&filename);

    if tmp_path.exists() {
        let _ = std::fs::remove_file(&tmp_path);
    }

    let tmp_str = tmp_path
        .to_str()
        .context("Pre-migration backup path must be valid UTF-8")?;
    if let Err(err) = conn.execute("VACUUM INTO ?1", params![tmp_str]) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).context("Failed to create pre-migration VACUUM INTO backup");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) =
            std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600))
        {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err).context("Failed to restrict pre-migration backup permissions");
        }
    }

    if let Err(err) = std::fs::rename(&tmp_path, &final_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).context("Failed to finalize pre-migration SQLite backup");
    }

    tracing::info!(
        from_version,
        to_version,
        backup = %final_path.display(),
        "Created pre-migration SQLite backup"
    );
    crate::backup::rotate_pre_migration_backups(&backups_dir, PRE_MIGRATION_RETAIN_COUNT);
    Ok(())
}

fn apply_migration_v1(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS users (
            id TEXT PRIMARY KEY,
            username TEXT NOT NULL,
            display_name TEXT NOT NULL,
            is_admin INTEGER NOT NULL DEFAULT 0,
            primary_image_tag TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS sessions (
            token_hash TEXT PRIMARY KEY,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            jf_token_enc BLOB NOT NULL,
            jf_device_id TEXT NOT NULL,
            seerr_cookies_enc BLOB,
            seerr_username TEXT,
            seerr_email TEXT,
            seerr_last_error TEXT,
            created_at TEXT NOT NULL,
            expires_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_sessions_user_id ON sessions(user_id);
        CREATE INDEX IF NOT EXISTS idx_sessions_expires_at ON sessions(expires_at);

        CREATE TABLE IF NOT EXISTS channels (
            slug TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            description TEXT NOT NULL,
            icon TEXT NOT NULL,
            sort_order INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS chat_messages (
            id TEXT PRIMARY KEY,
            channel_slug TEXT NOT NULL REFERENCES channels(slug) ON DELETE CASCADE,
            parent_id TEXT REFERENCES chat_messages(id) ON DELETE CASCADE,
            thread_title TEXT,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            body TEXT NOT NULL,
            media_ref_json TEXT,
            pinned INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL,
            edited_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_chat_messages_channel_created
            ON chat_messages(channel_slug, parent_id, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_chat_messages_parent
            ON chat_messages(parent_id, created_at ASC);
        CREATE INDEX IF NOT EXISTS idx_chat_messages_pinned
            ON chat_messages(channel_slug, pinned, created_at DESC);

        CREATE TABLE IF NOT EXISTS issues (
            id TEXT PRIMARY KEY,
            reporter_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            platform TEXT NOT NULL,
            platform_details TEXT,
            media_kind TEXT NOT NULL,
            media_item_id TEXT,
            media_title TEXT NOT NULL,
            media_detail TEXT,
            symptom TEXT,
            summary TEXT NOT NULL,
            description TEXT NOT NULL,
            severity TEXT NOT NULL DEFAULT 'normal',
            status TEXT NOT NULL DEFAULT 'open',
            admin_note TEXT,
            resolved_by TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_issues_status_created
            ON issues(status, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_issues_reporter
            ON issues(reporter_id);
        CREATE INDEX IF NOT EXISTS idx_issues_updated
            ON issues(updated_at DESC);

        CREATE TABLE IF NOT EXISTS issue_votes (
            issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            created_at TEXT NOT NULL,
            PRIMARY KEY (issue_id, user_id)
        );
        CREATE INDEX IF NOT EXISTS idx_issue_votes_issue
            ON issue_votes(issue_id);

        CREATE TABLE IF NOT EXISTS issue_comments (
            id TEXT PRIMARY KEY,
            issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            body TEXT NOT NULL,
            is_status_note INTEGER NOT NULL DEFAULT 0,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_issue_comments_issue
            ON issue_comments(issue_id, created_at ASC);

        CREATE TABLE IF NOT EXISTS announcements (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            body TEXT NOT NULL DEFAULT '',
            tone TEXT NOT NULL DEFAULT 'info',
            author_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            active INTEGER NOT NULL DEFAULT 1,
            expires_at TEXT,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_announcements_active_created
            ON announcements(active, created_at DESC);

        CREATE TABLE IF NOT EXISTS announcement_dismissals (
            announcement_id TEXT NOT NULL REFERENCES announcements(id) ON DELETE CASCADE,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            dismissed_at TEXT NOT NULL,
            PRIMARY KEY (announcement_id, user_id)
        );

        CREATE TABLE IF NOT EXISTS notifications (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            kind TEXT NOT NULL,
            title TEXT NOT NULL,
            body TEXT NOT NULL,
            link_path TEXT NOT NULL,
            actor_id TEXT REFERENCES users(id) ON DELETE SET NULL,
            read_at TEXT,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_notifications_user_created
            ON notifications(user_id, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_notifications_user_unread
            ON notifications(user_id, read_at);

        CREATE TABLE IF NOT EXISTS chat_reactions (
            message_id TEXT NOT NULL REFERENCES chat_messages(id) ON DELETE CASCADE,
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            reaction TEXT NOT NULL,
            created_at TEXT NOT NULL,
            PRIMARY KEY (message_id, user_id, reaction)
        );
        CREATE INDEX IF NOT EXISTS idx_chat_reactions_message
            ON chat_reactions(message_id, reaction);

        CREATE TABLE IF NOT EXISTS channel_read_state (
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            channel_slug TEXT NOT NULL REFERENCES channels(slug) ON DELETE CASCADE,
            last_read_message_id TEXT,
            last_read_at TEXT NOT NULL,
            PRIMARY KEY (user_id, channel_slug)
        );

        CREATE TABLE IF NOT EXISTS user_mutes (
            user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
            muted_until TEXT NOT NULL,
            reason TEXT,
            muted_by TEXT NOT NULL REFERENCES users(id),
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_user_mutes_until
            ON user_mutes(muted_until);

        CREATE TABLE IF NOT EXISTS admin_audit_log (
            id TEXT PRIMARY KEY,
            actor_id TEXT,
            actor_name TEXT NOT NULL,
            action TEXT NOT NULL,
            target_type TEXT NOT NULL,
            target_id TEXT NOT NULL,
            summary TEXT NOT NULL,
            metadata_json TEXT,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_admin_audit_created
            ON admin_audit_log(created_at DESC);

        CREATE TABLE IF NOT EXISTS user_workspace_state (
            user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
            revision INTEGER NOT NULL DEFAULT 0,
            last_path TEXT NOT NULL DEFAULT '/',
            last_activity_summary TEXT NOT NULL DEFAULT 'Home',
            last_device_id TEXT NOT NULL DEFAULT '',
            last_device_label TEXT NOT NULL DEFAULT '',
            theme TEXT NOT NULL DEFAULT 'dark',
            text_size TEXT NOT NULL DEFAULT 'normal',
            home_search_query TEXT NOT NULL DEFAULT '',
            home_search_kind TEXT NOT NULL DEFAULT '',
            discuss_channel TEXT NOT NULL DEFAULT 'tv',
            discuss_thread_id TEXT,
            issues_status_filter TEXT NOT NULL DEFAULT '',
            issues_media_filter TEXT NOT NULL DEFAULT '',
            issues_platform_filter TEXT NOT NULL DEFAULT '',
            issues_sort TEXT NOT NULL DEFAULT 'newest',
            issues_mine_only INTEGER NOT NULL DEFAULT 0,
            issues_search_query TEXT NOT NULL DEFAULT '',
            issues_detail_id TEXT,
            follow_live_devices INTEGER NOT NULL DEFAULT 0,
            updated_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS user_drafts (
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            scope TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            updated_by_device_id TEXT NOT NULL,
            updated_by_device_label TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 1,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (user_id, scope)
        );
        CREATE INDEX IF NOT EXISTS idx_user_drafts_user_updated
            ON user_drafts(user_id, updated_at DESC);

        CREATE TABLE IF NOT EXISTS user_devices (
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            device_id TEXT NOT NULL,
            device_label TEXT NOT NULL,
            form_factor TEXT NOT NULL DEFAULT 'unknown',
            active_path TEXT NOT NULL DEFAULT '/',
            active_summary TEXT NOT NULL DEFAULT 'Home',
            last_seen_at TEXT NOT NULL,
            PRIMARY KEY (user_id, device_id)
        );
        CREATE INDEX IF NOT EXISTS idx_user_devices_user_seen
            ON user_devices(user_id, last_seen_at DESC);
        ",
    )
    .context("Failed to apply migration v1 baseline schema")?;

    ensure_column(conn, "issues", "playback_snapshot_json", "TEXT")?;
    ensure_column(conn, "issues", "screenshot_path", "TEXT")?;
    ensure_column(conn, "issues", "screenshot_mime", "TEXT")?;
    ensure_column(conn, "issues", "screenshot_bytes", "INTEGER")?;
    ensure_column(conn, "issues", "merged_into_id", "TEXT")?;
    ensure_column(conn, "issues", "alert_vote_notified_at", "TEXT")?;
    Ok(())
}

fn apply_migration_v2(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_issues_created
            ON issues(created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_issues_media_item
            ON issues(media_item_id);
        CREATE INDEX IF NOT EXISTS idx_issues_merged_into
            ON issues(merged_into_id);
        CREATE INDEX IF NOT EXISTS idx_chat_messages_user_created
            ON chat_messages(user_id, created_at DESC);
        ",
    )
    .context("Failed to apply migration v2 performance indexes")?;
    Ok(())
}

fn apply_migration_v3(conn: &Connection) -> anyhow::Result<()> {
    ensure_column(conn, "issues", "alert_outage_notified_at", "TEXT")?;
    ensure_column(
        conn,
        "issues",
        "alert_vote_pending",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(
        conn,
        "issues",
        "alert_vote_attempts",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    ensure_column(conn, "issues", "alert_vote_next_retry_at", "TEXT")?;
    conn.execute_batch(
        "
        CREATE INDEX IF NOT EXISTS idx_issues_alert_vote_pending
            ON issues(alert_vote_pending, alert_vote_next_retry_at)
            WHERE alert_vote_pending = 1;
        ",
    )
    .context("Failed to apply migration v3 alert reliability index")?;
    Ok(())
}

fn apply_migration_v4(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS user_draft_revisions (
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            scope TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (user_id, scope)
        );
        INSERT OR IGNORE INTO user_draft_revisions (user_id, scope, revision)
        SELECT user_id, scope, revision FROM user_drafts;
        ",
    )
    .context("Failed to apply migration v4 draft revisions table")?;
    Ok(())
}

fn apply_migration_v5(conn: &Connection) -> anyhow::Result<()> {
    ensure_column(conn, "sessions", "last_seen_at", "TEXT")?;
    ensure_column(conn, "sessions", "user_agent", "TEXT")?;
    ensure_column(conn, "sessions", "ip_prefix", "TEXT")?;
    conn.execute_batch("UPDATE sessions SET last_seen_at = created_at WHERE last_seen_at IS NULL;")
        .context("Failed to backfill sessions.last_seen_at in migration v5")?;
    Ok(())
}

fn apply_migration_moderation(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS message_reports (
            id TEXT PRIMARY KEY,
            message_id TEXT NOT NULL,
            channel_slug TEXT NOT NULL,
            author_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            message_excerpt TEXT NOT NULL,
            reporter_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            reason TEXT NOT NULL,
            note TEXT,
            status TEXT NOT NULL DEFAULT 'open',
            resolution_action TEXT,
            resolved_by TEXT REFERENCES users(id) ON DELETE SET NULL,
            resolved_at TEXT,
            created_at TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_message_reports_open_unique
            ON message_reports(message_id, reporter_id)
            WHERE status = 'open';
        CREATE INDEX IF NOT EXISTS idx_message_reports_status_created
            ON message_reports(status, created_at DESC);
        CREATE INDEX IF NOT EXISTS idx_message_reports_message_status
            ON message_reports(message_id, status);

        CREATE TABLE IF NOT EXISTS user_bans (
            user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
            reason TEXT NOT NULL,
            banned_until TEXT,
            banned_by TEXT REFERENCES users(id) ON DELETE SET NULL,
            created_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_user_bans_until
            ON user_bans(banned_until)
            WHERE banned_until IS NOT NULL;
        ",
    )
    .context("Failed to apply moderation schema migration (message_reports, user_bans)")?;
    Ok(())
}

fn table_exists(conn: &Connection, table: &str) -> anyhow::Result<bool> {
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            params![table],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    Ok(exists)
}

fn apply_migration_account(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS user_notification_prefs (
            user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
            kind TEXT NOT NULL,
            in_app INTEGER NOT NULL DEFAULT 1,
            updated_at TEXT NOT NULL,
            PRIMARY KEY (user_id, kind)
        );
        ",
    )
    .context("Failed to create user_notification_prefs table in account migration")?;

    if table_exists(conn, "notifications")? {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_notifications_read_created
                ON notifications(read_at, created_at);",
        )
        .context("Failed to create idx_notifications_read_created")?;
    }
    if table_exists(conn, "user_drafts")? {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_user_drafts_updated
                ON user_drafts(updated_at);",
        )
        .context("Failed to create idx_user_drafts_updated")?;
    }
    if table_exists(conn, "user_devices")? {
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_user_devices_seen
                ON user_devices(last_seen_at);",
        )
        .context("Failed to create idx_user_devices_seen")?;
    }

    let now = now_iso();
    conn.execute(
        "INSERT OR IGNORE INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
         VALUES (?1, 'former-member', ?2, 0, NULL, ?3, ?3)",
        params![FORMER_MEMBER_USER_ID, FORMER_MEMBER_DISPLAY_NAME, now],
    )
    .context("Failed to seed Former member tombstone user in account migration")?;
    Ok(())
}

fn apply_migration_ops(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "
        CREATE TABLE IF NOT EXISTS alert_outbox (
            id TEXT PRIMARY KEY,
            event_kind TEXT NOT NULL,
            channel TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            dedupe_key TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            attempts INTEGER NOT NULL DEFAULT 0,
            next_attempt_at TEXT NOT NULL,
            last_error TEXT,
            created_at TEXT NOT NULL,
            delivered_at TEXT
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_alert_outbox_pending_dedupe
            ON alert_outbox(dedupe_key)
            WHERE status = 'pending';
        CREATE INDEX IF NOT EXISTS idx_alert_outbox_due
            ON alert_outbox(status, next_attempt_at)
            WHERE status = 'pending';
        CREATE INDEX IF NOT EXISTS idx_alert_outbox_delivered_at
            ON alert_outbox(delivered_at)
            WHERE status = 'delivered';
        CREATE INDEX IF NOT EXISTS idx_alert_outbox_failed_created
            ON alert_outbox(status, next_attempt_at DESC)
            WHERE status = 'failed';
        ",
    )
    .context("Failed to create alert_outbox table in migration v8 (ops)")?;

    // Migrate any pending legacy vote-threshold alert retries onto alert_outbox
    // when the `issues` table exists with the v3 `alert_vote_pending` column.
    let has_vote_pending_col: bool = conn
        .prepare("PRAGMA table_info(issues)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .any(|col| col == "alert_vote_pending");

    if !has_vote_pending_col {
        return Ok(());
    }

    let pending_votes: Vec<(String, i64, Option<String>, String)> = {
        let mut stmt = conn.prepare(
            "SELECT id, alert_vote_attempts, alert_vote_next_retry_at,
                    COALESCE(alert_vote_notified_at, updated_at, created_at)
             FROM issues
             WHERE alert_vote_pending = 1",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };

    let now = now_iso();
    for (issue_id, attempts, next_retry_at, created_at) in &pending_votes {
        let payload_json = serde_json::json!({
            "kind": "migrated_vote_threshold",
            "issue_id": issue_id,
        })
        .to_string();
        let dedupe_key = format!("vote_threshold:{issue_id}:all");
        let next_at = next_retry_at.as_deref().unwrap_or(&now);
        conn.execute(
            "INSERT OR IGNORE INTO alert_outbox (
                id, event_kind, channel, payload_json, dedupe_key,
                status, attempts, next_attempt_at, last_error, created_at, delivered_at
             ) VALUES (?1, 'vote_threshold', 'all', ?2, ?3, 'pending', ?4, ?5, NULL, ?6, NULL)",
            params![
                uuid::Uuid::new_v4().to_string(),
                payload_json,
                dedupe_key,
                (*attempts).max(0),
                next_at,
                created_at,
            ],
        )
        .context("Failed to migrate pending vote-threshold alert to alert_outbox")?;
    }

    if !pending_votes.is_empty() {
        conn.execute(
            "UPDATE issues
             SET alert_vote_pending = 0,
                 alert_vote_next_retry_at = NULL
             WHERE alert_vote_pending = 1",
            [],
        )
        .context("Failed to clear legacy alert_vote_pending flags after migration")?;
    }

    Ok(())
}

fn merged_conflict_tx(conn: &Connection, target_id: &str, action: &str) -> ApiResult<ApiError> {
    let target_summary: Option<String> = conn
        .query_row(
            "SELECT summary FROM issues WHERE id = ?1",
            params![target_id],
            |r| r.get(0),
        )
        .optional()?;
    let msg = match target_summary {
        Some(summary) => {
            format!("Cannot {action} on a merged issue — merged into #{target_id} ({summary}).")
        }
        None => format!("Cannot {action} on a merged issue — merged into #{target_id}."),
    };
    Ok(ApiError::Conflict(msg))
}

fn get_open_report_batch_by_report_id_tx(
    conn: &Connection,
    report_id: &str,
) -> ApiResult<Option<OpenReportBatch>> {
    let row: Option<(String, String, String, UserSummary)> = conn
        .query_row(
            "SELECT
                r.message_id,
                r.channel_slug,
                r.status,
                au.id, au.username, au.display_name, au.is_admin, au.primary_image_tag
             FROM message_reports r
             JOIN users au ON au.id = r.author_id
             WHERE r.id = ?1",
            params![report_id],
            |r| {
                let author = build_user_summary(
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get::<_, i64>(6)? != 0,
                    r.get(7)?,
                );
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, author))
            },
        )
        .optional()?;

    let Some((message_id, channel_slug, status, author)) = row else {
        return Ok(None);
    };
    if status != "open" {
        return Err(ApiError::Conflict(
            "This report has already been resolved.".into(),
        ));
    }

    let mut stmt = conn.prepare(
        "SELECT DISTINCT reporter_id
         FROM message_reports
         WHERE message_id = ?1 AND status = 'open'",
    )?;
    let reporter_ids: Vec<String> = stmt
        .query_map(params![message_id], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    let open_report_count = reporter_ids.len();

    Ok(Some(OpenReportBatch {
        message_id,
        channel_slug,
        author,
        reporter_ids,
        open_report_count,
    }))
}

fn resolve_open_reports_for_message_tx(
    conn: &Connection,
    message_id: &str,
    action: ReportResolveAction,
    resolved_by: &str,
    now: &str,
) -> ApiResult<usize> {
    let changed = conn.execute(
        "UPDATE message_reports
         SET status = 'resolved',
             resolution_action = ?1,
             resolved_by = ?2,
             resolved_at = ?3
         WHERE message_id = ?4 AND status = 'open'",
        params![action.as_str(), resolved_by, now, message_id],
    )?;
    Ok(changed)
}

#[allow(clippy::too_many_arguments)]
fn insert_audit_tx(
    conn: &Connection,
    actor: Option<&UserSummary>,
    action: &str,
    target_type: &str,
    target_id: &str,
    summary: &str,
    metadata: Option<&serde_json::Value>,
    now: &str,
) -> ApiResult<()> {
    let id = uuid::Uuid::new_v4().to_string();
    let actor_id = actor.map(|a| a.id.as_str());
    let actor_name = actor.map(|a| a.display_name.as_str()).unwrap_or("System");
    let meta_json = metadata.and_then(|v| serde_json::to_string(v).ok());
    conn.execute(
        "INSERT INTO admin_audit_log
            (id, actor_id, actor_name, action, target_type, target_id, summary, metadata_json, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id,
            actor_id,
            actor_name,
            action,
            target_type,
            target_id,
            summary,
            meta_json,
            now
        ],
    )?;
    Ok(())
}

fn map_alert_outbox_row(row: &Row<'_>) -> rusqlite::Result<AlertOutboxRow> {
    Ok(AlertOutboxRow {
        id: row.get(0)?,
        event_kind: row.get(1)?,
        channel: row.get(2)?,
        payload_json: row.get(3)?,
        dedupe_key: row.get(4)?,
        status: row.get(5)?,
        attempts: row.get(6)?,
        next_attempt_at: row.get(7)?,
        last_error: row.get(8)?,
        created_at: row.get(9)?,
        delivered_at: row.get(10)?,
    })
}

fn apply_migration_channels(conn: &Connection) -> anyhow::Result<()> {
    ensure_column(conn, "channels", "icon", "TEXT NOT NULL DEFAULT ''")?;
    ensure_column(conn, "channels", "sort_order", "INTEGER NOT NULL DEFAULT 0")?;
    ensure_column(conn, "channels", "archived_at", "TEXT")?;
    ensure_column(conn, "channels", "created_by", "TEXT")?;

    for (slug, _name, _description, icon, sort_order) in DEFAULT_CHANNELS {
        conn.execute(
            "UPDATE channels
             SET sort_order = CASE WHEN sort_order <= 0 THEN ?1 ELSE sort_order END,
                 icon = CASE WHEN TRIM(COALESCE(icon, '')) = '' THEN ?2 ELSE icon END
             WHERE slug = ?3",
            params![sort_order, icon, slug],
        )
        .context("Failed to backfill seeded channel metadata in migration v9")?;
    }

    conn.execute_batch(
        "UPDATE channels SET icon = 'hash' WHERE TRIM(COALESCE(icon, '')) = '';
         CREATE INDEX IF NOT EXISTS idx_channels_active_order
             ON channels(archived_at, sort_order, slug);",
    )
    .context("Failed to finalize channels backfill and index in migration v9")?;
    Ok(())
}

fn apply_migration_updater_settings(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS app_settings (
             key TEXT PRIMARY KEY,
             value TEXT NOT NULL,
             updated_at TEXT NOT NULL,
             updated_by TEXT
         );
         CREATE TABLE IF NOT EXISTS schema_meta (
             id INTEGER PRIMARY KEY CHECK (id = 1),
             schema_version INTEGER NOT NULL,
             min_reader_version INTEGER NOT NULL,
             updated_at TEXT NOT NULL
         );",
    )
    .context("Failed to create app_settings and schema_meta tables in migration v10")?;

    upsert_schema_meta(conn)?;
    Ok(())
}

fn apply_migration_fts5(conn: &Connection) -> anyhow::Result<()> {
    if table_exists(conn, "chat_messages")? {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS chat_messages_fts USING fts5(
                 body,
                 thread_title,
                 media_ref_json,
                 content='chat_messages',
                 content_rowid='rowid',
                 prefix='2 3',
                 tokenize='unicode61 remove_diacritics 2'
             );
             CREATE TRIGGER IF NOT EXISTS chat_messages_fts_ai
             AFTER INSERT ON chat_messages BEGIN
                 INSERT INTO chat_messages_fts(rowid, body, thread_title, media_ref_json)
                 VALUES (new.rowid, new.body, new.thread_title, new.media_ref_json);
             END;
             CREATE TRIGGER IF NOT EXISTS chat_messages_fts_ad
             AFTER DELETE ON chat_messages BEGIN
                 INSERT INTO chat_messages_fts(chat_messages_fts, rowid, body, thread_title, media_ref_json)
                 VALUES ('delete', old.rowid, old.body, old.thread_title, old.media_ref_json);
             END;
             CREATE TRIGGER IF NOT EXISTS chat_messages_fts_au
             AFTER UPDATE OF body, thread_title, media_ref_json ON chat_messages BEGIN
                 INSERT INTO chat_messages_fts(chat_messages_fts, rowid, body, thread_title, media_ref_json)
                 VALUES ('delete', old.rowid, old.body, old.thread_title, old.media_ref_json);
                 INSERT INTO chat_messages_fts(rowid, body, thread_title, media_ref_json)
                 VALUES (new.rowid, new.body, new.thread_title, new.media_ref_json);
             END;
             INSERT INTO chat_messages_fts(chat_messages_fts) VALUES('rebuild');",
        )
        .context("Failed to create and backfill chat_messages_fts in migration v11")?;
    }

    if table_exists(conn, "issues")? {
        conn.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS issues_fts USING fts5(
                 summary,
                 media_title,
                 media_detail,
                 symptom,
                 description,
                 platform_details,
                 content='issues',
                 content_rowid='rowid',
                 prefix='2 3',
                 tokenize='unicode61 remove_diacritics 2'
             );
             CREATE TRIGGER IF NOT EXISTS issues_fts_ai
             AFTER INSERT ON issues BEGIN
                 INSERT INTO issues_fts(rowid, summary, media_title, media_detail, symptom, description, platform_details)
                 VALUES (new.rowid, new.summary, new.media_title, new.media_detail, new.symptom, new.description, new.platform_details);
             END;
             CREATE TRIGGER IF NOT EXISTS issues_fts_ad
             AFTER DELETE ON issues BEGIN
                 INSERT INTO issues_fts(issues_fts, rowid, summary, media_title, media_detail, symptom, description, platform_details)
                 VALUES ('delete', old.rowid, old.summary, old.media_title, old.media_detail, old.symptom, old.description, old.platform_details);
             END;
             CREATE TRIGGER IF NOT EXISTS issues_fts_au
             AFTER UPDATE OF summary, media_title, media_detail, symptom, description, platform_details ON issues BEGIN
                 INSERT INTO issues_fts(issues_fts, rowid, summary, media_title, media_detail, symptom, description, platform_details)
                 VALUES ('delete', old.rowid, old.summary, old.media_title, old.media_detail, old.symptom, old.description, old.platform_details);
                 INSERT INTO issues_fts(rowid, summary, media_title, media_detail, symptom, description, platform_details)
                 VALUES (new.rowid, new.summary, new.media_title, new.media_detail, new.symptom, new.description, new.platform_details);
             END;
             INSERT INTO issues_fts(issues_fts) VALUES('rebuild');",
        )
        .context("Failed to create and backfill issues_fts in migration v11")?;
    }
    Ok(())
}

fn count_web_push_subscriptions_on(conn: &Connection, user_id: &str) -> rusqlite::Result<usize> {
    let count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM web_push_subscriptions WHERE user_id = ?1",
        params![user_id],
        |row| row.get(0),
    )?;
    Ok(usize::try_from(count).unwrap_or(0))
}

fn apply_migration_web_push(conn: &Connection) -> anyhow::Result<()> {
    if table_exists(conn, "users")? {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS web_push_subscriptions (
                 id TEXT PRIMARY KEY,
                 user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                 endpoint_hash TEXT NOT NULL UNIQUE,
                 endpoint_enc BLOB NOT NULL,
                 p256dh_enc BLOB NOT NULL,
                 auth_enc BLOB NOT NULL,
                 user_agent TEXT,
                 created_at TEXT NOT NULL,
                 last_used_at TEXT
             );
             CREATE INDEX IF NOT EXISTS idx_web_push_subscriptions_user
                 ON web_push_subscriptions(user_id);",
        )
        .context("Failed to create web_push_subscriptions table in migration v12")?;
    }
    Ok(())
}

fn apply_migration_seerr_user_links(conn: &Connection) -> anyhow::Result<()> {
    if table_exists(conn, "users")? {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS seerr_user_links (
                 mchub_user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
                 seerr_user_id INTEGER,
                 seerr_username TEXT,
                 seerr_email TEXT,
                 jellyfin_user_id TEXT,
                 updated_at TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_seerr_user_links_seerr_id
                 ON seerr_user_links(seerr_user_id);
             CREATE INDEX IF NOT EXISTS idx_seerr_user_links_username
                 ON seerr_user_links(LOWER(seerr_username));
             CREATE INDEX IF NOT EXISTS idx_seerr_user_links_email
                 ON seerr_user_links(LOWER(seerr_email));",
        )
        .context("Failed to create seerr_user_links table in migration v13")?;
    }
    Ok(())
}

fn apply_migration_player_prefs(conn: &Connection) -> anyhow::Result<()> {
    if table_exists(conn, "user_workspace_state")? {
        ensure_column(conn, "user_workspace_state", "player_prefs_json", "TEXT")?;
    }
    Ok(())
}

fn apply_migration_tube(conn: &Connection) -> anyhow::Result<()> {
    if table_exists(conn, "users")? {
        ensure_column(conn, "users", "tube_enabled", "INTEGER NOT NULL DEFAULT 1")?;
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS tube_subscriptions (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             channel_id TEXT NOT NULL,
             channel_name TEXT NOT NULL DEFAULT '',
             channel_handle TEXT,
             channel_avatar_url TEXT,
             verified INTEGER NOT NULL DEFAULT 0,
             notify INTEGER NOT NULL DEFAULT 0,
             created_at TEXT NOT NULL,
             PRIMARY KEY (user_id, channel_id)
         );
         CREATE INDEX IF NOT EXISTS idx_tube_subs_channel
             ON tube_subscriptions(channel_id);

         CREATE TABLE IF NOT EXISTS tube_channel_groups (
             id TEXT PRIMARY KEY,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             name TEXT NOT NULL,
             sort_order INTEGER NOT NULL DEFAULT 0,
             created_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_tube_groups_user
             ON tube_channel_groups(user_id, sort_order);

         CREATE TABLE IF NOT EXISTS tube_channel_group_members (
             group_id TEXT NOT NULL REFERENCES tube_channel_groups(id) ON DELETE CASCADE,
             channel_id TEXT NOT NULL,
             PRIMARY KEY (group_id, channel_id)
         );

         CREATE TABLE IF NOT EXISTS tube_watch (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             video_id TEXT NOT NULL,
             position_secs REAL NOT NULL DEFAULT 0,
             duration_secs REAL NOT NULL DEFAULT 0,
             completed INTEGER NOT NULL DEFAULT 0,
             title TEXT NOT NULL DEFAULT '',
             channel_id TEXT NOT NULL DEFAULT '',
             channel_name TEXT NOT NULL DEFAULT '',
             watched_at TEXT NOT NULL,
             updated_by_device_id TEXT NOT NULL DEFAULT '',
             PRIMARY KEY (user_id, video_id)
         );
         CREATE INDEX IF NOT EXISTS idx_tube_watch_user_recent
             ON tube_watch(user_id, watched_at DESC);

         CREATE TABLE IF NOT EXISTS tube_playlists (
             id TEXT PRIMARY KEY,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             kind TEXT NOT NULL DEFAULT 'user' CHECK (kind IN ('user', 'watch_later', 'liked')),
             title TEXT NOT NULL,
             description TEXT NOT NULL DEFAULT '',
             item_count INTEGER NOT NULL DEFAULT 0,
             revision INTEGER NOT NULL DEFAULT 1,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         CREATE UNIQUE INDEX IF NOT EXISTS idx_tube_playlists_singleton
             ON tube_playlists(user_id, kind) WHERE kind <> 'user';
         CREATE INDEX IF NOT EXISTS idx_tube_playlists_user
             ON tube_playlists(user_id, updated_at DESC);

         CREATE TABLE IF NOT EXISTS tube_playlist_items (
             playlist_id TEXT NOT NULL REFERENCES tube_playlists(id) ON DELETE CASCADE,
             video_id TEXT NOT NULL,
             sort_key INTEGER NOT NULL,
             title TEXT NOT NULL DEFAULT '',
             channel_id TEXT NOT NULL DEFAULT '',
             channel_name TEXT NOT NULL DEFAULT '',
             duration_secs INTEGER,
             added_at TEXT NOT NULL,
             PRIMARY KEY (playlist_id, video_id)
         );
         CREATE INDEX IF NOT EXISTS idx_tube_playlist_items_order
             ON tube_playlist_items(playlist_id, sort_key ASC);

         CREATE TABLE IF NOT EXISTS tube_saved_remote_playlists (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             playlist_id TEXT NOT NULL,
             title TEXT NOT NULL DEFAULT '',
             channel_id TEXT,
             channel_name TEXT,
             thumbnail_url TEXT,
             video_count INTEGER,
             saved_at TEXT NOT NULL,
             PRIMARY KEY (user_id, playlist_id)
         );

         CREATE TABLE IF NOT EXISTS tube_prefs (
             user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
             prefs_json TEXT NOT NULL,
             revision INTEGER NOT NULL DEFAULT 1,
             updated_at TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS tube_archive_jobs (
             id TEXT PRIMARY KEY,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             video_id TEXT NOT NULL,
             title TEXT NOT NULL,
             channel_name TEXT NOT NULL DEFAULT '',
             status TEXT NOT NULL DEFAULT 'queued' CHECK (status IN ('queued', 'running', 'completed', 'failed')),
             detail TEXT,
             output_path TEXT,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_tube_archive_user
             ON tube_archive_jobs(user_id, created_at DESC);",
    )
    .context("Failed to create tube tables in migration v15")?;
    Ok(())
}

fn apply_migration_tube_import_review(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS tube_import_reviews (
             user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
             review_id TEXT NOT NULL,
             select_topic INTEGER NOT NULL,
             select_artist INTEGER NOT NULL,
             select_other INTEGER NOT NULL,
             select_unchecked INTEGER NOT NULL,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS tube_import_review_items (
             user_id TEXT NOT NULL
                 REFERENCES tube_import_reviews(user_id) ON DELETE CASCADE,
             position INTEGER NOT NULL,
             channel_id TEXT NOT NULL,
             name TEXT NOT NULL DEFAULT '',
             handle TEXT,
             is_topic INTEGER NOT NULL DEFAULT 0,
             selected INTEGER,
             PRIMARY KEY (user_id, channel_id)
         );",
    )
    .context("Failed to create tube import review tables in migration v16")?;
    Ok(())
}

/// What "For you" learns from, beyond watch history and likes. Times are unix seconds.
fn apply_migration_tube_signals(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS tube_signals (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             video_id TEXT NOT NULL,
             channel_id TEXT NOT NULL DEFAULT '',
             title TEXT NOT NULL DEFAULT '',
             kind TEXT NOT NULL DEFAULT 'video',
             duration_secs INTEGER,
             views INTEGER,
             published_at INTEGER,
             shown_count INTEGER NOT NULL DEFAULT 0,
             last_shown_at INTEGER,
             opened_at INTEGER,
             best_fraction REAL NOT NULL DEFAULT 0,
             best_secs REAL NOT NULL DEFAULT 0,
             watched_at INTEGER,
             rejected_at INTEGER,
             related_at INTEGER,
             updated_at INTEGER NOT NULL,
             PRIMARY KEY (user_id, video_id)
         );
         CREATE INDEX IF NOT EXISTS idx_tube_signals_user_updated
             ON tube_signals(user_id, updated_at DESC);
         CREATE INDEX IF NOT EXISTS idx_tube_signals_rejected
             ON tube_signals(user_id, rejected_at DESC) WHERE rejected_at IS NOT NULL;

         CREATE TABLE IF NOT EXISTS tube_offers (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             offered_at INTEGER NOT NULL,
             video_id TEXT NOT NULL,
             beside TEXT NOT NULL DEFAULT '',
             taste INTEGER NOT NULL,
             prediction TEXT NOT NULL,
             picked_at INTEGER,
             enjoyed REAL,
             PRIMARY KEY (user_id, offered_at, video_id, beside)
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS idx_tube_offers_video
             ON tube_offers(user_id, video_id, offered_at);

         CREATE TABLE IF NOT EXISTS tube_taste_resets (
             user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
             reset_at INTEGER NOT NULL
         );

         CREATE INDEX IF NOT EXISTS idx_tube_watch_finished
             ON tube_watch(watched_at) WHERE completed = 1;",
    )
    .context("Failed to create tube signal tables in migration v17")?;
    Ok(())
}

fn apply_migration_music(conn: &Connection) -> anyhow::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS music_artists (
             id TEXT PRIMARY KEY,
             name TEXT NOT NULL,
             sort_name TEXT NOT NULL DEFAULT '',
             art_url TEXT,
             updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_music_artists_sort
             ON music_artists(sort_name);

         CREATE TABLE IF NOT EXISTS music_albums (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             sort_title TEXT NOT NULL DEFAULT '',
             kind TEXT NOT NULL DEFAULT 'album'
                 CHECK (kind IN ('album', 'single', 'ep', 'compilation')),
             year INTEGER,
             art_url TEXT,
             audio_playlist_id TEXT,
             track_count INTEGER,
             is_compilation INTEGER NOT NULL DEFAULT 0,
             primary_artist TEXT NOT NULL DEFAULT '',
             sort_artist TEXT NOT NULL DEFAULT '',
             updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_music_albums_sort
             ON music_albums(sort_title);
         CREATE INDEX IF NOT EXISTS idx_music_albums_artist
             ON music_albums(sort_artist);

         CREATE TABLE IF NOT EXISTS music_tracks (
             id TEXT PRIMARY KEY,
             title TEXT NOT NULL,
             sort_title TEXT NOT NULL DEFAULT '',
             sort_artist TEXT NOT NULL DEFAULT '',
             album_id TEXT REFERENCES music_albums(id) ON DELETE SET NULL,
             disc_no INTEGER,
             track_no INTEGER,
             duration_ms INTEGER,
             explicit INTEGER NOT NULL DEFAULT 0,
             year INTEGER,
             genre TEXT,
             composer TEXT,
             art_url TEXT,
             unavailable_at TEXT,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_music_tracks_album
             ON music_tracks(album_id, disc_no, track_no);
         CREATE INDEX IF NOT EXISTS idx_music_tracks_sort
             ON music_tracks(sort_title);

         CREATE TABLE IF NOT EXISTS music_track_sources (
             video_id TEXT PRIMARY KEY,
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             kind TEXT NOT NULL DEFAULT 'atv'
                 CHECK (kind IN ('atv', 'omv', 'ugc')),
             duration_ms INTEGER,
             is_primary INTEGER NOT NULL DEFAULT 0,
             checked_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_music_track_sources_track
             ON music_track_sources(track_id, is_primary DESC);

         CREATE TABLE IF NOT EXISTS music_track_artists (
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             position INTEGER NOT NULL,
             artist_id TEXT REFERENCES music_artists(id) ON DELETE SET NULL,
             name TEXT NOT NULL,
             role TEXT NOT NULL DEFAULT 'primary',
             PRIMARY KEY (track_id, position)
         );
         CREATE INDEX IF NOT EXISTS idx_music_track_artists_artist
             ON music_track_artists(artist_id);

         CREATE TABLE IF NOT EXISTS music_library_tracks (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             added_at TEXT NOT NULL,
             PRIMARY KEY (user_id, track_id)
         );
         CREATE INDEX IF NOT EXISTS idx_music_lib_tracks_recent
             ON music_library_tracks(user_id, added_at DESC);
         CREATE INDEX IF NOT EXISTS idx_music_lib_tracks_track
             ON music_library_tracks(track_id);

         CREATE TABLE IF NOT EXISTS music_library_albums (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             album_id TEXT NOT NULL REFERENCES music_albums(id) ON DELETE CASCADE,
             added_at TEXT NOT NULL,
             PRIMARY KEY (user_id, album_id)
         );
         CREATE INDEX IF NOT EXISTS idx_music_lib_albums_recent
             ON music_library_albums(user_id, added_at DESC);

         CREATE TABLE IF NOT EXISTS music_library_artists (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             artist_id TEXT NOT NULL REFERENCES music_artists(id) ON DELETE CASCADE,
             added_at TEXT NOT NULL,
             PRIMARY KEY (user_id, artist_id)
         );
         CREATE INDEX IF NOT EXISTS idx_music_lib_artists_recent
             ON music_library_artists(user_id, added_at DESC);

         CREATE TABLE IF NOT EXISTS music_track_user (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             favorite INTEGER NOT NULL DEFAULT 0,
             favorited_at TEXT,
             rating INTEGER CHECK (rating IS NULL OR (rating >= 1 AND rating <= 5)),
             hidden INTEGER NOT NULL DEFAULT 0,
             play_count INTEGER NOT NULL DEFAULT 0,
             skip_count INTEGER NOT NULL DEFAULT 0,
             last_played_at TEXT,
             title_override TEXT,
             artist_override TEXT,
             album_override TEXT,
             genre_override TEXT,
             composer_override TEXT,
             year_override INTEGER,
             disc_no_override INTEGER,
             track_no_override INTEGER,
             PRIMARY KEY (user_id, track_id)
         );
         CREATE INDEX IF NOT EXISTS idx_music_track_user_fav
             ON music_track_user(user_id, favorite, favorited_at DESC);

         CREATE TABLE IF NOT EXISTS music_entity_user (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             kind TEXT NOT NULL CHECK (kind IN ('album', 'artist')),
             id TEXT NOT NULL,
             favorite INTEGER NOT NULL DEFAULT 0,
             favorited_at TEXT,
             PRIMARY KEY (user_id, kind, id)
         );

         CREATE TABLE IF NOT EXISTS music_playlist_folders (
             id TEXT PRIMARY KEY,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             parent_id TEXT REFERENCES music_playlist_folders(id) ON DELETE SET NULL,
             title TEXT NOT NULL,
             sort_key INTEGER NOT NULL DEFAULT 0,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_music_folders_user
             ON music_playlist_folders(user_id, parent_id, sort_key ASC);

         CREATE TABLE IF NOT EXISTS music_playlists (
             id TEXT PRIMARY KEY,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             kind TEXT NOT NULL DEFAULT 'user'
                 CHECK (kind IN ('user', 'smart', 'favorites', 'mix')),
             title TEXT NOT NULL,
             description TEXT NOT NULL DEFAULT '',
             art_url TEXT,
             folder_id TEXT REFERENCES music_playlist_folders(id) ON DELETE SET NULL,
             rules_json TEXT,
             source_playlist_id TEXT,
             collaborative INTEGER NOT NULL DEFAULT 0,
             invite_code TEXT UNIQUE,
             invite_expires_at TEXT,
             -- Songs an import expects (0: not known yet). NULL once it is done.
             import_total INTEGER,
             revision INTEGER NOT NULL DEFAULT 1,
             created_at TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_music_playlists_user
             ON music_playlists(user_id, updated_at DESC);

         CREATE TABLE IF NOT EXISTS music_playlist_items (
             id TEXT PRIMARY KEY,
             playlist_id TEXT NOT NULL REFERENCES music_playlists(id) ON DELETE CASCADE,
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             sort_key INTEGER NOT NULL,
             added_by TEXT REFERENCES users(id) ON DELETE SET NULL,
             added_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_music_playlist_items_order
             ON music_playlist_items(playlist_id, sort_key ASC, id ASC);
         CREATE INDEX IF NOT EXISTS idx_music_playlist_items_track
             ON music_playlist_items(track_id);

         CREATE TABLE IF NOT EXISTS music_playlist_members (
             playlist_id TEXT NOT NULL REFERENCES music_playlists(id) ON DELETE CASCADE,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             role TEXT NOT NULL DEFAULT 'editor'
                 CHECK (role IN ('owner', 'editor', 'viewer')),
             joined_at TEXT NOT NULL,
             PRIMARY KEY (playlist_id, user_id)
         );
         CREATE INDEX IF NOT EXISTS idx_music_playlist_members_user
             ON music_playlist_members(user_id);

         CREATE TABLE IF NOT EXISTS music_pins (
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             kind TEXT NOT NULL CHECK (kind IN ('playlist', 'album', 'artist', 'track')),
             target_id TEXT NOT NULL,
             sort_key INTEGER NOT NULL DEFAULT 0,
             PRIMARY KEY (user_id, kind, target_id)
         );
         CREATE INDEX IF NOT EXISTS idx_music_pins_user_order
             ON music_pins(user_id, sort_key ASC);

         CREATE TABLE IF NOT EXISTS music_plays (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             played_at TEXT NOT NULL,
             ms_played INTEGER NOT NULL DEFAULT 0,
             completed INTEGER NOT NULL DEFAULT 0,
             source_kind TEXT,
             source_id TEXT,
             client_play_id TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_music_plays_user_played
             ON music_plays(user_id, played_at DESC);
         CREATE INDEX IF NOT EXISTS idx_music_plays_track
             ON music_plays(track_id);
         CREATE UNIQUE INDEX IF NOT EXISTS idx_music_plays_client
             ON music_plays(user_id, client_play_id) WHERE client_play_id IS NOT NULL;

         CREATE TABLE IF NOT EXISTS music_skips (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             skipped_at TEXT NOT NULL,
             ms_played INTEGER NOT NULL DEFAULT 0,
             source_kind TEXT,
             source_id TEXT,
             client_play_id TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_music_skips_user_skipped
             ON music_skips(user_id, skipped_at DESC);
         CREATE INDEX IF NOT EXISTS idx_music_skips_user_track
             ON music_skips(user_id, track_id, skipped_at DESC);
         CREATE UNIQUE INDEX IF NOT EXISTS idx_music_skips_client
             ON music_skips(user_id, client_play_id) WHERE client_play_id IS NOT NULL;

         CREATE TABLE IF NOT EXISTS music_stations (
             id TEXT PRIMARY KEY,
             user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
             seed_kind TEXT NOT NULL,
             seed_id TEXT NOT NULL,
             title TEXT NOT NULL,
             art_url TEXT,
             created_at TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_music_stations_user
             ON music_stations(user_id, created_at DESC);

         CREATE TABLE IF NOT EXISTS music_prefs (
             user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
             prefs_json TEXT NOT NULL,
             revision INTEGER NOT NULL DEFAULT 1,
             updated_at TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS music_queue_state (
             user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
             queue_json TEXT NOT NULL,
             revision INTEGER NOT NULL DEFAULT 1,
             updated_by_device_id TEXT NOT NULL DEFAULT '',
             updated_at TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS music_library_revision (
             user_id TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
             revision INTEGER NOT NULL DEFAULT 1,
             updated_at TEXT NOT NULL
         );

         CREATE TABLE IF NOT EXISTS music_album_tracks (
             album_id TEXT NOT NULL REFERENCES music_albums(id) ON DELETE CASCADE,
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             disc_no INTEGER,
             track_no INTEGER,
             PRIMARY KEY (album_id, track_id)
         );
         CREATE INDEX IF NOT EXISTS idx_music_album_tracks_track
             ON music_album_tracks(track_id);
         CREATE INDEX IF NOT EXISTS idx_music_album_tracks_order
             ON music_album_tracks(album_id, disc_no, track_no);",
    )
    .context("Failed to create music tables in migration v18")?;
    Ok(())
}

/// Ensures the additive `music_album_tracks` join table exists on existing schema v18+ databases
/// and backfills it once from `music_tracks.album_id` inside one atomic transaction.
fn ensure_music_album_tracks(conn: &mut Connection) -> anyhow::Result<()> {
    if !table_exists(conn, "music_tracks")? || table_exists(conn, "music_album_tracks")? {
        return Ok(());
    }
    let tx = conn
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .context("Failed to begin music_album_tracks backfill transaction")?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS music_album_tracks (
             album_id TEXT NOT NULL REFERENCES music_albums(id) ON DELETE CASCADE,
             track_id TEXT NOT NULL REFERENCES music_tracks(id) ON DELETE CASCADE,
             disc_no INTEGER,
             track_no INTEGER,
             PRIMARY KEY (album_id, track_id)
         );
         CREATE INDEX IF NOT EXISTS idx_music_album_tracks_track
             ON music_album_tracks(track_id);
         CREATE INDEX IF NOT EXISTS idx_music_album_tracks_order
             ON music_album_tracks(album_id, disc_no, track_no);
         INSERT OR IGNORE INTO music_album_tracks (album_id, track_id, disc_no, track_no)
         SELECT album_id, id, disc_no, track_no
         FROM music_tracks
         WHERE album_id IS NOT NULL;",
    )
    .context("Failed to create and backfill music_album_tracks")?;
    tx.commit()
        .context("Failed to commit music_album_tracks backfill transaction")?;
    Ok(())
}

fn upsert_schema_meta(conn: &Connection) -> anyhow::Result<()> {
    let now = now_iso();
    conn.execute(
        "INSERT INTO schema_meta (id, schema_version, min_reader_version, updated_at)
         VALUES (1, ?1, ?2, ?3)
         ON CONFLICT(id) DO UPDATE SET
             schema_version = excluded.schema_version,
             min_reader_version = excluded.min_reader_version,
             updated_at = excluded.updated_at",
        params![LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION, now],
    )
    .context("Failed to sync schema_meta compatibility marker")?;
    Ok(())
}

fn read_schema_min_reader_for_version(conn: &Connection, expected_version: i64) -> Option<i64> {
    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_meta')",
            [],
            |r| r.get(0),
        )
        .ok()?;
    if !has_table {
        return None;
    }
    let (recorded_schema, min_reader): (i64, i64) = conn
        .query_row(
            "SELECT schema_version, min_reader_version FROM schema_meta WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .ok()?;
    if recorded_schema == expected_version {
        Some(min_reader)
    } else {
        None
    }
}

fn ensure_column(
    conn: &Connection,
    table: &str,
    column: &str,
    ddl_type: &str,
) -> anyhow::Result<()> {
    let pragma_sql = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma_sql)?;
    let existing = stmt
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    if existing.iter().any(|col| col == column) {
        return Ok(());
    }
    let alter_sql = format!("ALTER TABLE {table} ADD COLUMN {column} {ddl_type}");
    conn.execute_batch(&alter_sql)
        .with_context(|| format!("Failed to add column {table}.{column}"))?;
    Ok(())
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn is_expired(expires_at: &str) -> bool {
    match DateTime::parse_from_rfc3339(expires_at) {
        Ok(dt) => dt.with_timezone(&Utc) <= Utc::now(),
        Err(_) => expires_at <= now_iso().as_str(),
    }
}

fn bool_to_i64(v: bool) -> i64 {
    if v {
        1
    } else {
        0
    }
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    out.push('%');
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out.push('%');
    out
}

const MAX_FTS5_QUERY_TERMS: usize = 12;

fn is_cjk_char(c: char) -> bool {
    matches!(
        c as u32,
        0x3040..=0x309F // Hiragana
            | 0x30A0..=0x30FF // Katakana
            | 0x3400..=0x4DBF // CJK Unified Ideographs Extension A
            | 0x4E00..=0x9FFF // CJK Unified Ideographs
            | 0xAC00..=0xD7AF // Hangul Syllables
            | 0xF900..=0xFAFF // CJK Compatibility Ideographs
            | 0x20000..=0x2EBEF // CJK Unified Ideographs Extensions B–F
    )
}

/// Converts untrusted search text into a safe SQLite FTS5 `MATCH` expression using quoted tokens
/// joined with `AND`, capped at 12 alphanumeric runs. Prefix wildcards (`*`) are appended only to
/// tokens of 2+ characters, and 1-character tokens are omitted when longer tokens are present to
/// avoid expensive wide prefix scans. Returns `None` for empty/punctuation-only/emoji or CJK
/// queries so callers fall back to an escaped `LIKE` predicate.
pub fn build_fts5_match_query(raw: &str) -> Option<String> {
    if raw.chars().any(is_cjk_char) {
        return None;
    }
    let raw_tokens: Vec<&str> = raw
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    if raw_tokens.is_empty() {
        return None;
    }
    let has_multi_char = raw_tokens.iter().any(|t| t.chars().count() >= 2);
    let mut terms = Vec::new();
    for token in raw_tokens {
        let len = token.chars().count();
        if has_multi_char && len < 2 {
            continue;
        }
        let escaped = token.replace('"', "\"\"");
        if len >= 2 {
            terms.push(format!("\"{escaped}\"*"));
        } else {
            terms.push(format!("\"{escaped}\""));
        }
        if terms.len() >= MAX_FTS5_QUERY_TERMS {
            break;
        }
    }
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" AND "))
    }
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
    let avatar_url = if has_avatar {
        Some(format!("/api/hub/users/{id}/avatar"))
    } else {
        None
    };
    UserSummary {
        id,
        username,
        display_name,
        is_admin,
        has_avatar,
        avatar_url,
    }
}

fn attach_reactions(
    conn: &Connection,
    messages: &mut [ChatMessage],
    viewer_id: &str,
) -> ApiResult<()> {
    const REACTION_BATCH_SIZE: usize = 500;

    if messages.is_empty() {
        return Ok(());
    }

    let mut grouped: HashMap<String, HashMap<String, (i64, bool)>> = HashMap::new();
    {
        let mut seen = std::collections::HashSet::with_capacity(messages.len());
        let ids: Vec<&str> = messages
            .iter()
            .map(|m| m.id.as_str())
            .filter(|id| seen.insert(*id))
            .collect();

        for chunk in ids.chunks(REACTION_BATCH_SIZE) {
            let placeholders = (2..=chunk.len() + 1)
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT message_id, reaction, COUNT(*) AS cnt,
                        MAX(CASE WHEN ?1 != '' AND user_id = ?1 THEN 1 ELSE 0 END) AS viewer_reacted
                 FROM chat_reactions
                 WHERE message_id IN ({placeholders})
                 GROUP BY message_id, reaction"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(params_from_iter(
                std::iter::once(viewer_id).chain(chunk.iter().copied()),
            ))?;
            while let Some(row) = rows.next()? {
                let msg_id: String = row.get(0)?;
                let reaction: String = row.get(1)?;
                let count: i64 = row.get(2)?;
                let viewer_reacted = row.get::<_, i64>(3)? != 0;
                grouped
                    .entry(msg_id)
                    .or_default()
                    .insert(reaction, (count, viewer_reacted));
            }
        }
    }

    for msg in messages.iter_mut() {
        if let Some(counts) = grouped.remove(&msg.id) {
            msg.reactions = order_reaction_summaries(&counts);
        }
    }

    Ok(())
}

fn query_message_reactions(
    conn: &Connection,
    message_id: &str,
    viewer_id: &str,
) -> ApiResult<Vec<ReactionSummary>> {
    let mut stmt =
        conn.prepare("SELECT reaction, user_id FROM chat_reactions WHERE message_id = ?1")?;
    let mut counts: HashMap<String, (i64, bool)> = HashMap::new();
    let mut rows = stmt.query(params![message_id])?;
    while let Some(row) = rows.next()? {
        let reaction: String = row.get(0)?;
        let uid: String = row.get(1)?;
        let entry = counts.entry(reaction).or_insert((0, false));
        entry.0 += 1;
        if !viewer_id.is_empty() && uid == viewer_id {
            entry.1 = true;
        }
    }
    Ok(order_reaction_summaries(&counts))
}

fn order_reaction_summaries(counts: &HashMap<String, (i64, bool)>) -> Vec<ReactionSummary> {
    let mut out = Vec::new();
    for (key, _, _) in REACTION_CHOICES {
        if let Some(&(count, viewer_reacted)) = counts.get(key) {
            if count > 0 {
                out.push(ReactionSummary {
                    reaction: key.to_string(),
                    count,
                    viewer_reacted,
                });
            }
        }
    }
    out
}

fn map_channel_row(row: &Row<'_>) -> rusqlite::Result<ChannelSummary> {
    Ok(ChannelSummary {
        slug: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        icon: row.get(3)?,
        sort_order: row.get(4)?,
        message_count: row.get(5)?,
        thread_count: row.get(6)?,
        last_message_at: row.get(7)?,
        unread_count: 0,
        last_read_message_id: None,
        archived_at: row.get(8)?,
        created_by: row.get(9)?,
    })
}

fn map_channel_user_row(row: &Row<'_>) -> rusqlite::Result<ChannelSummary> {
    Ok(ChannelSummary {
        slug: row.get(0)?,
        name: row.get(1)?,
        description: row.get(2)?,
        icon: row.get(3)?,
        sort_order: row.get(4)?,
        message_count: row.get(5)?,
        thread_count: row.get(6)?,
        last_message_at: row.get(7)?,
        unread_count: row.get(8)?,
        last_read_message_id: row.get(9)?,
        archived_at: row.get(10)?,
        created_by: row.get(11)?,
    })
}

fn map_message_row(row: &Row<'_>) -> rusqlite::Result<ChatMessage> {
    let media_ref_json: Option<String> = row.get(5)?;
    let media_ref: Option<MediaRef> = media_ref_json
        .as_deref()
        .and_then(|raw| serde_json::from_str(raw).ok());

    let author = build_user_summary(
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get::<_, i64>(12)? != 0,
        row.get(13)?,
    );

    Ok(ChatMessage {
        id: row.get(0)?,
        channel_slug: row.get(1)?,
        parent_id: row.get(2)?,
        thread_title: row.get(3)?,
        author,
        body: row.get(4)?,
        media_ref,
        pinned: row.get::<_, i64>(6)? != 0,
        reply_count: row.get(14)?,
        last_reply_at: row.get(15)?,
        created_at: row.get(7)?,
        edited_at: row.get(8)?,
        reactions: Vec::new(),
    })
}

fn map_announcement_row(row: &Row<'_>) -> rusqlite::Result<Announcement> {
    let tone_raw: String = row.get(3)?;
    let author = build_user_summary(
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get::<_, i64>(10)? != 0,
        row.get(11)?,
    );
    Ok(Announcement {
        id: row.get(0)?,
        title: row.get(1)?,
        body: row.get(2)?,
        tone: AnnouncementTone::parse(&tone_raw).unwrap_or(AnnouncementTone::Info),
        author,
        active: row.get::<_, i64>(4)? != 0,
        expires_at: row.get(5)?,
        created_at: row.get(6)?,
        dismissed: row.get::<_, i64>(12)? != 0,
    })
}

fn map_notification_row(row: &Row<'_>) -> rusqlite::Result<NotificationItem> {
    let kind_raw: String = row.get(1)?;
    let read_at: Option<String> = row.get(5)?;
    let actor_id: Option<String> = row.get(7)?;
    let actor = match actor_id {
        Some(aid) => Some(build_user_summary(
            aid,
            row.get::<_, Option<String>>(8)?.unwrap_or_default(),
            row.get::<_, Option<String>>(9)?.unwrap_or_default(),
            row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
            row.get(11)?,
        )),
        None => None,
    };

    Ok(NotificationItem {
        id: row.get(0)?,
        kind: NotificationKind::parse(&kind_raw).unwrap_or(NotificationKind::Mention),
        title: row.get(2)?,
        body: row.get(3)?,
        link_path: row.get(4)?,
        actor,
        read: read_at.is_some(),
        created_at: row.get(6)?,
    })
}

fn map_issue_row(row: &Row<'_>) -> rusqlite::Result<IssueSummary> {
    let platform_raw: String = row.get(1)?;
    let media_kind_raw: String = row.get(3)?;
    let severity_raw: String = row.get(10)?;
    let status_raw: String = row.get(11)?;

    let reporter = build_user_summary(
        row.get(16)?,
        row.get(17)?,
        row.get(18)?,
        row.get::<_, i64>(19)? != 0,
        row.get(20)?,
    );

    Ok(IssueSummary {
        id: row.get(0)?,
        reporter,
        platform: Platform::parse(&platform_raw).unwrap_or(Platform::Other),
        platform_details: row.get(2)?,
        media_kind: MediaKind::parse(&media_kind_raw).unwrap_or(MediaKind::General),
        media_item_id: row.get(4)?,
        media_title: row.get(5)?,
        media_detail: row.get(6)?,
        symptom: row.get(7)?,
        summary: row.get(8)?,
        description: row.get(9)?,
        severity: IssueSeverity::parse(&severity_raw).unwrap_or(IssueSeverity::Normal),
        status: IssueStatus::parse(&status_raw).unwrap_or(IssueStatus::Open),
        admin_note: row.get(12)?,
        resolved_by: row.get(13)?,
        vote_count: row.get(21)?,
        viewer_voted: row.get::<_, i64>(22)? != 0,
        comment_count: row.get(23)?,
        has_screenshot: row.get::<_, i64>(24)? != 0,
        has_playback_snapshot: row.get::<_, i64>(25)? != 0,
        merged_into_id: row.get(26)?,
        created_at: row.get(14)?,
        updated_at: row.get(15)?,
    })
}

fn map_user_mute_row(row: &Row<'_>) -> rusqlite::Result<UserMute> {
    let user = build_user_summary(
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get::<_, i64>(3)? != 0,
        row.get(4)?,
    );
    let muted_by = build_user_summary(
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get::<_, i64>(10)? != 0,
        row.get(11)?,
    );
    Ok(UserMute {
        user,
        muted_until: row.get(5)?,
        reason: row.get(6)?,
        muted_by,
        created_at: row.get(12)?,
    })
}

fn map_user_ban_row(row: &Row<'_>) -> rusqlite::Result<UserBan> {
    let user = build_user_summary(
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get::<_, i64>(3)? != 0,
        row.get(4)?,
    );
    let banned_by = match row.get::<_, Option<String>>(7)? {
        Some(uid) => build_user_summary(
            uid,
            row.get::<_, Option<String>>(8)?.unwrap_or_default(),
            row.get::<_, Option<String>>(9)?.unwrap_or_default(),
            row.get::<_, Option<i64>>(10)?.unwrap_or(0) != 0,
            row.get(11)?,
        ),
        None => build_user_summary(
            "system".to_string(),
            "admin".to_string(),
            "Administrator".to_string(),
            true,
            None,
        ),
    };
    Ok(UserBan {
        user,
        reason: row.get(5)?,
        banned_until: row.get(6)?,
        banned_by,
        created_at: row.get(12)?,
    })
}

fn map_issue_comment_row(row: &Row<'_>) -> rusqlite::Result<IssueComment> {
    let author = build_user_summary(
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get::<_, i64>(8)? != 0,
        row.get(9)?,
    );

    Ok(IssueComment {
        id: row.get(0)?,
        issue_id: row.get(1)?,
        author,
        body: row.get(2)?,
        is_status_note: row.get::<_, i64>(3)? != 0,
        created_at: row.get(4)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_sets_sqlite_tuning_pragmas_and_optimizes() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&temp.path().join("mchub.db")).expect("open db");
        let conn = db.conn().expect("pooled conn");
        let temp_store: i64 = conn
            .query_row("PRAGMA temp_store", [], |r| r.get(0))
            .expect("read temp_store");
        let cache_size: i64 = conn
            .query_row("PRAGMA cache_size", [], |r| r.get(0))
            .expect("read cache_size");
        drop(conn);

        assert_eq!(temp_store, 2);
        assert_eq!(cache_size, -4096);
        db.optimize();
    }

    #[test]
    fn build_fts5_match_query_handles_prefixes_injection_unicode_cap_and_empty() {
        assert_eq!(
            build_fts5_match_query("Dune: buffering"),
            Some("\"Dune\"* AND \"buffering\"*".to_string())
        );
        assert_eq!(
            build_fts5_match_query(r#"foo OR bar NOT baz NEAR/2 (x:y) "z"-w*"#),
            Some(
                "\"foo\"* AND \"OR\"* AND \"bar\"* AND \"NOT\"* AND \"baz\"* AND \"NEAR\"*"
                    .to_string()
            )
        );
        assert_eq!(build_fts5_match_query("x"), Some("\"x\"".to_string()));
        assert_eq!(build_fts5_match_query("千と千尋"), None);
        assert_eq!(
            build_fts5_match_query("Café naïve résumé"),
            Some("\"Café\"* AND \"naïve\"* AND \"résumé\"*".to_string())
        );
        assert_eq!(
            build_fts5_match_query("t1 t2 t3 t4 t5 t6 t7 t8 t9 t10 t11 t12 t13 t14"),
            Some(
                "\"t1\"* AND \"t2\"* AND \"t3\"* AND \"t4\"* AND \"t5\"* AND \"t6\"* AND \"t7\"* AND \"t8\"* AND \"t9\"* AND \"t10\"* AND \"t11\"* AND \"t12\"*"
                    .to_string()
            )
        );
        assert_eq!(build_fts5_match_query(""), None);
        assert_eq!(build_fts5_match_query("   \t\n  "), None);
        assert_eq!(build_fts5_match_query("!!! --- ::: () \" *"), None);
        assert_eq!(build_fts5_match_query("🍿🔥👍"), None);
    }

    #[test]
    fn web_push_subscriptions_respect_active_bans_and_bulk_delete() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&temp.path().join("mchub.db")).expect("open db");
        db.upsert_user("u-ban", "banneduser", "Banned User", false, None)
            .expect("insert user");
        db.upsert_web_push_subscription("u-ban", "hash-1", b"ep", b"p256", b"auth", None)
            .expect("insert sub");
        assert_eq!(
            db.list_web_push_subscriptions("u-ban")
                .expect("list active")
                .len(),
            1
        );

        // Simulate a ban row written on a rolled-back v10 binary without clearing v12 push rows.
        db.conn()
            .expect("conn")
            .execute(
                "INSERT INTO user_bans (user_id, reason, banned_until, banned_by, created_at)
                 VALUES (?1, 'abuse', NULL, NULL, ?2)",
                params!["u-ban", now_iso()],
            )
            .expect("insert ban");

        assert!(
            db.list_web_push_subscriptions("u-ban")
                .expect("list banned")
                .is_empty(),
            "active ban must hide lingering subscriptions"
        );
        let err = db
            .upsert_web_push_subscription("u-ban", "hash-2", b"ep2", b"p256", b"auth", None)
            .expect_err("banned user must not upsert subscription");
        assert!(matches!(err, ApiError::Forbidden(_)));

        // Unconditional delete removes lingering rows even while banned.
        db.delete_all_web_push_subscriptions_for_user("u-ban")
            .expect("bulk delete");
        let remaining: i64 = db
            .conn()
            .expect("conn")
            .query_row(
                "SELECT COUNT(*) FROM web_push_subscriptions WHERE user_id = ?1",
                params!["u-ban"],
                |r| r.get(0),
            )
            .expect("count remaining");
        assert_eq!(remaining, 0);
    }

    #[test]
    fn extract_and_strip_query_param_helpers_handle_paths_params_and_fragments() {
        assert_eq!(
            extract_query_param("/issues?id=iss-1", "/issues", &["id", "issue"]),
            Some("iss-1".to_string())
        );
        assert_eq!(
            extract_query_param(
                "/issues/?platform=apple_tv&issue=iss-2#top",
                "/issues",
                &["id", "issue"]
            ),
            Some("iss-2".to_string())
        );
        assert_eq!(
            extract_query_param("/issues?id=  ", "/issues", &["id", "issue"]),
            None
        );
        assert_eq!(
            extract_query_param("/issues/other?id=iss-1", "/issues", &["id", "issue"]),
            None
        );
        assert_eq!(
            extract_query_param("/discuss?channel=tv&thread=m-1", "/discuss", &["thread"]),
            Some("m-1".to_string())
        );

        assert_eq!(
            strip_query_param_if_matches("/issues?id=iss-1", "/issues", &["id", "issue"], "iss-1"),
            Some("/issues".to_string())
        );
        assert_eq!(
            strip_query_param_if_matches(
                "/issues?platform=apple_tv&id=iss-1",
                "/issues",
                &["id", "issue"],
                "iss-1"
            ),
            Some("/issues?platform=apple_tv".to_string())
        );
        assert_eq!(
            strip_query_param_if_matches(
                "/issues?id=iss-1&platform=apple_tv#details",
                "/issues",
                &["id", "issue"],
                "iss-1"
            ),
            Some("/issues?platform=apple_tv#details".to_string())
        );
        assert_eq!(
            strip_query_param_if_matches(
                "/issues/?issue=iss-1#details",
                "/issues",
                &["id", "issue"],
                "iss-1"
            ),
            Some("/issues/#details".to_string())
        );
        assert_eq!(
            strip_query_param_if_matches(
                "/discuss?channel=tv&thread=m-1",
                "/discuss",
                &["thread"],
                "m-1"
            ),
            Some("/discuss?channel=tv".to_string())
        );
        assert_eq!(
            strip_query_param_if_matches("/discuss?thread=m-1", "/discuss", &["thread"], "m-1"),
            Some("/discuss".to_string())
        );
        assert_eq!(
            strip_query_param_if_matches("/issues?id=iss-2", "/issues", &["id", "issue"], "iss-1"),
            None
        );
        assert_eq!(
            strip_query_param_if_matches(
                "/issues/sub?id=iss-1",
                "/issues",
                &["id", "issue"],
                "iss-1"
            ),
            None
        );
        assert_eq!(
            strip_query_param_if_matches("/issues?id=iss-1", "/issues", &["id", "issue"], " "),
            None
        );
    }

    #[test]
    fn purge_user_messages_clears_discuss_thread_workspace_and_device_refs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&temp.path().join("mchub.db")).expect("open db");
        let actor = db
            .upsert_user("u-admin", "admin", "Admin", true, None)
            .expect("insert admin");
        db.upsert_user("u-author", "author", "Author", false, None)
            .expect("insert author");
        db.upsert_user("u-viewer", "viewer", "Viewer", false, None)
            .expect("insert viewer");

        let msg = db
            .insert_message(
                "tv",
                None,
                Some("Finale thread"),
                "u-author",
                "Spoiler discussion",
                None,
            )
            .expect("insert message");

        let patch = UpdateWorkspaceStateRequest {
            device_id: "dev-viewer".to_string(),
            device_label: "Viewer Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            last_path: Some(format!("/discuss?channel=tv&thread={}", msg.id)),
            last_activity_summary: Some("Chat · TV".to_string()),
            discuss_channel: Some("tv".to_string()),
            discuss_thread_id: Some(Some(msg.id.clone())),
            ..Default::default()
        };
        let saved = db
            .update_workspace_state("u-viewer", &patch)
            .expect("save viewer workspace");
        assert_eq!(saved.discuss_thread_id.as_deref(), Some(msg.id.as_str()));
        assert_eq!(
            saved.last_path,
            format!("/discuss?channel=tv&thread={}", msg.id)
        );

        let outcome = db
            .purge_user_messages_atomic("u-author", &actor)
            .expect("purge user messages");
        assert_eq!(outcome.messages.len(), 1);

        let after = db
            .get_workspace_state("u-viewer")
            .expect("load viewer workspace");
        assert_eq!(after.discuss_thread_id, None);
        assert_eq!(after.last_path, "/discuss?channel=tv");
        assert!(after.revision > saved.revision);

        let devices = db.list_user_devices("u-viewer").expect("list devices");
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].active_path, "/discuss?channel=tv");
    }

    #[test]
    fn sanitize_sync_path_rejects_protocol_relative_backslash_and_control_chars() {
        assert_eq!(sanitize_sync_path("/issues?id=123"), "/issues?id=123");
        assert_eq!(
            sanitize_sync_path("  /discuss?channel=tv "),
            "/discuss?channel=tv"
        );
        assert_eq!(sanitize_sync_path("//evil.com/phish"), "/");
        assert_eq!(sanitize_sync_path("/\\evil.com/phish"), "/");
        assert_eq!(sanitize_sync_path("/issues\r\nSet-Cookie: a=b"), "/");
        assert_eq!(sanitize_sync_path("/issues\x00?id=1"), "/");
        assert_eq!(sanitize_sync_path("https://evil.com"), "/");
        assert_eq!(sanitize_sync_path("   "), "/");
    }

    #[test]
    fn percent_encoded_query_params_extract_strip_heal_and_cleanup() {
        assert_eq!(
            extract_query_param("/issues?%69d=iss%2D1", "/issues", &["id", "issue"]),
            Some("iss-1".to_string())
        );
        assert_eq!(
            extract_query_param(
                "/discuss?channel=tv&%74hread=m%2D42",
                "/discuss",
                &["thread"]
            ),
            Some("m-42".to_string())
        );
        assert_eq!(
            strip_query_param_if_matches(
                "/issues?platform=apple_tv&%69d=iss%2D1#top",
                "/issues",
                &["id", "issue"],
                "iss-1"
            ),
            Some("/issues?platform=apple_tv#top".to_string())
        );
        assert_eq!(
            strip_query_param_if_matches(
                "/discuss?channel=tv&%74hread=m%2D42",
                "/discuss",
                &["thread"],
                "m-42"
            ),
            Some("/discuss?channel=tv".to_string())
        );

        let temp = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&temp.path().join("mchub.db")).expect("open db");
        let user = db
            .upsert_user("u-enc", "enc", "Enc User", false, None)
            .expect("insert user");
        let issue = db
            .create_issue_with_snapshot(
                &user.id,
                &CreateIssueRequest {
                    platform: Platform::Web,
                    platform_details: None,
                    media_kind: MediaKind::General,
                    media_item_id: None,
                    media_title: "Player".to_string(),
                    media_detail: None,
                    symptom: None,
                    summary: Some("Encoded test".to_string()),
                    description: "Desc".to_string(),
                    severity: IssueSeverity::Normal,
                    snapshot_token: None,
                },
                "Encoded test",
                None,
            )
            .expect("create issue");

        let encoded_path = format!("/issues?platform=web&%69d={}", issue.id);
        let saved = db
            .update_workspace_state(
                &user.id,
                &UpdateWorkspaceStateRequest {
                    device_id: "dev-enc".to_string(),
                    device_label: "Browser".to_string(),
                    form_factor: DeviceFormFactor::Desktop,
                    last_path: Some(encoded_path.clone()),
                    last_activity_summary: Some("Help & Fixes · Viewing report".to_string()),
                    issues_detail_id: Some(Some(issue.id.clone())),
                    ..Default::default()
                },
            )
            .expect("save encoded workspace");
        assert_eq!(saved.last_path, encoded_path);

        db.delete_issue_with_cleanup(&issue.id, Some(&user))
            .expect("delete issue");

        let healed = db.get_workspace_state(&user.id).expect("read workspace");
        assert_eq!(healed.issues_detail_id, None);
        assert_eq!(healed.last_path, "/issues?platform=web");
        assert_eq!(healed.last_activity_summary, "Help & Fixes");

        let devices = db.list_user_devices(&user.id).expect("list devices");
        assert_eq!(devices[0].active_path, "/issues?platform=web");
        assert_eq!(devices[0].active_summary, "Help & Fixes");

        // Also verify percent-encoded non-existent thread ID heals on write/read.
        let thread_saved = db
            .update_workspace_state(
                &user.id,
                &UpdateWorkspaceStateRequest {
                    device_id: "dev-enc".to_string(),
                    device_label: "Browser".to_string(),
                    form_factor: DeviceFormFactor::Desktop,
                    last_path: Some("/discuss?channel=tv&%74hread=missing%2D1".to_string()),
                    last_activity_summary: Some("Chat · TV".to_string()),
                    discuss_channel: Some("tv".to_string()),
                    discuss_thread_id: Some(Some("missing-1".to_string())),
                    ..Default::default()
                },
            )
            .expect("save stale encoded thread");
        assert_eq!(thread_saved.discuss_thread_id, None);
        assert_eq!(thread_saved.last_path, "/discuss?channel=tv");
    }

    #[test]
    fn resolve_report_delete_message_clears_discuss_thread_refs() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&temp.path().join("mchub.db")).expect("open db");
        let admin = db
            .upsert_user("u-admin", "admin", "Admin", true, None)
            .expect("insert admin");
        let author = db
            .upsert_user("u-author", "author", "Author", false, None)
            .expect("insert author");
        let viewer = db
            .upsert_user("u-viewer", "viewer", "Viewer", false, None)
            .expect("insert viewer");

        let root = db
            .insert_message(
                "tv",
                None,
                Some("Bad thread"),
                &author.id,
                "Spam body",
                None,
            )
            .expect("insert root");
        let report = db
            .create_message_report(
                &root.id,
                "tv",
                &author.id,
                "Spam body",
                &viewer.id,
                ReportReason::Spam,
                Some("Spam"),
            )
            .expect("create report");

        let saved = db
            .update_workspace_state(
                &viewer.id,
                &UpdateWorkspaceStateRequest {
                    device_id: "dev-viewer".to_string(),
                    device_label: "Desktop".to_string(),
                    form_factor: DeviceFormFactor::Desktop,
                    last_path: Some(format!("/discuss?channel=tv&thread={}", root.id)),
                    last_activity_summary: Some("Chat · TV".to_string()),
                    discuss_channel: Some("tv".to_string()),
                    discuss_thread_id: Some(Some(root.id.clone())),
                    ..Default::default()
                },
            )
            .expect("save viewer state");
        assert_eq!(saved.discuss_thread_id.as_deref(), Some(root.id.as_str()));

        let outcome = db
            .resolve_report_atomic(&report.id, ReportResolveAction::DeleteMessage, None, &admin)
            .expect("resolve report by deleting message");
        assert!(outcome.deleted_msg.is_some());

        let after = db.get_workspace_state(&viewer.id).expect("load state");
        assert_eq!(after.discuss_thread_id, None);
        assert_eq!(after.last_path, "/discuss?channel=tv");
        assert!(after.revision > saved.revision);

        let devices = db.list_user_devices(&viewer.id).expect("list devices");
        assert_eq!(devices[0].active_path, "/discuss?channel=tv");
    }

    #[test]
    fn reply_message_id_heals_as_non_thread_root_and_issue_cleanup_preserves_other_live_summary() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&temp.path().join("mchub.db")).expect("open db");
        let user = db
            .upsert_user("u-1", "alice", "Alice", false, None)
            .expect("insert user");

        let root = db
            .insert_message("tv", None, Some("Root"), &user.id, "Root msg", None)
            .expect("insert root");
        let reply = db
            .insert_message("tv", Some(&root.id), None, &user.id, "Reply msg", None)
            .expect("insert reply");

        // Writing a reply ID as discuss_thread_id / ?thread= must heal to None because replies are not thread roots.
        let reply_state = db
            .update_workspace_state(
                &user.id,
                &UpdateWorkspaceStateRequest {
                    device_id: "dev-1".to_string(),
                    device_label: "Laptop".to_string(),
                    form_factor: DeviceFormFactor::Desktop,
                    last_path: Some(format!("/discuss?channel=tv&thread={}", reply.id)),
                    last_activity_summary: Some("Chat · TV".to_string()),
                    discuss_channel: Some("tv".to_string()),
                    discuss_thread_id: Some(Some(reply.id.clone())),
                    ..Default::default()
                },
            )
            .expect("update state with reply id");
        assert_eq!(reply_state.discuss_thread_id, None);
        assert_eq!(reply_state.last_path, "/discuss?channel=tv");

        // Directly seeded legacy device row pointing to a reply ID must also heal in list_user_devices.
        db.conn()
            .expect("conn")
            .execute(
                "UPDATE user_devices SET active_path = ?1 WHERE user_id = ?2 AND device_id = 'dev-1'",
                params![format!("/discuss?channel=tv&thread={}", reply.id), user.id],
            )
            .expect("seed reply active_path");
        let devices = db.list_user_devices(&user.id).expect("list devices");
        assert_eq!(devices[0].active_path, "/discuss?channel=tv");

        // L-11: Deleting issue A while last_path points to live issue B must preserve "Help & Fixes · Viewing report".
        let make_issue = |title: &str| {
            db.create_issue_with_snapshot(
                &user.id,
                &CreateIssueRequest {
                    platform: Platform::Web,
                    platform_details: None,
                    media_kind: MediaKind::General,
                    media_item_id: None,
                    media_title: title.to_string(),
                    media_detail: None,
                    symptom: None,
                    summary: Some(title.to_string()),
                    description: "Desc".to_string(),
                    severity: IssueSeverity::Normal,
                    snapshot_token: None,
                },
                title,
                None,
            )
            .expect("create issue")
        };
        let issue_a = make_issue("Issue A");
        let issue_b = make_issue("Issue B");
        let live_b_path = format!("/issues?id={}", issue_b.id);

        db.update_workspace_state(
            &user.id,
            &UpdateWorkspaceStateRequest {
                device_id: "dev-1".to_string(),
                device_label: "Laptop".to_string(),
                form_factor: DeviceFormFactor::Desktop,
                last_path: Some(live_b_path.clone()),
                last_activity_summary: Some("Help & Fixes · Viewing report".to_string()),
                issues_detail_id: Some(Some(issue_a.id.clone())),
                ..Default::default()
            },
        )
        .expect("seed mixed workspace state");

        db.delete_issue_with_cleanup(&issue_a.id, Some(&user))
            .expect("delete issue A");

        let after_del = db.get_workspace_state(&user.id).expect("load state");
        assert_eq!(after_del.issues_detail_id, None);
        assert_eq!(after_del.last_path, live_b_path);
        assert_eq!(
            after_del.last_activity_summary,
            "Help & Fixes · Viewing report"
        );
    }

    #[test]
    fn seerr_user_links_upsert_lookup_priority_and_delete() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("seerr-links.sqlite")).expect("open db");
        assert_eq!(
            db.schema_version().expect("schema version"),
            LATEST_SCHEMA_VERSION
        );

        let alice = db
            .upsert_user("u-alice", "alice", "Alice", false, None)
            .expect("alice");
        let bob = db
            .upsert_user("u-bob", "bob", "Bob", false, None)
            .expect("bob");

        db.upsert_seerr_user_link(
            &alice.id,
            Some(42),
            Some("alice_seerr"),
            Some("Alice@Example.COM"),
            Some("jf-alice"),
        )
        .expect("upsert alice link");
        db.upsert_seerr_user_link(
            &bob.id,
            Some(99),
            Some("bob_seerr"),
            Some("bob@example.com"),
            Some("jf-bob"),
        )
        .expect("upsert bob link");

        // seerr_user_id wins over conflicting email/username.
        assert_eq!(
            db.find_user_id_by_seerr_link(Some(42), Some("bob_seerr"), Some("bob@example.com"))
                .expect("lookup by id"),
            Some(alice.id.clone())
        );
        // Case-insensitive email wins over username when id is absent.
        assert_eq!(
            db.find_user_id_by_seerr_link(None, Some("bob_seerr"), Some("alice@example.com"))
                .expect("lookup by email"),
            Some(alice.id.clone())
        );
        // Case-insensitive username lookup.
        assert_eq!(
            db.find_user_id_by_seerr_link(None, Some("BOB_SEERR"), None)
                .expect("lookup by username"),
            Some(bob.id.clone())
        );

        db.delete_seerr_user_link(&alice.id)
            .expect("delete alice link");
        assert_eq!(
            db.find_user_id_by_seerr_link(Some(42), Some("alice_seerr"), Some("alice@example.com"))
                .expect("lookup after delete"),
            None
        );
    }

    #[test]
    fn get_users_by_ids_batches_empty_subset_and_chunks_over_64() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("batch-users.sqlite")).expect("open db");

        assert!(db
            .get_users_by_ids(&[])
            .expect("empty ids lookup")
            .is_empty());

        let mut query_ids = Vec::with_capacity(71);
        for i in 0..70 {
            let id = format!("u-batch-{i}");
            let uname = format!("batch_{i}");
            let display = format!("Batch User {i}");
            db.upsert_user(&id, &uname, &display, i == 0, None)
                .expect("upsert batch user");
            query_ids.push(id);
        }

        // Lookup spanning two 64-ID chunks plus a missing ID.
        query_ids.push("u-does-not-exist".to_string());
        let found = db.get_users_by_ids(&query_ids).expect("batch lookup");
        assert_eq!(found.len(), 70);
        assert_eq!(
            found
                .get("u-batch-0")
                .map(|u| (u.display_name.as_str(), u.is_admin)),
            Some(("Batch User 0", true))
        );
        assert_eq!(
            found
                .get("u-batch-69")
                .map(|u| (u.display_name.as_str(), u.is_admin)),
            Some(("Batch User 69", false))
        );
        assert!(!found.contains_key("u-does-not-exist"));
    }

    #[test]
    fn sanitize_activity_summary_strips_control_chars_and_bounds_length() {
        assert_eq!(
            sanitize_activity_summary("  Watching · Dune\r\nPart\tTwo\x00 "),
            "Watching · Dune Part Two"
        );
        assert_eq!(sanitize_activity_summary("  \r\n\t\x07 "), "Home");
        let long = format!("Watching · {}", "A".repeat(200));
        let bounded = sanitize_activity_summary(&long);
        assert_eq!(bounded.chars().count(), MAX_ACTIVITY_SUMMARY_CHARS);
        assert!(bounded.starts_with("Watching · "));
    }

    #[test]
    fn player_prefs_clamped_persisted_preserved_and_resilient_to_corrupt_rows() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&temp.path().join("mchub.db")).expect("open db");
        let user = db
            .upsert_user("u-prefs", "prefsuser", "Prefs User", false, None)
            .expect("insert user");

        // Fresh user has no synced player prefs yet (protects existing browser localStorage).
        let initial = db.get_workspace_state(&user.id).expect("initial state");
        assert_eq!(initial.player_prefs, None);

        // Seed Device A watching a movie and Device B browsing discuss.
        db.update_workspace_state(
            &user.id,
            &UpdateWorkspaceStateRequest {
                device_id: "dev-tv".to_string(),
                device_label: "Living Room TV".to_string(),
                form_factor: DeviceFormFactor::Tv,
                last_path: Some("/watch/movie-42".to_string()),
                last_activity_summary: Some("Watching · Dune: Part Two".to_string()),
                ..Default::default()
            },
        )
        .expect("seed tv watch state");

        db.update_workspace_state(
            &user.id,
            &UpdateWorkspaceStateRequest {
                device_id: "dev-phone".to_string(),
                device_label: "Phone".to_string(),
                form_factor: DeviceFormFactor::Phone,
                last_path: Some("/discuss?channel=movies".to_string()),
                last_activity_summary: Some("Chat · Movies".to_string()),
                ..Default::default()
            },
        )
        .expect("seed phone discuss state");

        // Device A updates only `player_prefs` with out-of-bounds values; values clamp and
        // Device A's own presence row retains `/watch/movie-42` + `"Watching · Dune: Part Two"`.
        let mut incoming = SyncedPlayerPrefs {
            skip_back_secs: 0,
            skip_forward_secs: 9999,
            autoplay_next: Some(false),
            ..SyncedPlayerPrefs::default()
        };
        incoming.segment_actions.intro = mchub_models::SegmentAction::Skip;
        incoming.subtitle_appearance.size = mchub_models::SubtitleSize::Large;
        incoming.subtitle_appearance.color = mchub_models::SubtitleColor::Yellow;

        let saved = db
            .update_workspace_state(
                &user.id,
                &UpdateWorkspaceStateRequest {
                    device_id: "dev-tv".to_string(),
                    device_label: "Living Room TV".to_string(),
                    form_factor: DeviceFormFactor::Tv,
                    player_prefs: Some(incoming),
                    ..Default::default()
                },
            )
            .expect("save player prefs");

        let stored_prefs = saved.player_prefs.expect("player_prefs stored");
        assert_eq!(
            stored_prefs.skip_back_secs,
            mchub_models::DEFAULT_PLAYER_SKIP_BACK_SECS
        );
        assert_eq!(
            stored_prefs.skip_forward_secs,
            mchub_models::MAX_PLAYER_SKIP_SECS
        );
        assert_eq!(
            stored_prefs.segment_actions.intro,
            mchub_models::SegmentAction::Skip
        );
        assert_eq!(
            stored_prefs.subtitle_appearance.size,
            mchub_models::SubtitleSize::Large
        );
        assert_eq!(
            stored_prefs.subtitle_appearance.color,
            mchub_models::SubtitleColor::Yellow
        );
        assert_eq!(stored_prefs.autoplay_next, Some(false));
        assert_eq!(saved.last_path, "/discuss?channel=movies");

        // Device A's `user_devices` entry must NOT be overwritten with Device B's path.
        let devices = db.list_user_devices(&user.id).expect("list devices");
        let tv_dev = devices
            .iter()
            .find(|d| d.device_id == "dev-tv")
            .expect("tv device");
        assert_eq!(tv_dev.active_path, "/watch/movie-42");
        assert_eq!(tv_dev.active_summary, "Watching · Dune: Part Two");

        // Unrelated patch preserves `player_prefs`.
        let after_theme = db
            .update_workspace_state(
                &user.id,
                &UpdateWorkspaceStateRequest {
                    device_id: "dev-phone".to_string(),
                    device_label: "Phone".to_string(),
                    form_factor: DeviceFormFactor::Phone,
                    theme: Some("light".to_string()),
                    ..Default::default()
                },
            )
            .expect("update theme");
        assert_eq!(after_theme.theme, "light");
        assert_eq!(after_theme.player_prefs, Some(stored_prefs));

        // Corrupt JSON in `player_prefs_json` falls back safely to `None` on read.
        db.conn()
            .expect("conn")
            .execute(
                "UPDATE user_workspace_state SET player_prefs_json = '{corrupt' WHERE user_id = ?1",
                params![user.id],
            )
            .expect("corrupt player_prefs_json");
        let recovered = db.get_workspace_state(&user.id).expect("recover state");
        assert_eq!(recovered.player_prefs, None);
        assert_eq!(recovered.theme, "light");
    }

    #[test]
    fn migration_v12_to_latest_adds_seerr_links_and_player_prefs_and_writes_backup() {
        let temp = tempfile::tempdir().expect("tempdir");
        let db_path = temp.path().join("mchub.sqlite");

        // Create a fresh DB then downgrade `user_workspace_state` to exact v12 shape.
        let initial = Db::open(&db_path).expect("init db");
        let user = initial
            .upsert_user("u-mig", "miguser", "Mig User", false, None)
            .expect("insert user");
        initial
            .update_workspace_state(
                &user.id,
                &UpdateWorkspaceStateRequest {
                    device_id: "dev-legacy".to_string(),
                    device_label: "Legacy Browser".to_string(),
                    form_factor: DeviceFormFactor::Desktop,
                    last_path: Some("/discuss?channel=tv".to_string()),
                    last_activity_summary: Some("Chat · TV".to_string()),
                    theme: Some("light".to_string()),
                    ..Default::default()
                },
            )
            .expect("seed workspace");
        drop(initial);

        {
            let raw = Connection::open(&db_path).expect("open raw sqlite");
            raw.execute_batch(
                "ALTER TABLE user_workspace_state DROP COLUMN player_prefs_json;
                 DROP TABLE seerr_user_links;
                 UPDATE schema_meta SET schema_version = 12, min_reader_version = 10 WHERE id = 1;
                 PRAGMA user_version = 12;",
            )
            .expect("simulate v12 database");
        }

        let upgraded = Db::open(&db_path).expect("upgrade v12 -> latest");
        assert_eq!(
            upgraded.schema_version().expect("version"),
            LATEST_SCHEMA_VERSION
        );
        assert_eq!(
            upgraded.schema_min_reader_version().expect("min reader"),
            MIN_READER_SCHEMA_VERSION
        );

        // Existing workspace row is preserved with `player_prefs: None`.
        let ws = upgraded
            .get_workspace_state(&user.id)
            .expect("load migrated workspace");
        assert_eq!(ws.last_path, "/discuss?channel=tv");
        assert_eq!(ws.theme, "light");
        assert_eq!(ws.player_prefs, None);

        {
            let conn = upgraded.conn().expect("conn");
            assert!(table_exists(&conn, "seerr_user_links").expect("seerr_user_links"));
        }

        // Pre-migration backup v12 -> latest exists.
        let backups_dir = temp.path().join("backups");
        let expected_prefix = format!("pre-migration-v12-to-v{LATEST_SCHEMA_VERSION}-");
        let found_backup = std::fs::read_dir(&backups_dir)
            .expect("read backups dir")
            .filter_map(|e| e.ok())
            .any(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with(&expected_prefix) && name.ends_with(".sqlite")
            });
        assert!(found_backup, "expected {expected_prefix}*.sqlite backup");
    }

    #[test]
    fn migration_v14_heals_prerelease_v13_databases_from_either_feature_branch() {
        // Before integration, the Requests and player-prefs feature branches each shipped a
        // different v13. Opening either shape must end at the latest schema with both objects.
        for missing in ["seerr_user_links", "player_prefs_json"] {
            let temp = tempfile::tempdir().expect("tempdir");
            let db_path = temp.path().join("mchub.sqlite");
            drop(Db::open(&db_path).expect("init db"));
            {
                let raw = Connection::open(&db_path).expect("open raw sqlite");
                let drop_sql = if missing == "seerr_user_links" {
                    "DROP TABLE seerr_user_links;"
                } else {
                    "ALTER TABLE user_workspace_state DROP COLUMN player_prefs_json;"
                };
                raw.execute_batch(&format!(
                    "{drop_sql}
                     UPDATE schema_meta SET schema_version = 13, min_reader_version = 10 WHERE id = 1;
                     PRAGMA user_version = 13;"
                ))
                .expect("simulate pre-release v13 database");
            }

            let upgraded = Db::open(&db_path).expect("upgrade pre-release v13");
            assert_eq!(
                upgraded.schema_version().expect("version"),
                LATEST_SCHEMA_VERSION
            );
            let conn = upgraded.conn().expect("conn");
            assert!(
                table_exists(&conn, "seerr_user_links").expect("seerr_user_links"),
                "seerr_user_links missing after healing ({missing})"
            );
            let has_prefs: bool = conn
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM pragma_table_info('user_workspace_state') \
                     WHERE name = 'player_prefs_json')",
                    [],
                    |r| r.get(0),
                )
                .expect("pragma_table_info");
            assert!(
                has_prefs,
                "player_prefs_json missing after healing ({missing})"
            );
        }
    }
}
