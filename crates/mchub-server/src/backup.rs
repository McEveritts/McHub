use std::fs;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use mchub_models::{BackupFileInfo, BackupStatusResponse, UserSummary};
use tracing::{info, warn};

use crate::{
    config::Config,
    error::{ApiError, ApiResult},
    state::AppState,
};

pub fn run_backup(state: &AppState, actor: Option<&UserSummary>) -> ApiResult<BackupFileInfo> {
    let _guard = state.backup_lock.lock().unwrap_or_else(|e| e.into_inner());
    let dir = state.config.backup_dir();
    fs::create_dir_all(&dir)
        .map_err(|e| ApiError::Internal(format!("Failed to create backup directory: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    }

    let now = Utc::now();
    let stamp = now.format("%Y%m%d-%H%M%S");
    let short_id: String = uuid::Uuid::new_v4().to_string().chars().take(6).collect();
    let filename = format!("mchub-backup-{stamp}-{short_id}.sqlite");
    let tmp_path = dir.join(format!("{filename}.tmp"));
    let final_path = dir.join(&filename);

    if tmp_path.exists() {
        let _ = fs::remove_file(&tmp_path);
    }

    if let Err(err) = state.db.vacuum_into(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ApiError::Internal(format!(
                "Failed to set backup file permissions: {err}"
            )));
        }
    }

    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(ApiError::Internal(format!(
            "Failed to finalize SQLite backup: {err}"
        )));
    }

    let bytes = fs::metadata(&final_path).map(|m| m.len()).unwrap_or(0);
    let created_at = now.to_rfc3339_opts(SecondsFormat::Millis, true);

    rotate_backups(&dir, state.config.backup_retain_count);

    let summary = format!("Created SQLite backup {filename} ({} KiB)", bytes / 1024);
    if let Err(err) =
        state
            .db
            .record_audit(actor, "backup_created", "backup", &filename, &summary, None)
    {
        warn!(error = %err, "Failed to record audit entry for SQLite backup");
    }

    info!(filename = %filename, bytes, "Completed online SQLite backup");
    Ok(BackupFileInfo {
        filename,
        bytes,
        created_at,
    })
}

pub fn list_backups(config: &Config) -> ApiResult<BackupStatusResponse> {
    let dir = config.backup_dir();
    let backups = scan_backup_files(&dir, "mchub-backup-");
    let pre_migration_backups = scan_backup_files(&dir, "pre-migration-");
    Ok(BackupStatusResponse {
        enabled: config.backup_enabled,
        interval_hours: config.backup_interval_hours,
        retain_count: config.backup_retain_count,
        backup_dir: dir.display().to_string(),
        backups,
        pre_migration_backups,
        pre_migration_retain_count: crate::db::PRE_MIGRATION_RETAIN_COUNT,
    })
}

/// Strictly resolves a backup filename against `list_backups` (scheduled/manual backups and
/// automatic `pre-migration-*` snapshots), rejecting any path traversal, unlisted file, or
/// symlink escaping the backup directory.
pub fn resolve_backup_for_download(
    config: &Config,
    requested_name: &str,
) -> ApiResult<(PathBuf, BackupFileInfo)> {
    let listed = list_backups(config)?;
    let info = listed
        .backups
        .into_iter()
        .chain(listed.pre_migration_backups)
        .find(|b| b.filename == requested_name)
        .ok_or_else(|| ApiError::NotFound("Backup not found".into()))?;

    if !info
        .filename
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(ApiError::NotFound("Backup not found".into()));
    }

    let dir = config.backup_dir();
    let canonical_dir = fs::canonicalize(&dir)
        .map_err(|_| ApiError::NotFound("Backup directory not found".into()))?;
    let candidate = dir.join(&info.filename);
    let sym_meta = fs::symlink_metadata(&candidate)
        .map_err(|_| ApiError::NotFound("Backup not found".into()))?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        return Err(ApiError::NotFound("Backup not found".into()));
    }
    let canonical_file =
        fs::canonicalize(&candidate).map_err(|_| ApiError::NotFound("Backup not found".into()))?;
    if !canonical_file.starts_with(&canonical_dir) {
        return Err(ApiError::NotFound("Backup not found".into()));
    }

    Ok((canonical_file, info))
}

/// Computes how long to wait before the next scheduled SQLite backup based on the newest
/// existing backup file's mtime. Returns `Duration::ZERO` when no backup exists or when the
/// newest backup is already older than `backup_interval_hours`.
pub fn next_backup_delay(config: &Config) -> std::time::Duration {
    let interval_secs = config.backup_interval_hours.saturating_mul(3600).max(60);
    let Ok(list) = list_backups(config) else {
        return std::time::Duration::ZERO;
    };
    let Some(newest) = list.backups.first() else {
        return std::time::Duration::ZERO;
    };
    let Ok(dt) = DateTime::parse_from_rfc3339(&newest.created_at) else {
        return std::time::Duration::ZERO;
    };
    let elapsed_secs = (Utc::now() - dt.with_timezone(&Utc)).num_seconds();
    if elapsed_secs < 0 {
        return std::time::Duration::from_secs(interval_secs);
    }
    let elapsed = elapsed_secs as u64;
    if elapsed >= interval_secs {
        std::time::Duration::ZERO
    } else {
        std::time::Duration::from_secs(interval_secs - elapsed)
    }
}

pub fn rotate_backups(dir: &Path, retain_count: usize) {
    rotate_backups_with_prefix(dir, "mchub-backup-", retain_count);
}

pub fn rotate_pre_migration_backups(dir: &Path, retain_count: usize) {
    rotate_backups_with_prefix(dir, "pre-migration-", retain_count);
}

pub fn find_latest_compatible_pre_migration_backup(
    config: &Config,
    max_schema_version: i64,
) -> Option<BackupFileInfo> {
    let dir = config.backup_dir();
    scan_backup_files(&dir, "pre-migration-")
        .into_iter()
        .find(|info| {
            parse_pre_migration_from_version(&info.filename)
                .is_some_and(|from_ver| from_ver <= max_schema_version)
        })
}

pub fn parse_pre_migration_from_version(filename: &str) -> Option<i64> {
    let rest = filename.strip_prefix("pre-migration-v")?;
    let (from_str, _) = rest.split_once("-to-v")?;
    from_str.parse::<i64>().ok()
}

fn rotate_backups_with_prefix(dir: &Path, prefix: &str, retain_count: usize) {
    let keep = retain_count.max(1);
    let files = scan_backup_files(dir, prefix);
    for old in files.into_iter().skip(keep) {
        let path = dir.join(&old.filename);
        if let Err(err) = fs::remove_file(&path) {
            warn!(file = %old.filename, error = %err, "Failed to remove expired SQLite backup");
        }
    }
}

fn scan_backup_files(dir: &Path, prefix: &str) -> Vec<BackupFileInfo> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<(std::time::SystemTime, BackupFileInfo)> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(prefix) || !name.ends_with(".sqlite") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        let modified = meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH);
        let dt: DateTime<Utc> = modified.into();
        out.push((
            modified,
            BackupFileInfo {
                filename: name,
                bytes: meta.len(),
                created_at: dt.to_rfc3339_opts(SecondsFormat::Millis, true),
            },
        ));
    }
    out.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.filename.cmp(&a.1.filename)));
    out.into_iter().map(|(_, info)| info).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    #[test]
    fn vacuum_into_creates_valid_sqlite_backup_and_rotates() {
        let temp = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default_for_tests(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            temp.path().to_path_buf(),
            temp.path().join("dist"),
        );
        cfg.backup_retain_count = 2;
        let state = AppState::new(cfg).expect("app state");

        let mut created = Vec::new();
        for _ in 0..3 {
            let info = run_backup(&state, None).expect("backup runs");
            assert!(info.bytes > 0);
            created.push(info.filename);
            std::thread::sleep(std::time::Duration::from_millis(15));
        }

        let listed = list_backups(&state.config).expect("list backups");
        assert_eq!(listed.backups.len(), 2);

        // Verify newest backup file opens cleanly as SQLite and contains seeded schema/issues.
        let latest_path = state.config.backup_dir().join(&listed.backups[0].filename);
        let conn = Connection::open(&latest_path).expect("open backup sqlite");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM issues", [], |r| r.get(0))
            .expect("query issues in backup");
        assert!(count > 0);
    }
}
