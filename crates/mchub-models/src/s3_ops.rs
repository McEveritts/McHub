//! Shared DTOs for S3 Off-Site Backups Phase 2 (listing, health probe, remote retention pruning).

use serde::{Deserialize, Serialize};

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
