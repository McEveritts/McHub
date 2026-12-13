//! Shared DTOs and filename validation for S3 Off-Site Backups Phase 2
//! (listing, health probe, remote retention pruning, and download).

use serde::{Deserialize, Serialize};

pub const S3_REGULAR_BACKUP_PREFIX: &str = "mchub-backup-";
pub const S3_PRE_MIGRATION_BACKUP_PREFIX: &str = "pre-migration-";
pub const S3_BACKUP_SUFFIX: &str = ".sqlite";
pub const MAX_S3_BACKUP_FILENAME_LEN: usize = 128;

fn has_valid_backup_stem(name: &str, prefix: &str) -> bool {
    if name.is_empty()
        || name.len() > MAX_S3_BACKUP_FILENAME_LEN
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return false;
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return false;
    }
    let Some(rest) = name.strip_prefix(prefix) else {
        return false;
    };
    let Some(stem) = rest.strip_suffix(S3_BACKUP_SUFFIX) else {
        return false;
    };
    !stem.is_empty()
}

/// Returns `true` only for regular scheduled/manual backup filenames
/// (`mchub-backup-<stem>.sqlite`) containing safe ASCII characters and zero path traversal.
pub fn is_regular_s3_backup_filename(name: &str) -> bool {
    has_valid_backup_stem(name, S3_REGULAR_BACKUP_PREFIX)
}

/// Returns `true` only for automatic pre-migration snapshot filenames
/// (`pre-migration-<stem>.sqlite`) containing safe ASCII characters and zero path traversal.
pub fn is_pre_migration_s3_backup_filename(name: &str) -> bool {
    has_valid_backup_stem(name, S3_PRE_MIGRATION_BACKUP_PREFIX)
}

/// Returns `true` only for allowlisted off-site backup filenames
/// (`mchub-backup-*.sqlite` or `pre-migration-*.sqlite`).
pub fn is_valid_s3_backup_filename(name: &str) -> bool {
    is_regular_s3_backup_filename(name) || is_pre_migration_s3_backup_filename(name)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct S3BackupObject {
    pub filename: String,
    pub key: String,
    pub bytes: u64,
    pub last_modified: String,
    #[serde(default)]
    pub is_pre_migration: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct S3BackupsListResponse {
    pub configured: bool,
    pub bucket: Option<String>,
    pub prefix: Option<String>,
    pub region: Option<String>,
    pub retain_count: usize,
    #[serde(default)]
    pub backups: Vec<S3BackupObject>,
    #[serde(default)]
    pub pre_migration_backups: Vec<S3BackupObject>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct S3ProbeResponse {
    pub ok: bool,
    pub latency_ms: u64,
    pub message: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct S3PruneResponse {
    pub ok: bool,
    pub retain_count: usize,
    pub deleted: Vec<String>,
    pub kept_count: usize,
    #[serde(default)]
    pub failed_count: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_filename_allowlist_enforces_strict_rules() {
        assert!(is_regular_s3_backup_filename(
            "mchub-backup-20260415-123456-abc123.sqlite"
        ));
        assert!(is_valid_s3_backup_filename(
            "mchub-backup-20260415-123456-abc123.sqlite"
        ));
        assert!(!is_pre_migration_s3_backup_filename(
            "mchub-backup-20260415-123456-abc123.sqlite"
        ));

        assert!(is_pre_migration_s3_backup_filename(
            "pre-migration-v11-to-v12-20260415-123456-abc123.sqlite"
        ));
        assert!(is_valid_s3_backup_filename(
            "pre-migration-v11-to-v12-20260415-123456-abc123.sqlite"
        ));
        assert!(!is_regular_s3_backup_filename(
            "pre-migration-v11-to-v12-20260415-123456-abc123.sqlite"
        ));

        for rejected in [
            "",
            "mchub-backup-.sqlite",
            "pre-migration-.sqlite",
            ".mchub-probe-1234",
            ".mchub-probe-1234.sqlite",
            "mchub-backup-../secret.sqlite",
            "mchub-backup-a..b.sqlite",
            "mchub-backup-..sqlite",
            "sub/mchub-backup-1.sqlite",
            "mchub-backup-1\\2.sqlite",
            "mchub-backup-1\0.sqlite",
            "mchub-backup-1.sqlite.tmp",
            "mchub-backup-1 2.sqlite",
            "mchub-backup-1%2F2.sqlite",
            "../etc/passwd",
            "other.sqlite",
        ] {
            assert!(
                !is_valid_s3_backup_filename(rejected),
                "expected '{rejected}' to be rejected"
            );
        }

        let too_long = format!("mchub-backup-{}.sqlite", "a".repeat(120));
        assert!(!is_valid_s3_backup_filename(&too_long));
    }
}
