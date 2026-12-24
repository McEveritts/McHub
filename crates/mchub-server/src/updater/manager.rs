use std::cmp::Ordering;
use std::collections::HashMap;
use std::env;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use anyhow::{bail, Context, Result};
use chrono::{DateTime, SecondsFormat, Utc};
use mchub_models::{
    UpdateBuildInfo, UpdateChannel, UpdateOperationAction, UpdateOperationState,
    UpdateOperationSummary, UpdateSchemaChange, UpdateSignaturePolicy, UpdateSignatureStatus,
    UpdateSlotInfo,
};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::backup::parse_pre_migration_from_version;
use crate::db::{LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
use crate::tube::pot_helper::HELPER_DIR;
use crate::updater::archive::{
    ensure_no_symlink_ancestors, extract_release_tarball, open_nofollow_flag, verify_elf_arch,
};
use crate::updater::github::{
    validate_github_base_url, FetchReleasesResult, GitHubClient, GitHubClientConfig, GitHubError,
};
use crate::updater::signing::{
    parse_trusted_keys_env, resolve_trusted_keys, verify_sha256sums_signature, MAX_MINISIG_BYTES,
    MINISIG_ASSET,
};
use crate::updater::version::{
    asset_name_for, classify_schema_change, current_build_info, find_release_by_tag,
    is_valid_repo_slug, is_valid_service_name, is_valid_sha256_hex, parse_release_tag,
    parse_sha256sums, parse_version_lenient, select_release_for_channel, verify_sha256_hex,
    ParsedVersion, ReleaseManifest, DEFAULT_ALLOWED_AUTHORS, DEFAULT_UPDATE_REPO,
    UPDATER_PROTOCOL_VERSION,
};

pub const EXIT_OK: i32 = 0;
pub const EXIT_PRE_SWAP_FAILED: i32 = 1;
pub const EXIT_ROLLED_BACK: i32 = 2;
pub const EXIT_RECOVERY_REQUIRED: i32 = 3;
pub const EXIT_CONFIG_ERROR: i32 = 4;
pub const EXIT_LOCK_BUSY: i32 = 5;
pub const DEFAULT_KEEP_SLOTS: usize = 3;
pub const DEFAULT_KEEP_RECEIPTS: usize = 20;
pub const MAX_REQUEST_BYTES: usize = 4 * 1024;
pub const MAX_LOG_TAIL_BYTES: usize = 64 * 1024;

const EXIT_HELPER_NO_REQUEST: i32 = 10;
const DEFAULT_KEEP_CLAIMED_REQUESTS: usize = 10;
const DEFAULT_KEEP_QUARANTINE_DIRS: usize = 3;
const MAX_AGENT_METADATA_BYTES: usize = 8 * 1024;
const MAX_RECOVERY_JOURNAL_BYTES: usize = 16 * 1024;
const MAX_RECEIPT_BYTES: usize = 32 * 1024;
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_SHA256SUMS_BYTES: usize = 128 * 1024;
const MAX_HELPER_STDOUT_BYTES: usize = 64 * 1024;
const MAX_HELPER_STDERR_BYTES: usize = 16 * 1024;
const MAX_ERROR_LEN: usize = 512;
const STALE_INCOMING_MAX_AGE_SECS: u64 = 2 * 60 * 60;
const EXTRA_FREE_SPACE_BYTES: u64 = 64 * 1024 * 1024;
const READY_TIMEOUT_SECS: u64 = 90;
const READY_POLL_INTERVAL_MS: u64 = 1_500;
const STABILITY_WINDOW_SECS: u64 = 15;
const STABILITY_POLL_INTERVAL_SECS: u64 = 3;
const SYSTEMCTL_TIMEOUT_SECS: u64 = 60;
const HELPER_DEFAULT_TIMEOUT_SECS: u64 = 30;
const HELPER_SNAPSHOT_TIMEOUT_SECS: u64 = 180;
const SMOKE_TEST_TIMEOUT_SECS: u64 = 10;
const PROVENANCE_TIMEOUT_SECS: u64 = 60;
const DEFAULT_ROOT_DIR: &str = "/opt/mchub";
const DEFAULT_DATA_DIR: &str = "/var/lib/mchub";
const DEFAULT_STATE_DIR: &str = "/var/lib/mchub-updater";
const DEFAULT_SERVICE_NAME: &str = "mchub";
const DEFAULT_SERVICE_USER: &str = "mchub";
const DEFAULT_UPDATER_ENV_FILE: &str = "/etc/mchub/updater.env";
const DEFAULT_ENV_FILE: &str = "/etc/mchub/mchub.env";
const DEFAULT_BIND_ADDR: &str = "127.0.0.1:8080";
const DEFAULT_API_BASE: &str = "https://api.github.com";
const DEFAULT_DOWNLOAD_BASE: &str = "https://github.com";
const SAFE_PATH_ENV: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";
const SYSTEMD_UNIT_DIR: &str = "/etc/systemd/system";
const LAYOUT_LEGACY_MESSAGE: &str =
    "Install uses flat layout. Run: sudo /opt/mchub/mchub-server release adopt";
const UPDATER_NOT_INSTALLED_MESSAGE: &str =
    "Systemd updater unit is not initialized or data_dir differs. \
     Run: sudo /opt/mchub/mchub-server release adopt";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UpdateRequestFile {
    pub operation_id: String,
    pub action: UpdateOperationAction,
    #[serde(default)]
    pub channel: Option<UpdateChannel>,
    #[serde(default)]
    pub target_tag: Option<String>,
    pub expected_current_version: String,
    #[serde(default)]
    pub allow_schema_restore: bool,
    #[serde(default)]
    pub acknowledge_data_loss_since: Option<String>,
    #[serde(default)]
    pub restore_snapshot: bool,
    #[serde(default)]
    pub requested_by: Option<String>,
    pub requested_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentMetadata {
    pub protocol: u32,
    pub root_dir: PathBuf,
    pub data_dir: PathBuf,
    pub state_dir: PathBuf,
    pub service_name: String,
    pub service_user: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoveryJournal {
    pub operation_id: String,
    pub action: UpdateOperationAction,
    pub state: UpdateOperationState,
    #[serde(default)]
    pub from_version: String,
    #[serde(default)]
    pub to_version: Option<String>,
    #[serde(default)]
    pub previous_slot: Option<String>,
    #[serde(default)]
    pub candidate_slot: Option<String>,
    #[serde(default)]
    pub snapshot_path: Option<PathBuf>,
    #[serde(default)]
    pub snapshot_schema_version: Option<i64>,
    #[serde(default)]
    pub snapshot_sha256: Option<String>,
    pub started_at: String,
    pub updated_at: String,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct SnapshotMeta {
    operation_id: String,
    schema_version: i64,
    min_reader_version: i64,
    sha256: String,
    bytes: u64,
    created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct DbSchemaReport {
    exists: bool,
    schema_version: i64,
    min_reader_version: i64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RestoreSource {
    path: PathBuf,
    created_at: String,
}

#[derive(Clone, Debug)]
struct ManagerConfig {
    root_dir: PathBuf,
    data_dir: PathBuf,
    state_dir: PathBuf,
    service_name: String,
    service_user: String,
    repo: String,
    api_base: String,
    download_base: String,
    github_token: Option<String>,
    allow_insecure_loopback: bool,
    allowed_authors: Vec<String>,
    bind_addr: SocketAddr,
    allow_ui_downgrade: bool,
    require_provenance: bool,
    signature_policy: UpdateSignaturePolicy,
    trusted_keys: Vec<String>,
    /// `MCHUB_UPDATE_CHANNEL` as written, checked by `default_channel` when it is needed.
    channel_setting: Option<String>,
}

#[derive(Clone, Debug)]
struct ApplyOptions {
    operation_id: String,
    channel: UpdateChannel,
    target_tag: Option<String>,
    expected_current_version: Option<String>,
    force: bool,
    allow_schema_restore: bool,
    acknowledge_data_loss_since: Option<String>,
    requested_by: Option<String>,
    from_ui: bool,
}

#[derive(Clone, Debug)]
struct RollbackOptions {
    operation_id: String,
    expected_current_version: Option<String>,
    restore_snapshot: bool,
    force: bool,
    requested_by: Option<String>,
    from_ui: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum ClaimResult {
    NoRequest,
    Claimed {
        claimed_path: PathBuf,
        bytes: Vec<u8>,
    },
    TooLarge {
        claimed_path: PathBuf,
    },
}

#[derive(Debug)]
struct BoundedCommandOutput {
    exit_code: Option<i32>,
    stdout: Vec<u8>,
    stderr: Vec<u8>,
}

impl BoundedCommandOutput {
    fn success(&self) -> bool {
        self.exit_code == Some(0)
    }

    fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).trim().to_string()
    }

    fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).trim().to_string()
    }
}

struct TempDirGuard {
    path: Option<PathBuf>,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn cleanup(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

struct OperationTracker {
    state_dir: PathBuf,
    service_gid: u32,
    redact_token: Option<String>,
    preserve_recovery_journal: bool,
    summary: UpdateOperationSummary,
    journal: RecoveryJournal,
}

impl OperationTracker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        state_dir: PathBuf,
        service_gid: u32,
        redact_token: Option<String>,
        operation_id: String,
        action: UpdateOperationAction,
        channel: Option<UpdateChannel>,
        from_version: String,
        to_version: Option<String>,
        previous_slot: Option<String>,
        candidate_slot: Option<String>,
    ) -> Self {
        let now = now_rfc3339();
        let summary = UpdateOperationSummary {
            id: operation_id.clone(),
            action,
            state: UpdateOperationState::Claimed,
            channel,
            from_version: from_version.clone(),
            to_version: to_version.clone(),
            started_at: now.clone(),
            updated_at: now.clone(),
            completed_at: None,
            exit_code: None,
            error: None,
            snapshot_path: None,
            snapshot_schema_version: None,
            has_log: false,
            signature_status: None,
            signature_key_id: None,
        };
        let journal = RecoveryJournal {
            operation_id,
            action,
            state: UpdateOperationState::Claimed,
            from_version,
            to_version,
            previous_slot,
            candidate_slot,
            snapshot_path: None,
            snapshot_schema_version: None,
            snapshot_sha256: None,
            started_at: now.clone(),
            updated_at: now,
            error: None,
        };
        Self {
            state_dir,
            service_gid,
            redact_token,
            preserve_recovery_journal: false,
            summary,
            journal,
        }
    }

    fn is_pre_swap_preserved_state(state: UpdateOperationState) -> bool {
        matches!(
            state,
            UpdateOperationState::Claimed
                | UpdateOperationState::Resolving
                | UpdateOperationState::Stopping
                | UpdateOperationState::Snapshotting
                | UpdateOperationState::FailedPreflight
                | UpdateOperationState::Rejected
                | UpdateOperationState::Failed
        )
    }

    fn log(&mut self, message: &str) {
        let sanitized = sanitize_error_message(message, self.redact_token.as_deref());
        let line = format!("[{}] {}\n", now_rfc3339(), sanitized);
        let log_path = self
            .state_dir
            .join("logs")
            .join(format!("{}.log", self.summary.id));
        if append_log_line(&log_path, line.as_bytes(), self.service_gid).is_ok() {
            self.summary.has_log = true;
        }
    }

    fn set_target(&mut self, tag: &str, version: &str) {
        self.summary.to_version = Some(version.to_string());
        self.journal.to_version = Some(version.to_string());
        if !self.preserve_recovery_journal {
            self.journal.candidate_slot = Some(tag.to_string());
        }
    }

    fn set_signature(&mut self, status: UpdateSignatureStatus, key_id: Option<String>) {
        self.summary.signature_status = Some(status);
        self.summary.signature_key_id = key_id;
    }

    fn set_snapshot(&mut self, path: PathBuf, schema_version: i64, sha256: String) {
        self.summary.snapshot_path = Some(path.display().to_string());
        self.summary.snapshot_schema_version = Some(schema_version);
        if !self.preserve_recovery_journal {
            self.journal.snapshot_path = Some(path);
            self.journal.snapshot_schema_version = Some(schema_version);
            self.journal.snapshot_sha256 = Some(sha256);
        }
    }

    fn persist_state_and_receipt(&self, write_journal: bool) -> Result<()> {
        let receipt_path = self
            .state_dir
            .join("receipts")
            .join(format!("{}.json", self.summary.id));
        let receipt_bytes = serde_json::to_vec_pretty(&self.summary)
            .context("Failed to serialize operation receipt")?;
        atomic_write_file(&receipt_path, &receipt_bytes, 0o640)?;
        ensure_group_owner(&receipt_path, self.service_gid);

        if write_journal {
            let journal_path = self.state_dir.join("state.json");
            let journal_bytes = serde_json::to_vec_pretty(&self.journal)
                .context("Failed to serialize recovery journal")?;
            atomic_write_file(&journal_path, &journal_bytes, 0o640)?;
            ensure_group_owner(&journal_path, self.service_gid);
        }
        Ok(())
    }

    fn transition(&mut self, state: UpdateOperationState, note: &str) -> Result<()> {
        let now = now_rfc3339();
        self.summary.state = state;
        self.summary.updated_at = now.clone();
        self.journal.state = state;
        self.journal.updated_at = now;
        self.log(&format!("state={}: {}", state.as_str(), note));
        let write_journal = if self.preserve_recovery_journal {
            if state == UpdateOperationState::Swapping {
                self.preserve_recovery_journal = false;
                true
            } else {
                !Self::is_pre_swap_preserved_state(state)
            }
        } else {
            true
        };
        self.persist_state_and_receipt(write_journal)
    }

    fn finish(
        &mut self,
        state: UpdateOperationState,
        exit_code: i32,
        error: Option<&str>,
        note: &str,
        write_journal: bool,
    ) {
        let now = now_rfc3339();
        let clean_err = error.map(|e| sanitize_error_message(e, self.redact_token.as_deref()));
        self.summary.state = state;
        self.summary.updated_at = now.clone();
        self.summary.completed_at = Some(now.clone());
        self.summary.exit_code = Some(exit_code);
        self.summary.error = clean_err.clone();
        self.journal.state = state;
        self.journal.updated_at = now;
        self.journal.error = clean_err.clone();

        match &clean_err {
            Some(err) => self.log(&format!(
                "state={} exit={}: {} ({})",
                state.as_str(),
                exit_code,
                note,
                err
            )),
            None => self.log(&format!(
                "state={} exit={}: {}",
                state.as_str(),
                exit_code,
                note
            )),
        }
        let effective_write_journal = if self.preserve_recovery_journal {
            if state == UpdateOperationState::Succeeded {
                self.preserve_recovery_journal = false;
                write_journal
            } else if Self::is_pre_swap_preserved_state(state) {
                false
            } else {
                write_journal
            }
        } else {
            write_journal
        };
        if let Err(err) = self.persist_state_and_receipt(effective_write_journal) {
            eprintln!("mchub updater: failed to persist terminal receipt: {err}");
        }
    }
}

pub fn is_valid_operation_id(raw: &str) -> bool {
    if raw.len() != 36 || !raw.is_ascii() {
        return false;
    }
    match uuid::Uuid::parse_str(raw) {
        Ok(parsed) => parsed.hyphenated().to_string() == raw,
        Err(_) => false,
    }
}

pub fn detect_current_slot(root_dir: &Path) -> Option<String> {
    if let Some(tag) = resolve_slot_symlink(root_dir, &root_dir.join("current")) {
        return Some(tag);
    }
    let exe = env::current_exe().ok()?;
    let parent = exe.parent()?;
    extract_slot_tag_under_releases(root_dir, parent)
}

pub fn read_agent_metadata(state_dir: &Path) -> Option<AgentMetadata> {
    if ensure_dir_not_symlink(state_dir).is_err() {
        return None;
    }
    let bytes =
        read_bounded_regular_file(&state_dir.join("agent.json"), MAX_AGENT_METADATA_BYTES).ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn read_recovery_journal(state_dir: &Path) -> Option<RecoveryJournal> {
    if ensure_dir_not_symlink(state_dir).is_err() {
        return None;
    }
    let bytes =
        read_bounded_regular_file(&state_dir.join("state.json"), MAX_RECOVERY_JOURNAL_BYTES)
            .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn is_manager_lock_held(state_dir: &Path) -> bool {
    if ensure_dir_not_symlink(state_dir).is_err() {
        return false;
    }
    let lock_path = state_dir.join(".lock");
    let Ok(meta) = fs::symlink_metadata(&lock_path) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return false;
    }
    let Ok(file) = open_regular_nofollow(&lock_path) else {
        return false;
    };
    match file.try_lock_shared() {
        Ok(()) | Err(TryLockError::Error(_)) => false,
        Err(TryLockError::WouldBlock) => true,
    }
}

pub fn is_recovery_required(journal: Option<&RecoveryJournal>) -> bool {
    matches!(
        journal.map(|j| j.state),
        Some(
            UpdateOperationState::Swapping
                | UpdateOperationState::Starting
                | UpdateOperationState::Probing
                | UpdateOperationState::RollingBack
                | UpdateOperationState::RecoveryRequired
        )
    )
}

pub fn read_slot_manifest(slot_dir: &Path) -> Option<ReleaseManifest> {
    if ensure_dir_not_symlink(slot_dir).is_err() {
        return None;
    }
    let bytes =
        read_bounded_regular_file(&slot_dir.join("release-manifest.json"), MAX_MANIFEST_BYTES)
            .ok()?;
    serde_json::from_slice(&bytes).ok()
}

pub fn read_previous_slot_info(root_dir: &Path, state_dir: &Path) -> Option<UpdateSlotInfo> {
    let tag = resolve_slot_symlink(root_dir, &root_dir.join("previous"))?;
    let slot_dir = root_dir.join("releases").join(&tag);
    let meta = fs::symlink_metadata(&slot_dir).ok()?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return None;
    }
    let manifest = read_slot_manifest(&slot_dir);
    let version = strip_v(&tag).to_string();
    let matching_receipt = read_recent_receipts(state_dir, 10).into_iter().find(|op| {
        op.action == UpdateOperationAction::Apply
            && op.state == UpdateOperationState::Succeeded
            && strip_v(&op.from_version) == version
            && op
                .snapshot_path
                .as_deref()
                .is_some_and(|p| !p.trim().is_empty())
    });

    Some(UpdateSlotInfo {
        version,
        tag,
        db_schema_version: manifest.as_ref().map(|m| m.db_schema_version),
        updater_protocol: manifest.as_ref().map(|m| m.updater_protocol),
        snapshot_available: matching_receipt.is_some(),
        snapshot_created_at: matching_receipt.as_ref().and_then(|op| {
            op.completed_at
                .clone()
                .or_else(|| Some(op.started_at.clone()))
        }),
        snapshot_schema_version: matching_receipt.and_then(|op| op.snapshot_schema_version),
    })
}

pub fn read_receipt(state_dir: &Path, operation_id: &str) -> Option<UpdateOperationSummary> {
    if !is_valid_operation_id(operation_id) {
        return None;
    }
    if ensure_dir_not_symlink(state_dir).is_err() {
        return None;
    }
    let receipts_dir = state_dir.join("receipts");
    if ensure_dir_not_symlink(&receipts_dir).is_err() {
        return None;
    }
    let path = receipts_dir.join(format!("{operation_id}.json"));
    let bytes = read_bounded_regular_file(&path, MAX_RECEIPT_BYTES).ok()?;
    let receipt: UpdateOperationSummary = serde_json::from_slice(&bytes).ok()?;
    if receipt.id != operation_id {
        return None;
    }
    Some(receipt)
}

pub fn read_recent_receipts(state_dir: &Path, limit: usize) -> Vec<UpdateOperationSummary> {
    if limit == 0 || ensure_dir_not_symlink(state_dir).is_err() {
        return Vec::new();
    }
    let receipts_dir = state_dir.join("receipts");
    if ensure_dir_not_symlink(&receipts_dir).is_err() {
        return Vec::new();
    }
    let Ok(entries) = fs::read_dir(&receipts_dir) else {
        return Vec::new();
    };
    let mut receipts = Vec::new();
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_file() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name_str) = file_name.to_str() else {
            continue;
        };
        let Some(stem) = name_str.strip_suffix(".json") else {
            continue;
        };
        if !is_valid_operation_id(stem) {
            continue;
        }
        if let Some(receipt) = read_receipt(state_dir, stem) {
            receipts.push(receipt);
        }
    }
    receipts.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    receipts.truncate(limit);
    receipts
}

pub fn read_operation_log_tail(
    state_dir: &Path,
    operation_id: &str,
    max_bytes: usize,
) -> Option<String> {
    if !is_valid_operation_id(operation_id) {
        return None;
    }
    if ensure_dir_not_symlink(state_dir).is_err() {
        return None;
    }
    let logs_dir = state_dir.join("logs");
    if ensure_dir_not_symlink(&logs_dir).is_err() {
        return None;
    }
    let path = logs_dir.join(format!("{operation_id}.log"));
    let mut file = open_regular_nofollow(&path).ok()?;
    let cap = max_bytes.min(MAX_LOG_TAIL_BYTES);
    if cap == 0 {
        return Some(String::new());
    }
    let len = file.metadata().ok()?.len();
    let truncated = len > cap as u64;
    if truncated {
        file.seek(SeekFrom::End(-(cap as i64))).ok()?;
    }
    let mut buf = Vec::with_capacity(len.min(cap as u64) as usize);
    file.take(cap as u64).read_to_end(&mut buf).ok()?;
    let slice = if truncated {
        let mut start = 0usize;
        while start < buf.len() && start < 3 && (buf[start] & 0b1100_0000) == 0b1000_0000 {
            start += 1;
        }
        &buf[start..]
    } else {
        &buf[..]
    };
    Some(String::from_utf8_lossy(slice).into_owned())
}

pub fn read_pending_request_as_operation(data_dir: &Path) -> Option<UpdateOperationSummary> {
    if ensure_dir_not_symlink(data_dir).is_err() {
        return None;
    }
    let updater_dir = data_dir.join("updater");
    if ensure_dir_not_symlink(&updater_dir).is_err() {
        return None;
    }
    let path = updater_dir.join("request.json");
    let bytes = read_bounded_regular_file(&path, MAX_REQUEST_BYTES).ok()?;
    let req: UpdateRequestFile = serde_json::from_slice(&bytes).ok()?;
    if !is_valid_operation_id(&req.operation_id) {
        return None;
    }
    Some(UpdateOperationSummary {
        id: req.operation_id,
        action: req.action,
        state: UpdateOperationState::Requested,
        channel: req.channel,
        from_version: strip_v(&req.expected_current_version).to_string(),
        to_version: req.target_tag.map(|t| strip_v(&t).to_string()),
        started_at: req.requested_at.clone(),
        updated_at: req.requested_at,
        completed_at: None,
        exit_code: None,
        error: None,
        snapshot_path: None,
        snapshot_schema_version: None,
        has_log: false,
        signature_status: None,
        signature_key_id: None,
    })
}

pub fn check_layout_ok(
    root_dir: &Path,
    data_dir: &Path,
    state_dir: &Path,
    service_name: &str,
) -> std::result::Result<(), (String, String)> {
    let legacy_err = || {
        (
            "legacy_layout".to_string(),
            LAYOUT_LEGACY_MESSAGE.to_string(),
        )
    };
    let not_installed_err = || {
        (
            "updater_not_installed".to_string(),
            UPDATER_NOT_INSTALLED_MESSAGE.to_string(),
        )
    };

    if ensure_dir_not_symlink(root_dir).is_err() {
        return Err(legacy_err());
    }
    let releases_dir = root_dir.join("releases");
    if ensure_dir_not_symlink(&releases_dir).is_err() {
        return Err(legacy_err());
    }
    let current_tag =
        resolve_slot_symlink(root_dir, &root_dir.join("current")).ok_or_else(legacy_err)?;
    let slot_dir = releases_dir.join(&current_tag);
    if ensure_dir_not_symlink(&slot_dir).is_err() {
        return Err(legacy_err());
    }

    let meta = read_agent_metadata(state_dir).ok_or_else(not_installed_err)?;
    if meta.protocol < 1
        || !paths_match(&meta.root_dir, root_dir)
        || !paths_match(&meta.data_dir, data_dir)
        || meta.service_name != service_name
    {
        return Err(not_installed_err());
    }

    Ok(())
}

pub fn atomic_write_file(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_dir_not_symlink(parent)?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .context("Target file path must have a valid UTF-8 filename")?;
    let tmp_path = parent.join(format!(".{file_name}.tmp.{}", uuid::Uuid::new_v4()));

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode).custom_flags(open_nofollow_flag());
    }

    let mut file = opts
        .open(&tmp_path)
        .with_context(|| format!("Failed to create temp file {}", tmp_path.display()))?;

    let write_res = (|| -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        file.write_all(bytes)?;
        file.sync_all()
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err)
            .with_context(|| format!("Failed to write temp file {}", tmp_path.display()));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).with_context(|| {
            format!(
                "Failed to atomically rename {} to {}",
                tmp_path.display(),
                path.display()
            )
        });
    }

    fsync_dir_best_effort(parent);
    Ok(())
}

pub fn atomic_swap_symlink(link_path: &Path, target: &Path) -> Result<()> {
    #[cfg(not(unix))]
    {
        let _ = (link_path, target);
        bail!("atomic_swap_symlink is only supported on Unix");
    }

    #[cfg(unix)]
    {
        let parent = link_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        ensure_dir_not_symlink(parent)?;
        let name = link_path
            .file_name()
            .and_then(|n| n.to_str())
            .context("Symlink path must have a valid UTF-8 filename")?;
        let tmp_link = parent.join(format!(".{name}.tmp.{}", uuid::Uuid::new_v4()));

        std::os::unix::fs::symlink(target, &tmp_link).with_context(|| {
            format!(
                "Failed to create staging symlink {} -> {}",
                tmp_link.display(),
                target.display()
            )
        })?;

        if let Err(err) = fs::rename(&tmp_link, link_path) {
            let _ = fs::remove_file(&tmp_link);
            return Err(err).with_context(|| {
                format!(
                    "Failed to atomically swap symlink {} -> {}",
                    link_path.display(),
                    target.display()
                )
            });
        }

        fsync_dir_best_effort(parent);
        Ok(())
    }
}

pub fn prune_old_slots(
    releases_dir: &Path,
    keep: usize,
    protected_names: &[&str],
) -> Result<Vec<String>> {
    ensure_dir_not_symlink(releases_dir)?;
    let now = SystemTime::now();
    let max_incoming_age = Duration::from_secs(STALE_INCOMING_MAX_AGE_SECS);
    let mut slots: Vec<(ParsedVersion, String)> = Vec::new();

    for entry_res in fs::read_dir(releases_dir).with_context(|| {
        format!(
            "Failed to list releases directory {}",
            releases_dir.display()
        )
    })? {
        let entry = match entry_res {
            Ok(e) => e,
            Err(_) => continue,
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() || !file_type.is_dir() {
            continue;
        }
        let file_name = entry.file_name();
        let Some(name) = file_name.to_str() else {
            continue;
        };
        if name.starts_with(".incoming-") {
            if let Ok(meta) = entry.metadata() {
                if let Ok(modified) = meta.modified() {
                    if let Ok(age) = now.duration_since(modified) {
                        if age >= max_incoming_age {
                            let _ = fs::remove_dir_all(entry.path());
                        }
                    }
                }
            }
            continue;
        }
        if let Some(parsed) = parse_release_tag(name) {
            slots.push((parsed, name.to_string()));
        }
    }

    slots.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    let mut removed = Vec::new();
    for (idx, (_, name)) in slots.into_iter().enumerate() {
        if idx < keep || protected_names.contains(&name.as_str()) {
            continue;
        }
        let slot_path = releases_dir.join(&name);
        let Ok(meta) = fs::symlink_metadata(&slot_path) else {
            continue;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            continue;
        }
        fs::remove_dir_all(&slot_path)
            .with_context(|| format!("Failed to prune old release slot {}", slot_path.display()))?;
        removed.push(name);
    }

    Ok(removed)
}

pub fn maybe_run_cli(args: &[String]) -> Option<i32> {
    let first = args.get(1).map(String::as_str)?;
    match first {
        "build-info" => Some(cmd_build_info(&args[2..])),
        "release" => Some(cmd_release(&args[2..])),
        _ => None,
    }
}

fn cmd_build_info(args: &[String]) -> i32 {
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            "-h" | "--help" => {
                println!("Usage: mchub-server build-info [--json]");
                return EXIT_OK;
            }
            other => {
                eprintln!("Unknown argument for build-info: {other}");
                return EXIT_CONFIG_ERROR;
            }
        }
    }
    let info = current_build_info(None);
    if as_json {
        match serde_json::to_string_pretty(&info) {
            Ok(text) => {
                println!("{text}");
                EXIT_OK
            }
            Err(err) => {
                eprintln!("Failed to serialize build info: {err}");
                EXIT_PRE_SWAP_FAILED
            }
        }
    } else {
        println!("version: {}", info.version);
        println!("tag: {}", info.tag);
        println!("git_sha: {}", info.git_sha);
        println!("build_id: {}", info.build_id);
        println!("channel: {}", info.build_channel);
        println!("built_at: {}", info.built_at);
        println!("arch: {}", info.arch);
        println!("updater_protocol: {}", info.updater_protocol);
        println!("db_schema_version: {}", info.db_schema_version);
        println!("db_min_reader_version: {}", info.db_min_reader_version);
        EXIT_OK
    }
}

fn cmd_release(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        print_release_usage();
        return EXIT_CONFIG_ERROR;
    };
    match sub {
        "semver-cmp" => cmd_semver_cmp(&args[1..]),
        "_helper" => cmd_helper(&args[1..]),
        "status" => cmd_status(&args[1..]),
        "doctor" => cmd_doctor(&args[1..]),
        "adopt" => cmd_adopt(&args[1..]),
        "process-request" => cmd_process_request(&args[1..]),
        "apply" => cmd_apply(&args[1..]),
        "rollback" => cmd_rollback(&args[1..]),
        "-h" | "--help" => {
            print_release_usage();
            EXIT_OK
        }
        other => {
            eprintln!("Unknown release subcommand: {other}");
            print_release_usage();
            EXIT_CONFIG_ERROR
        }
    }
}

fn print_release_usage() {
    eprintln!(
        "Usage: mchub-server release <status|doctor|adopt|apply|rollback|process-request|semver-cmp> [options]"
    );
}

fn cmd_semver_cmp(args: &[String]) -> i32 {
    if args.len() != 2 {
        eprintln!("Usage: mchub-server release semver-cmp <tag-a> <tag-b>");
        return EXIT_CONFIG_ERROR;
    }
    let Some(a) = parse_release_tag(&args[0]) else {
        eprintln!("Invalid release tag: {}", args[0]);
        return EXIT_CONFIG_ERROR;
    };
    let Some(b) = parse_release_tag(&args[1]) else {
        eprintln!("Invalid release tag: {}", args[1]);
        return EXIT_CONFIG_ERROR;
    };
    let out = match a.cmp(&b) {
        Ordering::Less => "-1",
        Ordering::Equal => "0",
        Ordering::Greater => "1",
    };
    println!("{out}");
    EXIT_OK
}

fn cmd_helper(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!("Missing _helper subcommand");
        return EXIT_CONFIG_ERROR;
    };
    match sub {
        "claim-request" => {
            let Some(data_dir) = parse_single_path_flag(&args[1..], "--data-dir") else {
                eprintln!("Usage: release _helper claim-request --data-dir <dir>");
                return EXIT_CONFIG_ERROR;
            };
            match claim_request_file(&data_dir) {
                Ok(ClaimResult::NoRequest) => EXIT_HELPER_NO_REQUEST,
                Ok(ClaimResult::TooLarge { claimed_path }) => {
                    eprintln!(
                        "Claimed update request {} exceeds maximum size of {} bytes",
                        claimed_path.display(),
                        MAX_REQUEST_BYTES
                    );
                    EXIT_PRE_SWAP_FAILED
                }
                Ok(ClaimResult::Claimed { bytes, .. }) => {
                    let mut stdout = io::stdout().lock();
                    if let Err(err) = stdout.write_all(&bytes).and_then(|()| stdout.flush()) {
                        eprintln!("Failed to write claimed request bytes: {err}");
                        return EXIT_PRE_SWAP_FAILED;
                    }
                    EXIT_OK
                }
                Err(err) => {
                    eprintln!("Failed to claim request: {err}");
                    EXIT_PRE_SWAP_FAILED
                }
            }
        }
        "db-schema" => {
            let Some(data_dir) = parse_single_path_flag(&args[1..], "--data-dir") else {
                eprintln!("Usage: release _helper db-schema --data-dir <dir>");
                return EXIT_CONFIG_ERROR;
            };
            match inspect_db_schema(&data_dir)
                .and_then(|r| serde_json::to_string(&r).context("serialize db schema report"))
            {
                Ok(json) => {
                    println!("{json}");
                    EXIT_OK
                }
                Err(err) => {
                    eprintln!("Failed to inspect SQLite schema: {err}");
                    EXIT_PRE_SWAP_FAILED
                }
            }
        }
        "snapshot-db" => {
            let flags = match parse_flag_map(&args[1..], &["--data-dir", "--op-id"]) {
                Ok(map) => map,
                Err(err) => {
                    eprintln!("{err}");
                    return EXIT_CONFIG_ERROR;
                }
            };
            let (Some(data_dir), Some(op_id)) = (flags.get("--data-dir"), flags.get("--op-id"))
            else {
                eprintln!("Usage: release _helper snapshot-db --data-dir <dir> --op-id <uuid>");
                return EXIT_CONFIG_ERROR;
            };
            match snapshot_db_for_op(Path::new(data_dir), op_id) {
                Ok(Some(meta)) => match serde_json::to_string(&meta) {
                    Ok(json) => {
                        println!("{json}");
                        EXIT_OK
                    }
                    Err(err) => {
                        eprintln!("Failed to serialize snapshot metadata: {err}");
                        EXIT_PRE_SWAP_FAILED
                    }
                },
                Ok(None) => {
                    eprintln!("SQLite database mchub.sqlite does not exist");
                    EXIT_PRE_SWAP_FAILED
                }
                Err(err) => {
                    eprintln!("Failed to snapshot SQLite database: {err}");
                    EXIT_PRE_SWAP_FAILED
                }
            }
        }
        "restore-db" => {
            let flags = match parse_flag_map(&args[1..], &["--data-dir", "--op-id", "--snapshot"]) {
                Ok(map) => map,
                Err(err) => {
                    eprintln!("{err}");
                    return EXIT_CONFIG_ERROR;
                }
            };
            let (Some(data_dir), Some(op_id), Some(snapshot)) = (
                flags.get("--data-dir"),
                flags.get("--op-id"),
                flags.get("--snapshot"),
            ) else {
                eprintln!(
                    "Usage: release _helper restore-db --data-dir <dir> --op-id <uuid> --snapshot <path>"
                );
                return EXIT_CONFIG_ERROR;
            };
            match restore_db_from_snapshot(Path::new(data_dir), op_id, Path::new(snapshot)) {
                Ok(()) => EXIT_OK,
                Err(err) => {
                    eprintln!("Failed to restore SQLite database: {err}");
                    EXIT_PRE_SWAP_FAILED
                }
            }
        }
        "check-snapshot" => {
            let flags =
                match parse_flag_map(&args[1..], &["--data-dir", "--snapshot", "--max-schema"]) {
                    Ok(map) => map,
                    Err(err) => {
                        eprintln!("{err}");
                        return EXIT_CONFIG_ERROR;
                    }
                };
            let (Some(data_dir), Some(snapshot)) =
                (flags.get("--data-dir"), flags.get("--snapshot"))
            else {
                eprintln!(
                    "Usage: release _helper check-snapshot --data-dir <dir> --snapshot <path> [--max-schema <n>]"
                );
                return EXIT_CONFIG_ERROR;
            };
            let max_schema = match flags.get("--max-schema") {
                Some(raw) => match raw.parse::<i64>() {
                    Ok(v) => Some(v),
                    Err(_) => {
                        eprintln!("Invalid --max-schema integer: {raw}");
                        return EXIT_CONFIG_ERROR;
                    }
                },
                None => None,
            };
            match validate_snapshot_file(Path::new(data_dir), Path::new(snapshot), max_schema)
                .and_then(|path| {
                    let created_at = snapshot_created_at_rfc3339(&path)?;
                    serde_json::to_string(&RestoreSource { path, created_at })
                        .context("serialize snapshot source")
                }) {
                Ok(json) => {
                    println!("{json}");
                    EXIT_OK
                }
                Err(err) => {
                    eprintln!("Snapshot verification failed: {err}");
                    EXIT_PRE_SWAP_FAILED
                }
            }
        }
        "find-backup" => {
            let flags = match parse_flag_map(&args[1..], &["--data-dir", "--max-schema"]) {
                Ok(map) => map,
                Err(err) => {
                    eprintln!("{err}");
                    return EXIT_CONFIG_ERROR;
                }
            };
            let (Some(data_dir), Some(max_raw)) =
                (flags.get("--data-dir"), flags.get("--max-schema"))
            else {
                eprintln!("Usage: release _helper find-backup --data-dir <dir> --max-schema <n>");
                return EXIT_CONFIG_ERROR;
            };
            let Ok(max_schema) = max_raw.parse::<i64>() else {
                eprintln!("Invalid --max-schema integer: {max_raw}");
                return EXIT_CONFIG_ERROR;
            };
            match find_compatible_pre_migration_backup_file(Path::new(data_dir), max_schema) {
                Ok(Some(path)) => match snapshot_created_at_rfc3339(&path).and_then(|created_at| {
                    serde_json::to_string(&RestoreSource { path, created_at })
                        .context("serialize backup source")
                }) {
                    Ok(json) => {
                        println!("{json}");
                        EXIT_OK
                    }
                    Err(err) => {
                        eprintln!("Failed to inspect pre-migration backup timestamp: {err}");
                        EXIT_PRE_SWAP_FAILED
                    }
                },
                Ok(None) => EXIT_HELPER_NO_REQUEST,
                Err(err) => {
                    eprintln!("Failed to locate pre-migration backup: {err}");
                    EXIT_PRE_SWAP_FAILED
                }
            }
        }
        "read-pid-exe" => {
            let flags = match parse_flag_map(&args[1..], &["--pid"]) {
                Ok(map) => map,
                Err(err) => {
                    eprintln!("{err}");
                    return EXIT_CONFIG_ERROR;
                }
            };
            let Some(pid_raw) = flags.get("--pid") else {
                eprintln!("Usage: release _helper read-pid-exe --pid <pid>");
                return EXIT_CONFIG_ERROR;
            };
            let Ok(pid) = pid_raw.parse::<u32>() else {
                eprintln!("Invalid --pid integer: {pid_raw}");
                return EXIT_CONFIG_ERROR;
            };
            if pid == 0 {
                eprintln!("--pid must be a positive integer");
                return EXIT_CONFIG_ERROR;
            }
            let proc_exe = format!("/proc/{pid}/exe");
            match fs::read_link(&proc_exe) {
                Ok(target) => {
                    let resolved = fs::canonicalize(&target).unwrap_or(target);
                    match resolved.to_str() {
                        Some(path_str) => {
                            println!("{path_str}");
                            EXIT_OK
                        }
                        None => {
                            eprintln!("Executable path for PID {pid} is not valid UTF-8");
                            EXIT_PRE_SWAP_FAILED
                        }
                    }
                }
                Err(err) => {
                    eprintln!("Failed to read {proc_exe}: {err}");
                    EXIT_PRE_SWAP_FAILED
                }
            }
        }
        other => {
            eprintln!("Unknown _helper subcommand: {other}");
            EXIT_CONFIG_ERROR
        }
    }
}

fn cmd_status(args: &[String]) -> i32 {
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            other => {
                eprintln!("Unknown argument for release status: {other}");
                return EXIT_CONFIG_ERROR;
            }
        }
    }
    let cfg = match ManagerConfig::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Configuration error: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };
    let current_slot = detect_current_slot(&cfg.root_dir);
    let current = current_build_info(current_slot.clone());
    let previous = read_previous_slot_info(&cfg.root_dir, &cfg.state_dir);
    let agent = read_agent_metadata(&cfg.state_dir);
    let journal = read_recovery_journal(&cfg.state_dir);
    let recovery = is_recovery_required(journal.as_ref());
    let layout = check_layout_ok(
        &cfg.root_dir,
        &cfg.data_dir,
        &cfg.state_dir,
        &cfg.service_name,
    );
    let recent_receipts = read_recent_receipts(&cfg.state_dir, 10);

    if as_json {
        let payload = serde_json::json!({
            "root_dir": cfg.root_dir,
            "data_dir": cfg.data_dir,
            "state_dir": cfg.state_dir,
            "service_name": cfg.service_name,
            "repo": cfg.repo,
            "layout_ok": layout.is_ok(),
            "layout_error": layout.err().map(|(code, message)| serde_json::json!({"code": code, "message": message})),
            "recovery_required": recovery,
            "current_slot": current_slot,
            "current": current,
            "previous": previous,
            "binary_schema_version": LATEST_SCHEMA_VERSION,
            "binary_min_reader_version": MIN_READER_SCHEMA_VERSION,
            "agent": agent,
            "journal": journal,
            "recent_operations": recent_receipts,
        });
        match serde_json::to_string_pretty(&payload) {
            Ok(text) => {
                println!("{text}");
                EXIT_OK
            }
            Err(err) => {
                eprintln!("Failed to serialize status: {err}");
                EXIT_PRE_SWAP_FAILED
            }
        }
    } else {
        println!(
            "McHub release status: version={} slot={}",
            current.version,
            current_slot.as_deref().unwrap_or("<none>")
        );
        println!(
            "Root: {} | Data: {} | State: {}",
            cfg.root_dir.display(),
            cfg.data_dir.display(),
            cfg.state_dir.display()
        );
        match &layout {
            Ok(()) => println!("Layout: ok"),
            Err((code, msg)) => println!("Layout: {code} ({msg})"),
        }
        println!(
            "Previous slot: {}",
            previous
                .as_ref()
                .map(|p| format!("{} (snapshot_available={})", p.tag, p.snapshot_available))
                .unwrap_or_else(|| "<none>".to_string())
        );
        println!(
            "Binary schema: v{} (min_reader=v{})",
            LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION
        );
        println!("Recovery required: {recovery}");
        if let Some(j) = &journal {
            println!(
                "Last journal: op={} action={} state={} updated_at={}",
                j.operation_id,
                j.action.as_str(),
                j.state.as_str(),
                j.updated_at
            );
        }
        if !recent_receipts.is_empty() {
            println!("Recent operations:");
            for op in recent_receipts.iter().take(5) {
                println!(
                    "  {} {} {} -> {} [{}]",
                    op.started_at,
                    op.action.as_str(),
                    op.from_version,
                    op.to_version.as_deref().unwrap_or("-"),
                    op.state.as_str()
                );
            }
        }
        EXIT_OK
    }
}

#[derive(Serialize)]
struct DoctorCheck {
    name: &'static str,
    ok: bool,
    detail: String,
}

fn cmd_doctor(args: &[String]) -> i32 {
    let mut as_json = false;
    for arg in args {
        match arg.as_str() {
            "--json" => as_json = true,
            other => {
                eprintln!("Unknown argument for release doctor: {other}");
                return EXIT_CONFIG_ERROR;
            }
        }
    }
    let cfg = match ManagerConfig::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Configuration error: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };

    let mut checks = Vec::new();

    let slug_ok = is_valid_repo_slug(&cfg.repo);
    checks.push(DoctorCheck {
        name: "repo_slug",
        ok: slug_ok,
        detail: if slug_ok {
            format!("Valid repository slug: {}", cfg.repo)
        } else {
            format!("Invalid repository slug: {}", cfg.repo)
        },
    });

    let svc_ok = is_valid_service_name(&cfg.service_name);
    checks.push(DoctorCheck {
        name: "service_name",
        ok: svc_ok,
        detail: if svc_ok {
            format!("Valid service name: {}", cfg.service_name)
        } else {
            format!("Invalid service name: {}", cfg.service_name)
        },
    });

    let releases_dir = cfg.root_dir.join("releases");
    let root_symlink_ok = ensure_no_symlink_ancestors(&cfg.root_dir).is_ok()
        && ensure_no_symlink_ancestors(&releases_dir).is_ok();
    let current_slot = resolve_slot_symlink(&cfg.root_dir, &cfg.root_dir.join("current"));
    let layout_slot_ok = root_symlink_ok
        && ensure_dir_not_symlink(&releases_dir).is_ok()
        && current_slot
            .as_deref()
            .is_some_and(|tag| ensure_dir_not_symlink(&releases_dir.join(tag)).is_ok());
    checks.push(DoctorCheck {
        name: "release_layout",
        ok: layout_slot_ok,
        detail: match (&current_slot, root_symlink_ok, layout_slot_ok) {
            (Some(tag), true, true) => format!("current -> releases/{tag}"),
            (_, false, _) => format!("Symlink ancestor detected along {}", releases_dir.display()),
            _ => LAYOUT_LEGACY_MESSAGE.to_string(),
        },
    });

    let agent_check = match read_agent_metadata(&cfg.state_dir) {
        Some(meta)
            if meta.protocol >= UPDATER_PROTOCOL_VERSION
                && paths_match(&meta.root_dir, &cfg.root_dir)
                && paths_match(&meta.data_dir, &cfg.data_dir)
                && meta.service_name == cfg.service_name =>
        {
            DoctorCheck {
                name: "agent_metadata",
                ok: true,
                detail: format!(
                    "protocol={} user={} data_dir={}",
                    meta.protocol,
                    meta.service_user,
                    meta.data_dir.display()
                ),
            }
        }
        Some(meta) => DoctorCheck {
            name: "agent_metadata",
            ok: false,
            detail: format!(
                "agent.json mismatch (protocol={}, root={}, data={}, service={})",
                meta.protocol,
                meta.root_dir.display(),
                meta.data_dir.display(),
                meta.service_name
            ),
        },
        None => DoctorCheck {
            name: "agent_metadata",
            ok: false,
            detail: UPDATER_NOT_INSTALLED_MESSAGE.to_string(),
        },
    };
    checks.push(agent_check);

    let path_unit = Path::new(SYSTEMD_UNIT_DIR).join(format!("{}-updater.path", cfg.service_name));
    if svc_ok {
        match fs::symlink_metadata(&path_unit) {
            Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => {
                let expected = format!(
                    "PathExists={}",
                    cfg.data_dir.join("updater").join("request.json").display()
                );
                match read_bounded_regular_file(&path_unit, 16 * 1024) {
                    Ok(bytes) => {
                        let content = String::from_utf8_lossy(&bytes);
                        let found_line = content
                            .lines()
                            .map(str::trim)
                            .find(|l| l.starts_with("PathExists="));
                        let ok = found_line == Some(expected.as_str());
                        checks.push(DoctorCheck {
                            name: "systemd_path_unit",
                            ok,
                            detail: if ok {
                                format!("{} matches {expected}", path_unit.display())
                            } else {
                                format!(
                                    "{} has {:?}, expected '{expected}'",
                                    path_unit.display(),
                                    found_line
                                )
                            },
                        });
                    }
                    Err(err) => checks.push(DoctorCheck {
                        name: "systemd_path_unit",
                        ok: false,
                        detail: format!("Cannot read {}: {err}", path_unit.display()),
                    }),
                }
            }
            Ok(_) => checks.push(DoctorCheck {
                name: "systemd_path_unit",
                ok: false,
                detail: format!("{} is not a regular file", path_unit.display()),
            }),
            Err(err) if err.kind() == io::ErrorKind::NotFound => checks.push(DoctorCheck {
                name: "systemd_path_unit",
                ok: true,
                detail: format!("{} not present on disk (skipped)", path_unit.display()),
            }),
            Err(err) => checks.push(DoctorCheck {
                name: "systemd_path_unit",
                ok: false,
                detail: format!("Failed to stat {}: {err}", path_unit.display()),
            }),
        }
    }

    let writable_targets = [
        releases_dir.clone(),
        cfg.state_dir.clone(),
        cfg.state_dir.join("receipts"),
        cfg.state_dir.join("logs"),
    ];
    let mut unwritable = Vec::new();
    for dir in &writable_targets {
        if let Err(err) = check_dir_writable_no_symlink(dir) {
            unwritable.push(format!("{} ({err})", dir.display()));
        }
    }
    checks.push(DoctorCheck {
        name: "write_permissions",
        ok: unwritable.is_empty(),
        detail: if unwritable.is_empty() {
            "Release and state directories are writable real directories".to_string()
        } else {
            format!("Unwritable/invalid paths: {}", unwritable.join("; "))
        },
    });

    let journal = read_recovery_journal(&cfg.state_dir);
    let recovery = is_recovery_required(journal.as_ref());
    checks.push(DoctorCheck {
        name: "recovery_journal",
        ok: !recovery,
        detail: if recovery {
            format!(
                "Recovery required after interrupted operation {}",
                journal
                    .as_ref()
                    .map(|j| j.operation_id.as_str())
                    .unwrap_or("unknown")
            )
        } else {
            format!(
                "Clean (binary schema v{}, min_reader v{})",
                LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION
            )
        },
    });

    let gzip_path = find_executable_in_safe_path("gzip");
    checks.push(DoctorCheck {
        name: "gzip",
        ok: gzip_path.is_some(),
        detail: gzip_path
            .map(|p| format!("Found at {}", p.display()))
            .unwrap_or_else(|| "gzip binary not found in system PATH".to_string()),
    });

    let signing_check = match resolve_trusted_keys(&cfg.repo, &cfg.trusted_keys) {
        Ok(keys) => {
            let key_ids: Vec<&str> = keys.iter().map(|k| k.key_id.as_str()).collect();
            let ok = cfg.signature_policy != UpdateSignaturePolicy::Required || !keys.is_empty();
            let detail = match cfg.signature_policy {
                UpdateSignaturePolicy::Off => {
                    "Signature verification disabled (MCHUB_UPDATE_SIGNATURE=off)".to_string()
                }
                policy => {
                    if key_ids.is_empty() {
                        format!(
                            "Policy={} with no trusted Minisign keys configured for '{}'",
                            policy.as_str(),
                            cfg.repo
                        )
                    } else {
                        format!(
                            "Policy={} with {} trusted Minisign key(s): {}",
                            policy.as_str(),
                            key_ids.len(),
                            key_ids.join(", ")
                        )
                    }
                }
            };
            DoctorCheck {
                name: "minisign_signing",
                ok,
                detail,
            }
        }
        Err(err) => DoctorCheck {
            name: "minisign_signing",
            ok: false,
            detail: err,
        },
    };
    checks.push(signing_check);

    let default_channel = cfg.default_channel();
    checks.push(DoctorCheck {
        name: "update_channel",
        ok: default_channel.is_ok(),
        detail: match default_channel {
            Ok(channel) => format!(
                "release apply uses {} without --channel or --tag",
                channel.as_str()
            ),
            Err(err) => err.to_string(),
        },
    });

    if cfg.require_provenance {
        let gh_path = find_executable_in_safe_path("gh");
        checks.push(DoctorCheck {
            name: "gh_provenance",
            ok: gh_path.is_some(),
            detail: gh_path
                .map(|p| format!("Found at {}", p.display()))
                .unwrap_or_else(|| {
                    "gh CLI not found in system PATH (required by provenance policy)".to_string()
                }),
        });
    }

    let all_ok = checks.iter().all(|c| c.ok);
    if as_json {
        let payload = serde_json::json!({
            "ok": all_ok,
            "checks": checks,
        });
        match serde_json::to_string_pretty(&payload) {
            Ok(text) => println!("{text}"),
            Err(err) => {
                eprintln!("Failed to serialize doctor report: {err}");
                return EXIT_PRE_SWAP_FAILED;
            }
        }
    } else {
        for check in &checks {
            let badge = if check.ok { "PASS" } else { "FAIL" };
            println!("[{badge}] {}: {}", check.name, check.detail);
        }
    }

    if all_ok {
        EXIT_OK
    } else {
        EXIT_CONFIG_ERROR
    }
}

fn cmd_adopt(args: &[String]) -> i32 {
    let trusted = load_trusted_env_file();
    let env_or_trusted = |key: &str| {
        env_non_empty(key).or_else(|| trusted.as_ref().and_then(|m| m.get(key).cloned()))
    };
    let flags = match parse_flag_map(
        args,
        &[
            "--root",
            "--data-dir",
            "--state-dir",
            "--service",
            "--service-user",
        ],
    ) {
        Ok(map) => map,
        Err(err) => {
            eprintln!("{err}");
            return EXIT_CONFIG_ERROR;
        }
    };

    let root_dir = flags
        .get("--root")
        .cloned()
        .or_else(|| env_or_trusted("MCHUB_UPDATE_ROOT_DIR"))
        .or_else(|| env_or_trusted("MCHUB_UPDATE_ROOT"))
        .unwrap_or_else(|| DEFAULT_ROOT_DIR.to_string());
    let data_dir = flags
        .get("--data-dir")
        .cloned()
        .or_else(|| env_or_trusted("MCHUB_DATA_DIR"))
        .unwrap_or_else(|| DEFAULT_DATA_DIR.to_string());
    let state_dir = flags
        .get("--state-dir")
        .cloned()
        .or_else(|| env_or_trusted("MCHUB_UPDATE_STATE_DIR"))
        .unwrap_or_else(|| DEFAULT_STATE_DIR.to_string());
    let service_name = flags
        .get("--service")
        .cloned()
        .or_else(|| env_or_trusted("MCHUB_UPDATE_SERVICE_NAME"))
        .or_else(|| env_or_trusted("MCHUB_UPDATE_SERVICE"))
        .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string());
    let service_user = flags
        .get("--service-user")
        .cloned()
        .or_else(|| env_or_trusted("MCHUB_UPDATE_SERVICE_USER"))
        .unwrap_or_else(|| DEFAULT_SERVICE_USER.to_string());

    match run_adopt(
        Path::new(&root_dir),
        Path::new(&data_dir),
        Path::new(&state_dir),
        &service_name,
        &service_user,
    ) {
        Ok(()) => EXIT_OK,
        Err(err) => {
            eprintln!("Adopt failed: {err:#}");
            EXIT_CONFIG_ERROR
        }
    }
}

fn run_adopt(
    root_dir: &Path,
    data_dir: &Path,
    state_dir: &Path,
    service_name: &str,
    service_user: &str,
) -> Result<()> {
    if !is_valid_service_name(service_name) {
        bail!("Invalid service name '{service_name}'");
    }
    let (uid, gid) = resolve_service_ugid(service_user, data_dir)?;
    let build = current_build_info(None);
    let current_tag = build.tag;
    if parse_release_tag(&current_tag).is_none() {
        bail!("Current binary tag '{current_tag}' is not a valid semantic release tag");
    }

    ensure_no_symlink_ancestors(root_dir)?;
    create_dir_all_mode(root_dir, 0o755)?;
    let releases_dir = root_dir.join("releases");
    create_dir_if_missing_mode(&releases_dir, 0o755)?;

    let active_slot_dir = match resolve_slot_symlink(root_dir, &root_dir.join("current")) {
        Some(existing_tag)
            if ensure_dir_not_symlink(&releases_dir.join(&existing_tag)).is_ok()
                && releases_dir
                    .join(&existing_tag)
                    .join("mchub-server")
                    .is_file() =>
        {
            println!(
                "Already adopted at {}",
                releases_dir.join(&existing_tag).display()
            );
            releases_dir.join(existing_tag)
        }
        _ => {
            let slot_dir = releases_dir.join(&current_tag);
            if ensure_dir_not_symlink(&slot_dir).is_ok() && slot_dir.join("mchub-server").is_file()
            {
                println!("Reusing existing release directory {}", slot_dir.display());
            } else {
                let staging_dir =
                    releases_dir.join(format!(".incoming-adopt-{}", uuid::Uuid::new_v4()));
                create_dir_if_missing_mode(&staging_dir, 0o755)?;
                let mut guard = TempDirGuard::new(staging_dir.clone());

                let flat_bin = root_dir.join("mchub-server");
                let src_bin = match fs::symlink_metadata(&flat_bin) {
                    Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => flat_bin,
                    _ => env::current_exe().context("Failed to locate current executable")?,
                };
                copy_regular_file_mode(&src_bin, &staging_dir.join("mchub-server"), 0o755)?;

                let flat_dist = root_dir.join("dist");
                if ensure_dir_not_symlink(&flat_dist).is_ok() {
                    copy_dir_recursive_no_symlinks(&flat_dist, &staging_dir.join("dist"))?;
                }

                let flat_deploy = root_dir.join("deploy");
                if ensure_dir_not_symlink(&flat_deploy).is_ok() {
                    copy_dir_recursive_no_symlinks(&flat_deploy, &staging_dir.join("deploy"))?;
                }

                let flat_helper = root_dir.join(HELPER_DIR);
                if ensure_dir_not_symlink(&flat_helper).is_ok() {
                    copy_dir_recursive_no_symlinks(&flat_helper, &staging_dir.join(HELPER_DIR))?;
                }

                let flat_manifest = root_dir.join("release-manifest.json");
                if let Ok(meta) = fs::symlink_metadata(&flat_manifest) {
                    if !meta.file_type().is_symlink() && meta.is_file() {
                        copy_regular_file_mode(
                            &flat_manifest,
                            &staging_dir.join("release-manifest.json"),
                            0o644,
                        )?;
                    }
                }

                if fs::symlink_metadata(&slot_dir).is_ok() {
                    ensure_dir_not_symlink(&slot_dir)?;
                    fs::remove_dir_all(&slot_dir).with_context(|| {
                        format!("Failed to replace incomplete slot {}", slot_dir.display())
                    })?;
                }
                fs::rename(&staging_dir, &slot_dir).with_context(|| {
                    format!(
                        "Failed to finalize adopted release slot {}",
                        slot_dir.display()
                    )
                })?;
                guard.path = None;
                fsync_dir_best_effort(&releases_dir);
                println!("Staged release slot {}", slot_dir.display());
            }

            let target = PathBuf::from(format!("releases/{current_tag}"));
            atomic_swap_symlink(&root_dir.join("current"), &target)?;
            println!(
                "Linked {} -> {}",
                root_dir.join("current").display(),
                target.display()
            );
            slot_dir
        }
    };

    ensure_state_dirs(state_dir, gid)?;

    ensure_no_symlink_ancestors(data_dir)?;
    if fs::symlink_metadata(data_dir).is_err() {
        create_dir_all_mode(data_dir, 0o700)?;
        chown_numeric(data_dir, Some(uid), Some(gid))?;
    } else {
        ensure_dir_not_symlink(data_dir)?;
    }
    let updater_dir = data_dir.join("updater");
    if fs::symlink_metadata(&updater_dir).is_err() {
        create_dir_if_missing_mode(&updater_dir, 0o700)?;
        chown_numeric(&updater_dir, Some(uid), Some(gid))?;
    } else {
        ensure_dir_not_symlink(&updater_dir)?;
    }

    let systemd_dir = Path::new(SYSTEMD_UNIT_DIR);
    let mut installed_units = false;
    if check_dir_writable_no_symlink(systemd_dir).is_ok() {
        for suffix in ["updater.path", "updater.service"] {
            let src_unit = format!("mchub-{suffix}");
            let dst_unit = format!("{service_name}-{suffix}");
            let dest = systemd_dir.join(&dst_unit);
            if fs::symlink_metadata(&dest).is_ok() {
                continue;
            }
            let slot_src = active_slot_dir.join("deploy").join(&src_unit);
            let root_src = root_dir.join("deploy").join(&src_unit);
            let src = if is_regular_no_symlink(&slot_src) {
                Some(slot_src)
            } else if is_regular_no_symlink(&root_src) {
                Some(root_src)
            } else {
                None
            };
            if let Some(src_path) = src {
                copy_regular_file_mode(&src_path, &dest, 0o644)?;
                println!("Installed systemd unit {}", dest.display());
                installed_units = true;
            }
        }
    }
    if installed_units
        && (service_name != DEFAULT_SERVICE_NAME
            || root_dir != Path::new(DEFAULT_ROOT_DIR)
            || data_dir != Path::new(DEFAULT_DATA_DIR))
    {
        eprintln!(
            "Warning: non-default service/paths configured; update PathExists=, ExecStart=, \
             and Environment= (plus Unit= / ReadWritePaths=) inside \
             {SYSTEMD_UNIT_DIR}/{service_name}-updater.{{path,service}} before enabling."
        );
    }

    let meta = AgentMetadata {
        protocol: UPDATER_PROTOCOL_VERSION,
        root_dir: root_dir.to_path_buf(),
        data_dir: data_dir.to_path_buf(),
        state_dir: state_dir.to_path_buf(),
        service_name: service_name.to_string(),
        service_user: service_user.to_string(),
        updated_at: now_rfc3339(),
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta).context("Failed to serialize agent.json")?;
    let meta_path = state_dir.join("agent.json");
    atomic_write_file(&meta_path, &meta_bytes, 0o640)?;
    ensure_group_owner(&meta_path, gid);

    println!("Wrote updater agent metadata to {}", meta_path.display());
    println!(
        "Next steps:\n  sudo systemctl daemon-reload && sudo systemctl enable --now {service_name}-updater.path && sudo systemctl restart {service_name}"
    );
    Ok(())
}

fn cmd_process_request(args: &[String]) -> i32 {
    let trusted = load_trusted_env_file();
    let fallback = resolve_fallback_layout(trusted.as_ref());
    if !args.is_empty() {
        let msg = "Usage: mchub-server release process-request";
        eprintln!("{msg}");
        best_effort_discard_unclaimed_request(
            &fallback.data_dir,
            &fallback.service_user,
            &fallback.state_dir,
            &fallback.root_dir,
            msg,
        );
        return EXIT_CONFIG_ERROR;
    }
    let cfg = match ManagerConfig::load_from_trusted(trusted.as_ref(), true) {
        Ok(cfg) => cfg,
        Err(err) => {
            let msg = format!("Configuration error: {err}");
            eprintln!("{msg}");
            best_effort_discard_unclaimed_request(
                &fallback.data_dir,
                &fallback.service_user,
                &fallback.state_dir,
                &fallback.root_dir,
                &msg,
            );
            return EXIT_CONFIG_ERROR;
        }
    };
    if let Err(err) = cfg.validate() {
        let msg = format!("Invalid updater configuration: {err}");
        eprintln!("{msg}");
        best_effort_discard_unclaimed_request(
            &cfg.data_dir,
            &cfg.service_user,
            &cfg.state_dir,
            &cfg.root_dir,
            &msg,
        );
        return EXIT_CONFIG_ERROR;
    }
    let (uid, gid) = match resolve_service_ugid(&cfg.service_user, &cfg.data_dir) {
        Ok(pair) => pair,
        Err(err) => {
            let msg = format!(
                "Failed to resolve service user '{}': {err}",
                cfg.service_user
            );
            eprintln!("{msg}");
            best_effort_discard_unclaimed_request(
                &cfg.data_dir,
                &cfg.service_user,
                &cfg.state_dir,
                &cfg.root_dir,
                &msg,
            );
            return EXIT_CONFIG_ERROR;
        }
    };
    if let Err(err) = ensure_state_dirs(&cfg.state_dir, gid) {
        let msg = format!("Failed to prepare state directory: {err}");
        eprintln!("{msg}");
        best_effort_discard_unclaimed_request(
            &cfg.data_dir,
            &cfg.service_user,
            &cfg.state_dir,
            &cfg.root_dir,
            &msg,
        );
        return EXIT_CONFIG_ERROR;
    }

    let _lock = match acquire_manager_lock(&cfg.state_dir, gid) {
        Ok(Some(file)) => file,
        Ok(None) => {
            eprintln!(
                "mchub updater: another updater instance is active; \
                 it will drain the pending request"
            );
            return EXIT_OK;
        }
        Err(err) => {
            let msg = format!("Failed to acquire updater lock: {err}");
            eprintln!("{msg}");
            best_effort_discard_unclaimed_request(
                &cfg.data_dir,
                &cfg.service_user,
                &cfg.state_dir,
                &cfg.root_dir,
                &msg,
            );
            return EXIT_CONFIG_ERROR;
        }
    };

    let self_exe = match env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            let msg = format!("Failed to resolve current executable: {err}");
            eprintln!("{msg}");
            return EXIT_CONFIG_ERROR;
        }
    };

    let data_dir_str = match cfg.data_dir.to_str() {
        Some(s) => s,
        None => {
            eprintln!("data_dir must be valid UTF-8");
            return EXIT_CONFIG_ERROR;
        }
    };

    let mut last_nonzero = EXIT_OK;
    for _ in 0..8 {
        let claim_out = match run_as_service_user(
            &self_exe,
            uid,
            gid,
            &[
                "release",
                "_helper",
                "claim-request",
                "--data-dir",
                data_dir_str,
            ],
            HELPER_DEFAULT_TIMEOUT_SECS,
        ) {
            Ok(out) => out,
            Err(err) => {
                eprintln!("Failed to invoke claim-request helper: {err}");
                last_nonzero = EXIT_PRE_SWAP_FAILED;
                break;
            }
        };

        if claim_out.exit_code == Some(EXIT_HELPER_NO_REQUEST) {
            break;
        }

        let claim_failed_rename =
            !claim_out.success() && !claim_out.stderr_text().contains("exceeds maximum size");
        let code = process_single_claimed_request(&cfg, &self_exe, uid, gid, claim_out);
        if code != EXIT_OK {
            last_nonzero = code;
        }
        if claim_failed_rename {
            break;
        }
    }
    last_nonzero
}

fn process_single_claimed_request(
    cfg: &ManagerConfig,
    self_exe: &Path,
    uid: u32,
    gid: u32,
    claim_out: BoundedCommandOutput,
) -> i32 {
    let from_version = detect_running_version(&cfg.root_dir);
    if !claim_out.success() {
        let fallback_id = uuid::Uuid::new_v4().to_string();
        let detail = claim_out.stderr_text();
        write_rejected_receipt(
            cfg,
            gid,
            fallback_id,
            UpdateOperationAction::Apply,
            None,
            from_version,
            None,
            if detail.is_empty() {
                "Failed to read claimed update request file"
            } else {
                &detail
            },
            EXIT_PRE_SWAP_FAILED,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    if claim_out.stdout.len() > MAX_REQUEST_BYTES {
        let fallback_id = uuid::Uuid::new_v4().to_string();
        write_rejected_receipt(
            cfg,
            gid,
            fallback_id,
            UpdateOperationAction::Apply,
            None,
            from_version,
            None,
            "Claimed update request exceeds maximum permitted byte size",
            EXIT_PRE_SWAP_FAILED,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let req: UpdateRequestFile = match serde_json::from_slice(&claim_out.stdout) {
        Ok(parsed) => parsed,
        Err(err) => {
            let fallback_id = extract_valid_operation_id_best_effort(&claim_out.stdout)
                .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
            write_rejected_receipt(
                cfg,
                gid,
                fallback_id,
                UpdateOperationAction::Apply,
                None,
                from_version,
                None,
                &format!("Invalid update request JSON: {err}"),
                EXIT_PRE_SWAP_FAILED,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    if !is_valid_operation_id(&req.operation_id) {
        let fallback_id = uuid::Uuid::new_v4().to_string();
        write_rejected_receipt(
            cfg,
            gid,
            fallback_id,
            req.action,
            req.channel,
            from_version,
            req.target_tag.as_deref().map(strip_v).map(str::to_string),
            "Update request contained an invalid operation_id",
            EXIT_PRE_SWAP_FAILED,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    if let Some(ref tag) = req.target_tag {
        if parse_release_tag(tag).is_none() {
            write_rejected_receipt(
                cfg,
                gid,
                req.operation_id,
                req.action,
                req.channel,
                from_version,
                None,
                "Update request contained an invalid release tag",
                EXIT_PRE_SWAP_FAILED,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    }

    if req.action == UpdateOperationAction::Apply && req.target_tag.is_none() {
        write_rejected_receipt(
            cfg,
            gid,
            req.operation_id,
            req.action,
            req.channel,
            from_version,
            None,
            "Apply request is missing target_tag",
            EXIT_PRE_SWAP_FAILED,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let journal = read_recovery_journal(&cfg.state_dir);
    if is_recovery_required(journal.as_ref()) && req.action != UpdateOperationAction::Rollback {
        write_rejected_receipt(
            cfg,
            gid,
            req.operation_id,
            req.action,
            req.channel,
            from_version,
            req.target_tag.as_deref().map(strip_v).map(str::to_string),
            "Previous cutover requires rollback before applying another update",
            EXIT_RECOVERY_REQUIRED,
        );
        return EXIT_RECOVERY_REQUIRED;
    }

    match req.action {
        UpdateOperationAction::Apply => execute_apply(
            cfg,
            self_exe,
            uid,
            gid,
            ApplyOptions {
                operation_id: req.operation_id,
                channel: req.channel.unwrap_or_else(|| {
                    // Checked above: an apply request always names its tag.
                    channel_of_tag(req.target_tag.as_deref().unwrap_or_default())
                }),
                target_tag: req.target_tag,
                expected_current_version: Some(req.expected_current_version),
                force: false,
                allow_schema_restore: req.allow_schema_restore,
                acknowledge_data_loss_since: req.acknowledge_data_loss_since,
                requested_by: req.requested_by,
                from_ui: true,
            },
        ),
        UpdateOperationAction::Rollback => execute_rollback(
            cfg,
            self_exe,
            uid,
            gid,
            RollbackOptions {
                operation_id: req.operation_id,
                expected_current_version: Some(req.expected_current_version),
                restore_snapshot: req.restore_snapshot,
                force: false,
                requested_by: req.requested_by,
                from_ui: true,
            },
        ),
    }
}

fn channel_of_tag(tag: &str) -> UpdateChannel {
    if tag.contains("-nightly.") {
        UpdateChannel::Nightly
    } else {
        UpdateChannel::Stable
    }
}

fn cmd_apply(args: &[String]) -> i32 {
    let mut channel: Option<UpdateChannel> = None;
    let mut target_tag: Option<String> = None;
    let mut force = false;
    let mut allow_schema_restore = false;

    let mut idx = 0usize;
    while idx < args.len() {
        match args[idx].as_str() {
            "--channel" => {
                let Some(raw) = args.get(idx + 1) else {
                    eprintln!("Missing value for --channel");
                    return EXIT_CONFIG_ERROR;
                };
                let Some(parsed) = UpdateChannel::parse(raw) else {
                    eprintln!("Invalid channel '{raw}' (expected stable or nightly)");
                    return EXIT_CONFIG_ERROR;
                };
                channel = Some(parsed);
                idx += 2;
            }
            "--tag" => {
                let Some(raw) = args.get(idx + 1) else {
                    eprintln!("Missing value for --tag");
                    return EXIT_CONFIG_ERROR;
                };
                if parse_release_tag(raw).is_none() {
                    eprintln!("Invalid release tag '{raw}'");
                    return EXIT_CONFIG_ERROR;
                }
                target_tag = Some(raw.clone());
                idx += 2;
            }
            "--force" => {
                force = true;
                idx += 1;
            }
            "--allow-schema-restore" => {
                allow_schema_restore = true;
                idx += 1;
            }
            other => {
                eprintln!("Unknown argument for release apply: {other}");
                return EXIT_CONFIG_ERROR;
            }
        }
    }

    let cfg = match ManagerConfig::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Configuration error: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };
    if let Err(err) = cfg.validate() {
        eprintln!("Invalid updater configuration: {err}");
        return EXIT_CONFIG_ERROR;
    }
    let channel = match cfg.apply_channel(channel, target_tag.as_deref()) {
        Ok(channel) => channel,
        Err(err) => {
            eprintln!("Invalid updater configuration: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };
    let (uid, gid) = match resolve_service_ugid(&cfg.service_user, &cfg.data_dir) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!(
                "Failed to resolve service user '{}': {err}",
                cfg.service_user
            );
            return EXIT_CONFIG_ERROR;
        }
    };
    if let Err(err) = ensure_state_dirs(&cfg.state_dir, gid) {
        eprintln!("Failed to prepare state directory: {err}");
        return EXIT_CONFIG_ERROR;
    }
    let _lock = match acquire_manager_lock(&cfg.state_dir, gid) {
        Ok(Some(file)) => file,
        Ok(None) => {
            eprintln!("Another updater operation is already holding the lock");
            return EXIT_LOCK_BUSY;
        }
        Err(err) => {
            eprintln!("Failed to acquire updater lock: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };
    let journal = read_recovery_journal(&cfg.state_dir);
    if is_recovery_required(journal.as_ref()) {
        eprintln!("Previous cutover requires rollback before applying another update");
        return EXIT_RECOVERY_REQUIRED;
    }
    let self_exe = match env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("Failed to resolve current executable: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };

    execute_apply(
        &cfg,
        &self_exe,
        uid,
        gid,
        ApplyOptions {
            operation_id: uuid::Uuid::new_v4().to_string(),
            channel,
            target_tag,
            expected_current_version: None,
            force,
            allow_schema_restore,
            acknowledge_data_loss_since: None,
            requested_by: Some("cli".to_string()),
            from_ui: false,
        },
    )
}

fn cmd_rollback(args: &[String]) -> i32 {
    let mut restore_snapshot = false;
    let mut force = false;
    for arg in args {
        match arg.as_str() {
            "--restore-snapshot" => restore_snapshot = true,
            "--force" => force = true,
            other => {
                eprintln!("Unknown argument for release rollback: {other}");
                return EXIT_CONFIG_ERROR;
            }
        }
    }

    let cfg = match ManagerConfig::load() {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("Configuration error: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };
    if let Err(err) = cfg.validate() {
        eprintln!("Invalid updater configuration: {err}");
        return EXIT_CONFIG_ERROR;
    }
    let (uid, gid) = match resolve_service_ugid(&cfg.service_user, &cfg.data_dir) {
        Ok(pair) => pair,
        Err(err) => {
            eprintln!(
                "Failed to resolve service user '{}': {err}",
                cfg.service_user
            );
            return EXIT_CONFIG_ERROR;
        }
    };
    if let Err(err) = ensure_state_dirs(&cfg.state_dir, gid) {
        eprintln!("Failed to prepare state directory: {err}");
        return EXIT_CONFIG_ERROR;
    }
    let _lock = match acquire_manager_lock(&cfg.state_dir, gid) {
        Ok(Some(file)) => file,
        Ok(None) => {
            eprintln!("Another updater operation is already holding the lock");
            return EXIT_LOCK_BUSY;
        }
        Err(err) => {
            eprintln!("Failed to acquire updater lock: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };
    let self_exe = match env::current_exe() {
        Ok(p) => p,
        Err(err) => {
            eprintln!("Failed to resolve current executable: {err}");
            return EXIT_CONFIG_ERROR;
        }
    };

    execute_rollback(
        &cfg,
        &self_exe,
        uid,
        gid,
        RollbackOptions {
            operation_id: uuid::Uuid::new_v4().to_string(),
            expected_current_version: None,
            restore_snapshot,
            force,
            requested_by: Some("cli".to_string()),
            from_ui: false,
        },
    )
}

fn execute_apply(
    cfg: &ManagerConfig,
    self_exe: &Path,
    uid: u32,
    gid: u32,
    opts: ApplyOptions,
) -> i32 {
    let current_slot = detect_current_slot(&cfg.root_dir);
    let from_version = detect_running_version(&cfg.root_dir);
    let channel = opts.channel;
    let op_id = opts.operation_id.clone();

    let mut tracker = OperationTracker::new(
        cfg.state_dir.clone(),
        gid,
        cfg.github_token.clone(),
        op_id.clone(),
        UpdateOperationAction::Apply,
        Some(channel),
        from_version.clone(),
        opts.target_tag.as_deref().map(strip_v).map(str::to_string),
        current_slot.clone(),
        opts.target_tag.clone(),
    );

    let actor_label = opts.requested_by.as_deref().unwrap_or("unknown");
    if let Err(err) = tracker.transition(
        UpdateOperationState::Claimed,
        &format!(
            "claimed apply request (source={}, actor={actor_label}, channel={})",
            if opts.from_ui { "ui" } else { "cli" },
            channel.as_str()
        ),
    ) {
        eprintln!("Failed to persist claimed journal state: {err}");
        return EXIT_PRE_SWAP_FAILED;
    }

    if let Err((code, msg)) = check_layout_ok(
        &cfg.root_dir,
        &cfg.data_dir,
        &cfg.state_dir,
        &cfg.service_name,
    ) {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!("{code}: {msg}")),
            "layout check failed",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let releases_dir = cfg.root_dir.join("releases");
    if let Err(err) = ensure_no_symlink_ancestors(&releases_dir)
        .and_then(|()| ensure_no_symlink_ancestors(&cfg.state_dir))
    {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&err.to_string()),
            "symlink ancestor check failed",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    if opts.from_ui {
        let expected_raw = opts.expected_current_version.as_deref().unwrap_or("");
        let expected = strip_v(expected_raw.trim());
        if expected != from_version {
            tracker.finish(
                UpdateOperationState::Rejected,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Running version mismatch: expected {expected}, actual {from_version}"
                )),
                "CAS version check rejected",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    }

    let _ = tracker.transition(
        UpdateOperationState::Resolving,
        &format!("fetching releases from {}", cfg.repo),
    );

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to initialize async runtime: {err}")),
                "runtime init failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let gh_client = match GitHubClient::new(GitHubClientConfig {
        repo: cfg.repo.clone(),
        api_base: cfg.api_base.clone(),
        download_base: cfg.download_base.clone(),
        token: cfg.github_token.clone(),
        allow_insecure_loopback: cfg.allow_insecure_loopback,
    }) {
        Ok(client) => client,
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to construct GitHub client: {err}")),
                "GitHub client init failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let releases_res = if let Some(ref requested_tag) = opts.target_tag {
        rt.block_on(gh_client.fetch_release_by_tag_or_list(requested_tag))
    } else {
        rt.block_on(gh_client.fetch_releases_for_channel(channel, None))
            .map(|res| match res {
                FetchReleasesResult::Fetched { releases, .. } => releases,
                FetchReleasesResult::NotModified { .. } => Vec::new(),
            })
    };
    let releases = match releases_res {
        Ok(releases) => releases,
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to fetch GitHub releases: {err}")),
                "release fetch failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let arch = env!("MCHUB_EFFECTIVE_TARGET_ARCH");
    let selected = if let Some(ref requested_tag) = opts.target_tag {
        match find_release_by_tag(&releases, requested_tag, arch, &cfg.allowed_authors) {
            Ok(sel) => sel,
            Err(reason) => {
                let terminal = if opts.from_ui {
                    UpdateOperationState::Rejected
                } else {
                    UpdateOperationState::FailedPreflight
                };
                tracker.finish(
                    terminal,
                    EXIT_PRE_SWAP_FAILED,
                    Some(&format!(
                        "Release {requested_tag} is not eligible: {reason}"
                    )),
                    "requested release rejected",
                    true,
                );
                return EXIT_PRE_SWAP_FAILED;
            }
        }
    } else {
        let outcome = select_release_for_channel(&releases, channel, arch, &cfg.allowed_authors);
        match outcome.candidate {
            Some(sel) => sel,
            None => {
                tracker.finish(
                    UpdateOperationState::FailedPreflight,
                    EXIT_PRE_SWAP_FAILED,
                    Some(&format!(
                        "No eligible release found for channel {} ({arch})",
                        channel.as_str()
                    )),
                    "no eligible release",
                    true,
                );
                return EXIT_PRE_SWAP_FAILED;
            }
        }
    };

    let tag = selected.release.tag_name.clone();
    if parse_release_tag(&tag).is_none() {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Selected tag '{tag}' failed strict tag validation"
            )),
            "invalid selected tag",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let expected_asset = asset_name_for(&tag, arch);
    if selected.asset_name != expected_asset {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Selected asset '{}' does not match expected '{expected_asset}'",
                selected.asset_name
            )),
            "unexpected asset name",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let target_version = selected.version.to_string();
    tracker.set_target(&tag, &target_version);

    let (is_downgrade, is_same) = match parse_version_lenient(&from_version) {
        Some(cur) => (selected.version < cur, selected.version == cur),
        None => (false, target_version == from_version),
    };

    if opts.from_ui {
        if is_same {
            tracker.finish(
                UpdateOperationState::Rejected,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Version {target_version} is already installed")),
                "already on target version",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        if is_downgrade && !cfg.allow_ui_downgrade {
            tracker.finish(
                UpdateOperationState::Rejected,
                EXIT_PRE_SWAP_FAILED,
                Some("Downgrades triggered from the UI are disabled by server policy"),
                "UI downgrade rejected",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    } else if is_same && !opts.force {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Version {target_version} is already installed (pass --force to reinstall)"
            )),
            "already on target version",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    if current_slot.as_deref() == Some(tag.as_str()) {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Refusing to overwrite the currently active release slot '{tag}'"
            )),
            "active slot collision",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let previous_slot = resolve_slot_symlink(&cfg.root_dir, &cfg.root_dir.join("previous"));
    if previous_slot.as_deref() == Some(tag.as_str()) {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Target slot '{tag}' is already the active previous rollback slot; run rollback instead"
            )),
            "previous slot collision",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let _ = tracker.transition(
        UpdateOperationState::Downloading,
        &format!("downloading checksums and {expected_asset} for {tag}"),
    );

    let sums_bytes = match rt.block_on(gh_client.fetch_bytes_asset_bounded(
        &tag,
        "sha256sums.txt",
        MAX_SHA256SUMS_BYTES,
    )) {
        Ok(bytes) => bytes,
        Err(GitHubError::TooLarge { .. }) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some("sha256sums.txt exceeds maximum allowed size"),
                "checksum manifest oversized",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to download sha256sums.txt: {err}")),
                "checksum fetch failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let minisig_bytes: Option<Vec<u8>> =
        if cfg.signature_policy != UpdateSignaturePolicy::Off && selected.has_minisig {
            match rt.block_on(gh_client.fetch_bytes_asset_bounded(
                &tag,
                MINISIG_ASSET,
                MAX_MINISIG_BYTES,
            )) {
                Ok(bytes) => Some(bytes),
                Err(GitHubError::HttpStatus { status: 404, .. }) => None,
                Err(GitHubError::TooLarge { .. }) => {
                    tracker.set_signature(UpdateSignatureStatus::Invalid, None);
                    tracker.finish(
                        UpdateOperationState::FailedPreflight,
                        EXIT_PRE_SWAP_FAILED,
                        Some("sha256sums.txt.minisig exceeds 4 KiB maximum size"),
                        "minisign signature oversized",
                        true,
                    );
                    return EXIT_PRE_SWAP_FAILED;
                }
                Err(err) => {
                    tracker.set_signature(UpdateSignatureStatus::Invalid, None);
                    tracker.finish(
                        UpdateOperationState::FailedPreflight,
                        EXIT_PRE_SWAP_FAILED,
                        Some(&format!("Failed to download {MINISIG_ASSET}: {err}")),
                        "minisign signature fetch failed",
                        true,
                    );
                    return EXIT_PRE_SWAP_FAILED;
                }
            }
        } else {
            None
        };

    // Authoritative cryptographic verification over raw sha256sums.txt bytes BEFORE parsing.
    let sig_outcome = verify_sha256sums_signature(
        cfg.signature_policy,
        &cfg.repo,
        &cfg.trusted_keys,
        &selected.version,
        &tag,
        selected.channel,
        &sums_bytes,
        minisig_bytes.as_deref(),
    );
    tracker.set_signature(sig_outcome.status, sig_outcome.key_id.clone());
    tracker.log(&format!(
        "signature_status={}{}",
        sig_outcome.status.as_str(),
        sig_outcome
            .detail
            .as_deref()
            .map(|d| format!(" ({d})"))
            .unwrap_or_default()
    ));
    if !sig_outcome.is_allowed() {
        let msg = sig_outcome
            .detail
            .as_deref()
            .unwrap_or("Release Minisign signature verification failed");
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(msg),
            "signature verification failed",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let sums_text = match String::from_utf8(sums_bytes) {
        Ok(text) => text,
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("sha256sums.txt is not valid UTF-8: {err}")),
                "checksum manifest invalid utf8",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let expected_sha256 = match parse_sha256sums(&sums_text, &expected_asset) {
        Ok(sha) if is_valid_sha256_hex(&sha) => sha,
        Ok(_) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some("Checksum parsed from sha256sums.txt is not valid SHA-256 hex"),
                "invalid checksum format",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Failed to resolve SHA-256 for {expected_asset}: {err}"
                )),
                "missing asset checksum",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let mut fetched_manifest_raw: Option<String> = None;
    let mut fetched_manifest: Option<ReleaseManifest> = None;
    if selected.has_manifest {
        let raw_manifest =
            match rt.block_on(gh_client.fetch_text_asset(&tag, "release-manifest.json")) {
                Ok(text) if text.len() <= MAX_MANIFEST_BYTES => text,
                Ok(_) => {
                    tracker.finish(
                        UpdateOperationState::FailedPreflight,
                        EXIT_PRE_SWAP_FAILED,
                        Some("release-manifest.json exceeds maximum allowed size"),
                        "release manifest oversized",
                        true,
                    );
                    return EXIT_PRE_SWAP_FAILED;
                }
                Err(err) => {
                    tracker.finish(
                        UpdateOperationState::FailedPreflight,
                        EXIT_PRE_SWAP_FAILED,
                        Some(&format!("Failed to download release-manifest.json: {err}")),
                        "release manifest fetch failed",
                        true,
                    );
                    return EXIT_PRE_SWAP_FAILED;
                }
            };

        let expected_manifest_sha = match parse_sha256sums(&sums_text, "release-manifest.json") {
            Ok(sha) if is_valid_sha256_hex(&sha) => sha,
            Ok(_) | Err(_) => {
                tracker.finish(
                    UpdateOperationState::FailedPreflight,
                    EXIT_PRE_SWAP_FAILED,
                    Some("release-manifest.json is missing a valid entry in sha256sums.txt"),
                    "unverified release manifest",
                    true,
                );
                return EXIT_PRE_SWAP_FAILED;
            }
        };
        let actual_manifest_sha = hex::encode(Sha256::digest(raw_manifest.as_bytes()));
        if !verify_sha256_hex(&actual_manifest_sha, &expected_manifest_sha) {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some("release-manifest.json SHA-256 digest mismatch"),
                "manifest digest mismatch",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }

        let manifest: ReleaseManifest = match serde_json::from_str(&raw_manifest) {
            Ok(m) => m,
            Err(err) => {
                tracker.finish(
                    UpdateOperationState::FailedPreflight,
                    EXIT_PRE_SWAP_FAILED,
                    Some(&format!("Invalid release-manifest.json: {err}")),
                    "manifest parse failed",
                    true,
                );
                return EXIT_PRE_SWAP_FAILED;
            }
        };
        if let Err(err) = manifest.validate_for(&tag, arch, &expected_asset, &expected_sha256) {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("release-manifest.json validation failed: {err}")),
                "manifest validation failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        fetched_manifest_raw = Some(raw_manifest);
        fetched_manifest = Some(manifest);
    }

    if opts.from_ui {
        let protocol_ok = fetched_manifest
            .as_ref()
            .is_some_and(|m| m.updater_protocol >= UPDATER_PROTOCOL_VERSION);
        if !protocol_ok {
            tracker.finish(
                UpdateOperationState::Rejected,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Release {tag} requires a verified release-manifest.json with updater_protocol >= {UPDATER_PROTOCOL_VERSION}"
                )),
                "unsupported updater protocol",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    }

    let incoming_dir = releases_dir.join(format!(".incoming-{op_id}"));
    if let Err(err) = create_fresh_dir_mode(&incoming_dir, 0o755) {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&err.to_string()),
            "failed to create incoming staging directory",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }
    let mut incoming_guard = TempDirGuard::new(incoming_dir.clone());
    let archive_path = incoming_dir.join("archive.tar.gz");

    if let Err(err) = rt.block_on(gh_client.download_file_verified(
        &tag,
        &expected_asset,
        &archive_path,
        &expected_sha256,
    )) {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Failed to download verified release tarball: {err}"
            )),
            "tarball download failed",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let tarball_bytes = match fs::symlink_metadata(&archive_path) {
        Ok(meta) if !meta.file_type().is_symlink() && meta.is_file() => meta.len(),
        Ok(_) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some("Downloaded release tarball is not a regular file"),
                "invalid tarball file type",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to stat downloaded tarball: {err}")),
                "tarball stat failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let _ = tracker.transition(
        UpdateOperationState::Verifying,
        &format!("verifying archive ({tarball_bytes} bytes) and extracting {tag}"),
    );

    if cfg.require_provenance {
        if let Err(err) = verify_gh_provenance(
            &cfg.state_dir,
            &archive_path,
            &cfg.repo,
            cfg.github_token.as_deref(),
        ) {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&err.to_string()),
                "GitHub provenance verification failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        tracker.log("GitHub artifact attestation verified");
    }

    let required_bytes = tarball_bytes
        .saturating_mul(3)
        .saturating_add(EXTRA_FREE_SPACE_BYTES);
    match available_bytes_df(&releases_dir) {
        Ok(avail) if avail >= required_bytes => {
            tracker.log(&format!(
                "disk check ok: available={} bytes required={} bytes",
                avail, required_bytes
            ));
        }
        Ok(avail) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Insufficient free disk space in {}: {} MiB available, {} MiB required",
                    releases_dir.display(),
                    avail / (1024 * 1024),
                    required_bytes / (1024 * 1024)
                )),
                "insufficient disk space",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to check free disk space: {err}")),
                "disk space probe failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    }

    let unpacked_dir = incoming_dir.join("unpacked");
    if let Err(err) = create_fresh_dir_mode(&unpacked_dir, 0o755)
        .and_then(|()| extract_release_tarball(&archive_path, &unpacked_dir, &tag, arch))
    {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!("Archive extraction failed: {err}")),
            "extraction failed",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }
    let _ = fs::remove_file(&archive_path);

    let candidate_bin = unpacked_dir.join("mchub-server");
    if let Err(err) = verify_elf_arch(&candidate_bin, arch) {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!("Candidate binary ELF verification failed: {err}")),
            "ELF check failed",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&candidate_bin, fs::Permissions::from_mode(0o755)) {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Failed to mark candidate binary executable: {err}"
                )),
                "chmod candidate failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    }

    let smoke_info = match smoke_test_build_info(&candidate_bin, uid, gid) {
        Ok(info) => info,
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&err.to_string()),
                "candidate build-info smoke test failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };
    if smoke_info.tag != tag {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Candidate binary reported tag '{}', expected '{tag}'",
                smoke_info.tag
            )),
            "smoke test tag mismatch",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }
    if let Some(ref manifest) = fetched_manifest {
        if smoke_info.db_schema_version != manifest.db_schema_version {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Candidate binary schema v{} does not match manifest schema v{}",
                    smoke_info.db_schema_version, manifest.db_schema_version
                )),
                "smoke test schema mismatch",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    }
    tracker.log(&format!(
        "smoke test ok: tag={} build_id={} schema=v{}",
        smoke_info.tag, smoke_info.build_id, smoke_info.db_schema_version
    ));

    let pre_db_schema = match helper_db_schema(self_exe, uid, gid, &cfg.data_dir) {
        Ok(report) => report,
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to inspect live SQLite schema: {err}")),
                "schema inspection failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let candidate_schema = fetched_manifest
        .as_ref()
        .map(|m| m.db_schema_version)
        .or(Some(smoke_info.db_schema_version));
    let schema_change = if pre_db_schema.exists {
        classify_schema_change(
            pre_db_schema.schema_version,
            pre_db_schema.min_reader_version,
            candidate_schema,
            is_downgrade,
        )
    } else {
        UpdateSchemaChange::None
    };

    let needs_schema_restore = pre_db_schema.exists
        && (schema_change == UpdateSchemaChange::IncompatibleDowngrade
            || (is_downgrade && schema_change == UpdateSchemaChange::Unknown));
    let restore_source_path = if needs_schema_restore {
        let ack_present = opts
            .acknowledge_data_loss_since
            .as_deref()
            .map(str::trim)
            .is_some_and(|s| !s.is_empty());
        let authorized = if opts.from_ui {
            opts.allow_schema_restore && ack_present && cfg.allow_ui_downgrade
        } else {
            opts.allow_schema_restore
        };
        if !authorized {
            let terminal = if opts.from_ui {
                UpdateOperationState::Rejected
            } else {
                UpdateOperationState::FailedPreflight
            };
            tracker.finish(
                terminal,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Blocked {} from live DB schema v{} (min_reader v{}) to target schema {:?} without authorized snapshot restore",
                    schema_change.as_str(),
                    pre_db_schema.schema_version,
                    pre_db_schema.min_reader_version,
                    candidate_schema
                )),
                "schema compatibility gate blocked update",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        let Some(target_schema) = candidate_schema else {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(
                    "Target release schema version is unknown; cannot select a compatible snapshot",
                ),
                "missing target schema version",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        };
        match resolve_compatible_restore_source(cfg, self_exe, uid, gid, target_schema) {
            Some(source) => {
                let ack = opts.acknowledge_data_loss_since.as_deref().map(str::trim);
                if opts.from_ui
                    && opts.allow_schema_restore
                    && ack != Some(source.created_at.as_str())
                {
                    tracker.finish(
                        UpdateOperationState::Rejected,
                        EXIT_PRE_SWAP_FAILED,
                        Some(&format!(
                            "Data-loss acknowledgement timestamp ({}) does not match selected \
                             restore snapshot timestamp ({})",
                            ack.unwrap_or("<missing>"),
                            source.created_at
                        )),
                        "restore snapshot timestamp acknowledgement mismatch",
                        true,
                    );
                    return EXIT_PRE_SWAP_FAILED;
                }
                tracker.log(&format!(
                    "validated pre-migration restore snapshot {} (created_at={})",
                    source.path.display(),
                    source.created_at
                ));
                Some(source.path)
            }
            None => {
                tracker.finish(
                    UpdateOperationState::FailedPreflight,
                    EXIT_PRE_SWAP_FAILED,
                    Some(&format!(
                        "No valid SQLite snapshot or pre-migration backup compatible with schema v{target_schema} was found"
                    )),
                    "no compatible restore snapshot",
                    true,
                );
                return EXIT_PRE_SWAP_FAILED;
            }
        }
    } else {
        None
    };

    if let Some(ref raw_manifest) = fetched_manifest_raw {
        let dest_manifest = unpacked_dir.join("release-manifest.json");
        if fs::symlink_metadata(&dest_manifest).is_err() {
            if let Err(err) = atomic_write_file(&dest_manifest, raw_manifest.as_bytes(), 0o644) {
                tracker.finish(
                    UpdateOperationState::FailedPreflight,
                    EXIT_PRE_SWAP_FAILED,
                    Some(&format!(
                        "Failed to write verified release-manifest.json into slot: {err}"
                    )),
                    "manifest write failed",
                    true,
                );
                return EXIT_PRE_SWAP_FAILED;
            }
        }
    }

    let target_slot_dir = releases_dir.join(&tag);
    if fs::symlink_metadata(&target_slot_dir).is_ok() {
        let displaced = incoming_dir.join("displaced-slot");
        if let Err(err) = ensure_dir_not_symlink(&target_slot_dir)
            .and_then(|()| fs::rename(&target_slot_dir, &displaced).map_err(Into::into))
        {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Failed to move aside existing unused slot {tag}: {err}"
                )),
                "displace old slot failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    }
    if let Err(err) = fs::rename(&unpacked_dir, &target_slot_dir) {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Failed to promote staged slot into {}: {err}",
                target_slot_dir.display()
            )),
            "slot staging rename failed",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }
    incoming_guard.cleanup();
    fsync_dir_best_effort(&releases_dir);

    let _ = tracker.transition(
        UpdateOperationState::Staged,
        &format!("release slot staged at {}", target_slot_dir.display()),
    );

    let _ = tracker.transition(
        UpdateOperationState::Stopping,
        &format!("stopping systemd unit {}", cfg.service_name),
    );
    if let Err(err) = systemctl_action("stop", &cfg.service_name) {
        let _ = systemctl_action("start", &cfg.service_name);
        tracker.finish(
            UpdateOperationState::Failed,
            EXIT_PRE_SWAP_FAILED,
            Some(&err.to_string()),
            "failed to stop service prior to swap",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let _ = tracker.transition(
        UpdateOperationState::Snapshotting,
        "capturing pre-cutover SQLite snapshot",
    );
    let mut restored_during_apply = false;
    let stopped_db_schema = match helper_db_schema(self_exe, uid, gid, &cfg.data_dir) {
        Ok(report) => report,
        Err(err) => {
            let _ = systemctl_action("start", &cfg.service_name);
            tracker.finish(
                UpdateOperationState::Failed,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to inspect stopped SQLite schema: {err}")),
                "post-stop schema check failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };
    if stopped_db_schema.exists {
        match helper_snapshot_db(self_exe, uid, gid, &cfg.data_dir, &op_id) {
            Ok(meta) => {
                let snap_path = cfg
                    .data_dir
                    .join("updater")
                    .join("snapshots")
                    .join(&op_id)
                    .join("mchub.sqlite");
                tracker.log(&format!(
                    "snapshot captured: {} ({} bytes, schema=v{})",
                    snap_path.display(),
                    meta.bytes,
                    meta.schema_version
                ));
                tracker.set_snapshot(snap_path, meta.schema_version, meta.sha256);
            }
            Err(err) => {
                let _ = systemctl_action("start", &cfg.service_name);
                tracker.finish(
                    UpdateOperationState::Failed,
                    EXIT_PRE_SWAP_FAILED,
                    Some(&format!("Pre-cutover SQLite snapshot failed: {err}")),
                    "snapshot failed",
                    true,
                );
                return EXIT_PRE_SWAP_FAILED;
            }
        }
    } else {
        tracker.log("no live mchub.sqlite present; skipping snapshot");
    }

    if let Some(ref restore_src) = restore_source_path {
        if let Err(err) = helper_restore_db(self_exe, uid, gid, &cfg.data_dir, &op_id, restore_src)
        {
            let _ = systemctl_action("start", &cfg.service_name);
            tracker.finish(
                UpdateOperationState::Failed,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Failed to restore compatible SQLite snapshot prior to downgrade: {err}"
                )),
                "downgrade snapshot restore failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        restored_during_apply = true;
        tracker.log(&format!(
            "restored compatible snapshot {} for downgrade",
            restore_src.display()
        ));
    }

    let prior_previous_slot = previous_slot;
    if let Err(err) = tracker.transition(
        UpdateOperationState::Swapping,
        &format!("switching current symlink to releases/{tag}"),
    ) {
        if restored_during_apply {
            return rollback_after_swap_failure(
                cfg,
                self_exe,
                &rt,
                uid,
                gid,
                &mut tracker,
                current_slot.as_deref(),
                prior_previous_slot.as_deref(),
                true,
                &format!("Failed to persist swapping journal: {err}"),
            );
        }
        let _ = systemctl_action("start", &cfg.service_name);
        tracker.finish(
            UpdateOperationState::Failed,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!("Failed to persist swapping journal: {err}")),
            "journal write failed before swap",
            true,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let cutover_res = (|| -> Result<()> {
        if let Some(ref prev) = current_slot {
            if prev != &tag {
                atomic_swap_symlink(
                    &cfg.root_dir.join("previous"),
                    Path::new(&format!("releases/{prev}")),
                )?;
            }
        }
        atomic_swap_symlink(
            &cfg.root_dir.join("current"),
            Path::new(&format!("releases/{tag}")),
        )?;

        let _ = tracker.transition(
            UpdateOperationState::Starting,
            &format!("starting systemd unit {}", cfg.service_name),
        );
        systemctl_action("start", &cfg.service_name)?;

        let _ = tracker.transition(
            UpdateOperationState::Probing,
            "probing /api/hub/ready, MainPID executable, and stability window",
        );
        probe_service_health(
            &rt,
            cfg,
            self_exe,
            (uid, gid),
            &target_slot_dir.join("mchub-server"),
            true,
            &mut tracker,
        )?;
        Ok(())
    })();

    if let Err(err) = cutover_res {
        return rollback_after_swap_failure(
            cfg,
            self_exe,
            &rt,
            uid,
            gid,
            &mut tracker,
            current_slot.as_deref(),
            prior_previous_slot.as_deref(),
            restored_during_apply,
            &err.to_string(),
        );
    }

    tracker.finish(
        UpdateOperationState::Succeeded,
        EXIT_OK,
        None,
        &format!("updated successfully to {tag}"),
        true,
    );

    let mut protected = vec![tag.as_str()];
    if let Some(ref prev) = current_slot {
        protected.push(prev.as_str());
    }
    match prune_old_slots(&releases_dir, DEFAULT_KEEP_SLOTS, &protected) {
        Ok(removed) if !removed.is_empty() => {
            tracker.log(&format!("pruned old release slots: {}", removed.join(", ")));
        }
        Ok(_) => {}
        Err(err) => {
            tracker.log(&format!(
                "warning: failed to prune old release slots: {err}"
            ));
        }
    }
    prune_old_receipts(&cfg.state_dir, DEFAULT_KEEP_RECEIPTS);

    EXIT_OK
}

#[allow(clippy::too_many_arguments)]
fn rollback_after_swap_failure(
    cfg: &ManagerConfig,
    self_exe: &Path,
    rt: &tokio::runtime::Runtime,
    uid: u32,
    gid: u32,
    tracker: &mut OperationTracker,
    previous_slot: Option<&str>,
    prior_previous_slot: Option<&str>,
    restored_during_apply: bool,
    trigger_error: &str,
) -> i32 {
    let _ = tracker.transition(
        UpdateOperationState::RollingBack,
        &format!("post-swap cutover failed ({trigger_error}); attempting automatic rollback"),
    );

    let Some(prev_slot) = previous_slot else {
        tracker.finish(
            UpdateOperationState::RecoveryRequired,
            EXIT_RECOVERY_REQUIRED,
            Some(&format!(
                "{trigger_error}; no previous slot recorded for automatic rollback"
            )),
            "rollback impossible without previous slot",
            true,
        );
        return EXIT_RECOVERY_REQUIRED;
    };

    let releases_dir = cfg.root_dir.join("releases");
    let prev_dir = releases_dir.join(prev_slot);
    let op_id = tracker.summary.id.clone();
    let snap_path = tracker.journal.snapshot_path.clone();
    let snap_schema = tracker.journal.snapshot_schema_version;

    let rollback_res = (|| -> Result<()> {
        systemctl_action("stop", &cfg.service_name)?;
        ensure_dir_not_symlink(&prev_dir)?;
        atomic_swap_symlink(
            &cfg.root_dir.join("current"),
            Path::new(&format!("releases/{prev_slot}")),
        )?;

        if let Some(ref snapshot) = snap_path {
            let db_state = helper_db_schema(self_exe, uid, gid, &cfg.data_dir);
            let need_db_restore = restored_during_apply
                || match (db_state, snap_schema) {
                    (Ok(report), Some(expected_schema)) => report.schema_version != expected_schema,
                    (Err(_), _) => true,
                    (Ok(_), None) => false,
                };
            if need_db_restore {
                tracker.log(&format!(
                    "restoring pre-cutover SQLite snapshot {}",
                    snapshot.display()
                ));
                helper_restore_db(self_exe, uid, gid, &cfg.data_dir, &op_id, snapshot)?;
            }
        }

        let prev_link = cfg.root_dir.join("previous");
        match prior_previous_slot {
            Some(old_prev)
                if old_prev != prev_slot
                    && ensure_dir_not_symlink(&releases_dir.join(old_prev)).is_ok() =>
            {
                if let Err(err) =
                    atomic_swap_symlink(&prev_link, Path::new(&format!("releases/{old_prev}")))
                {
                    tracker.log(&format!(
                        "warning: failed to restore prior previous symlink to {old_prev}: {err}"
                    ));
                }
            }
            _ => {
                if let Err(err) = fs::remove_file(&prev_link) {
                    if err.kind() != io::ErrorKind::NotFound {
                        tracker.log(&format!(
                            "warning: failed to remove stale previous symlink: {err}"
                        ));
                    }
                }
            }
        }

        systemctl_action("start", &cfg.service_name)?;
        probe_service_health(
            rt,
            cfg,
            self_exe,
            (uid, gid),
            &prev_dir.join("mchub-server"),
            false,
            tracker,
        )?;
        Ok(())
    })();

    match rollback_res {
        Ok(()) => {
            tracker.finish(
                UpdateOperationState::RolledBack,
                EXIT_ROLLED_BACK,
                Some(&format!(
                    "{trigger_error}; automatically rolled back to {prev_slot}"
                )),
                &format!("automatically rolled back to {prev_slot}"),
                true,
            );
            EXIT_ROLLED_BACK
        }
        Err(rb_err) => {
            tracker.finish(
                UpdateOperationState::RecoveryRequired,
                EXIT_RECOVERY_REQUIRED,
                Some(&format!(
                    "{trigger_error}; automatic rollback to {prev_slot} failed: {rb_err}"
                )),
                "automatic rollback failed; manual recovery required",
                true,
            );
            EXIT_RECOVERY_REQUIRED
        }
    }
}

fn execute_rollback(
    cfg: &ManagerConfig,
    self_exe: &Path,
    uid: u32,
    gid: u32,
    opts: RollbackOptions,
) -> i32 {
    let existing_journal = read_recovery_journal(&cfg.state_dir);
    let recovery_mode = is_recovery_required(existing_journal.as_ref());
    let current_slot = detect_current_slot(&cfg.root_dir);
    let from_version = detect_running_version(&cfg.root_dir);
    let op_id = opts.operation_id.clone();

    let target_slot =
        resolve_slot_symlink(&cfg.root_dir, &cfg.root_dir.join("previous")).or_else(|| {
            if recovery_mode {
                existing_journal
                    .as_ref()
                    .and_then(|j| j.previous_slot.clone())
                    .filter(|tag| parse_release_tag(tag).is_some())
            } else {
                None
            }
        });

    let mut tracker = OperationTracker::new(
        cfg.state_dir.clone(),
        gid,
        cfg.github_token.clone(),
        op_id.clone(),
        UpdateOperationAction::Rollback,
        None,
        from_version.clone(),
        target_slot.as_deref().map(strip_v).map(str::to_string),
        target_slot.clone(),
        current_slot.clone(),
    );
    if recovery_mode {
        tracker.preserve_recovery_journal = true;
        if let Some(ref prev_journal) = existing_journal {
            tracker.journal.previous_slot = prev_journal.previous_slot.clone();
            tracker.journal.candidate_slot = prev_journal.candidate_slot.clone();
            tracker.journal.snapshot_path = prev_journal.snapshot_path.clone();
            tracker.journal.snapshot_schema_version = prev_journal.snapshot_schema_version;
            tracker.journal.snapshot_sha256 = prev_journal.snapshot_sha256.clone();
        }
    }

    let actor_label = opts.requested_by.as_deref().unwrap_or("unknown");
    let _ = tracker.transition(
        UpdateOperationState::Claimed,
        &format!(
            "claimed rollback request (source={}, actor={actor_label}, restore_snapshot={}, recovery_mode={recovery_mode})",
            if opts.from_ui { "ui" } else { "cli" },
            opts.restore_snapshot
        ),
    );

    let releases_dir = cfg.root_dir.join("releases");
    if let Err(err) = ensure_no_symlink_ancestors(&releases_dir)
        .and_then(|()| ensure_no_symlink_ancestors(&cfg.state_dir))
    {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&err.to_string()),
            "symlink ancestor check failed",
            !recovery_mode,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    if !recovery_mode {
        if let Err((code, msg)) = check_layout_ok(
            &cfg.root_dir,
            &cfg.data_dir,
            &cfg.state_dir,
            &cfg.service_name,
        ) {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("{code}: {msg}")),
                "layout check failed",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
        if opts.from_ui {
            if let Some(ref expected_raw) = opts.expected_current_version {
                let expected = strip_v(expected_raw.trim());
                if expected != from_version {
                    tracker.finish(
                        UpdateOperationState::Rejected,
                        EXIT_PRE_SWAP_FAILED,
                        Some(&format!(
                            "Running version mismatch: expected {expected}, actual {from_version}"
                        )),
                        "CAS version check rejected",
                        true,
                    );
                    return EXIT_PRE_SWAP_FAILED;
                }
            }
        }
    }

    let Some(target_tag) = target_slot else {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some("No previous release slot is available for rollback"),
            "missing previous slot",
            !recovery_mode,
        );
        return EXIT_PRE_SWAP_FAILED;
    };

    let target_dir = releases_dir.join(&target_tag);
    let target_bin = target_dir.join("mchub-server");
    if ensure_dir_not_symlink(&target_dir).is_err() || !is_regular_no_symlink(&target_bin) {
        tracker.finish(
            UpdateOperationState::FailedPreflight,
            EXIT_PRE_SWAP_FAILED,
            Some(&format!(
                "Rollback slot {} is missing a valid mchub-server binary",
                target_tag
            )),
            "invalid rollback slot",
            !recovery_mode,
        );
        return EXIT_PRE_SWAP_FAILED;
    }

    let target_manifest = read_slot_manifest(&target_dir);
    if opts.from_ui && !opts.force && !recovery_mode {
        let protocol_ok = target_manifest
            .as_ref()
            .is_some_and(|m| m.updater_protocol >= UPDATER_PROTOCOL_VERSION);
        if !protocol_ok {
            tracker.finish(
                UpdateOperationState::Rejected,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!(
                    "Previous slot {target_tag} does not declare updater_protocol >= {UPDATER_PROTOCOL_VERSION}; roll back via CLI with --force"
                )),
                "rollback slot updater_protocol too old",
                true,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    }

    let target_version = strip_v(&target_tag).to_string();
    tracker.set_target(&target_tag, &target_version);

    let target_schema = target_manifest
        .as_ref()
        .map(|m| m.db_schema_version)
        .or_else(|| {
            smoke_test_build_info(&target_bin, uid, gid)
                .ok()
                .map(|info| info.db_schema_version)
        });

    let matching_snapshot = find_rollback_snapshot(
        cfg,
        self_exe,
        uid,
        gid,
        &target_tag,
        existing_journal.as_ref().filter(|_| recovery_mode),
        target_schema,
    );

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            tracker.finish(
                UpdateOperationState::FailedPreflight,
                EXIT_PRE_SWAP_FAILED,
                Some(&format!("Failed to initialize async runtime: {err}")),
                "runtime init failed",
                !recovery_mode,
            );
            return EXIT_PRE_SWAP_FAILED;
        }
    };

    let _ = tracker.transition(
        UpdateOperationState::Stopping,
        &format!("stopping systemd unit {}", cfg.service_name),
    );
    if let Err(err) = systemctl_action("stop", &cfg.service_name) {
        if !recovery_mode {
            let _ = systemctl_action("start", &cfg.service_name);
        }
        tracker.finish(
            if recovery_mode {
                UpdateOperationState::RecoveryRequired
            } else {
                UpdateOperationState::Failed
            },
            if recovery_mode {
                EXIT_RECOVERY_REQUIRED
            } else {
                EXIT_PRE_SWAP_FAILED
            },
            Some(&err.to_string()),
            "failed to stop service for rollback",
            !recovery_mode,
        );
        return if recovery_mode {
            EXIT_RECOVERY_REQUIRED
        } else {
            EXIT_PRE_SWAP_FAILED
        };
    }

    let db_report = match helper_db_schema(self_exe, uid, gid, &cfg.data_dir) {
        Ok(report) => report,
        Err(err) => {
            if !recovery_mode {
                let _ = systemctl_action("start", &cfg.service_name);
                tracker.finish(
                    UpdateOperationState::FailedPreflight,
                    EXIT_PRE_SWAP_FAILED,
                    Some(&format!("Failed to inspect SQLite schema: {err}")),
                    "schema check failed before rollback",
                    true,
                );
                return EXIT_PRE_SWAP_FAILED;
            }
            DbSchemaReport {
                exists: true,
                schema_version: i64::MAX,
                min_reader_version: i64::MAX,
            }
        }
    };

    let schema_change = if db_report.exists {
        classify_schema_change(
            db_report.schema_version,
            db_report.min_reader_version,
            target_schema,
            true,
        )
    } else {
        UpdateSchemaChange::None
    };

    let incompatible = db_report.exists
        && matches!(
            schema_change,
            UpdateSchemaChange::IncompatibleDowngrade | UpdateSchemaChange::Unknown
        );
    let restore_path = if opts.restore_snapshot || incompatible {
        match matching_snapshot {
            Some(path) => Some(path),
            None => {
                if !recovery_mode {
                    let _ = systemctl_action("start", &cfg.service_name);
                }
                let reason = if opts.restore_snapshot {
                    format!("Snapshot restore was requested, but no valid snapshot matches {target_tag}")
                } else {
                    format!(
                        "Live DB schema v{} (min_reader v{}) is incompatible with rollback slot {target_tag} (schema {:?}) and no matching snapshot is available",
                        db_report.schema_version, db_report.min_reader_version, target_schema
                    )
                };
                let state = if recovery_mode {
                    UpdateOperationState::RecoveryRequired
                } else {
                    UpdateOperationState::FailedPreflight
                };
                let code = if recovery_mode {
                    EXIT_RECOVERY_REQUIRED
                } else {
                    EXIT_PRE_SWAP_FAILED
                };
                tracker.finish(
                    state,
                    code,
                    Some(&reason),
                    "rollback blocked before swap",
                    !recovery_mode,
                );
                return code;
            }
        }
    } else {
        None
    };

    if let Some(ref snap_to_restore) = restore_path {
        let _ = tracker.transition(
            UpdateOperationState::Snapshotting,
            "taking safety snapshot before restoring rollback SQLite snapshot",
        );
        if db_report.exists && db_report.schema_version != i64::MAX {
            match helper_snapshot_db(self_exe, uid, gid, &cfg.data_dir, &op_id) {
                Ok(meta) => {
                    let safety_path = cfg
                        .data_dir
                        .join("updater")
                        .join("snapshots")
                        .join(&op_id)
                        .join("mchub.sqlite");
                    tracker.log(&format!(
                        "safety snapshot saved at {} (schema=v{})",
                        safety_path.display(),
                        meta.schema_version
                    ));
                    tracker.set_snapshot(safety_path, meta.schema_version, meta.sha256);
                }
                Err(err) => {
                    if !recovery_mode {
                        let _ = systemctl_action("start", &cfg.service_name);
                    }
                    let (state, code) = if recovery_mode {
                        (
                            UpdateOperationState::RecoveryRequired,
                            EXIT_RECOVERY_REQUIRED,
                        )
                    } else {
                        (UpdateOperationState::Failed, EXIT_PRE_SWAP_FAILED)
                    };
                    tracker.finish(
                        state,
                        code,
                        Some(&format!("Failed to take safety snapshot: {err}")),
                        "safety snapshot failed before restore",
                        !recovery_mode,
                    );
                    return code;
                }
            }
        }

        if let Err(err) =
            helper_restore_db(self_exe, uid, gid, &cfg.data_dir, &op_id, snap_to_restore)
        {
            if !recovery_mode {
                let _ = systemctl_action("start", &cfg.service_name);
            }
            let (state, code) = if recovery_mode {
                (
                    UpdateOperationState::RecoveryRequired,
                    EXIT_RECOVERY_REQUIRED,
                )
            } else {
                (UpdateOperationState::Failed, EXIT_PRE_SWAP_FAILED)
            };
            tracker.finish(
                state,
                code,
                Some(&format!("Failed to restore rollback snapshot: {err}")),
                "rollback snapshot restore failed",
                !recovery_mode,
            );
            return code;
        }
        tracker.log(&format!(
            "restored SQLite snapshot {}",
            snap_to_restore.display()
        ));
    }

    let _ = tracker.transition(
        UpdateOperationState::Swapping,
        &format!("switching current symlink back to releases/{target_tag}"),
    );
    let swap_res = (|| -> Result<()> {
        atomic_swap_symlink(
            &cfg.root_dir.join("current"),
            Path::new(&format!("releases/{target_tag}")),
        )?;
        if !recovery_mode {
            if let Some(ref cur) = current_slot {
                if cur != &target_tag && ensure_dir_not_symlink(&releases_dir.join(cur)).is_ok() {
                    let _ = atomic_swap_symlink(
                        &cfg.root_dir.join("previous"),
                        Path::new(&format!("releases/{cur}")),
                    );
                }
            }
        }

        let _ = tracker.transition(
            UpdateOperationState::Starting,
            &format!("starting systemd unit {}", cfg.service_name),
        );
        systemctl_action("start", &cfg.service_name)?;

        let _ = tracker.transition(
            UpdateOperationState::Probing,
            "probing /api/hub/ready, MainPID executable, and stability window",
        );
        probe_service_health(
            &rt,
            cfg,
            self_exe,
            (uid, gid),
            &target_bin,
            true,
            &mut tracker,
        )?;
        Ok(())
    })();

    match swap_res {
        Ok(()) => {
            tracker.finish(
                UpdateOperationState::Succeeded,
                EXIT_OK,
                None,
                &format!("rolled back successfully to {target_tag}"),
                true,
            );
            prune_old_receipts(&cfg.state_dir, DEFAULT_KEEP_RECEIPTS);
            EXIT_OK
        }
        Err(err) => {
            tracker.finish(
                UpdateOperationState::RecoveryRequired,
                EXIT_RECOVERY_REQUIRED,
                Some(&format!("Rollback to {target_tag} failed: {err}")),
                "rollback cutover failed; manual recovery required",
                true,
            );
            EXIT_RECOVERY_REQUIRED
        }
    }
}

fn claim_request_file(data_dir: &Path) -> Result<ClaimResult> {
    ensure_dir_not_symlink(data_dir)?;
    let updater_dir = data_dir.join("updater");
    create_dir_if_missing_mode(&updater_dir, 0o700)?;
    let claimed_dir = updater_dir.join("claimed");
    create_dir_if_missing_mode(&claimed_dir, 0o700)?;

    let req_path = updater_dir.join("request.json");
    let stamp = Utc::now().format("%Y%m%dT%H%M%SZ");
    let claimed_path = claimed_dir.join(format!("req-{stamp}-{}.json", uuid::Uuid::new_v4()));

    // Move request.json out of the systemd-watched path before opening or validating it
    // so oversized, malformed, or symlinked payloads can never cause a PathExists restart loop.
    if let Err(err) = fs::rename(&req_path, &claimed_path) {
        if err.kind() == io::ErrorKind::NotFound {
            return Ok(ClaimResult::NoRequest);
        }
        return Err(err).with_context(|| {
            format!(
                "Failed to move {} to {}",
                req_path.display(),
                claimed_path.display()
            )
        });
    }
    fsync_dir_best_effort(&updater_dir);

    let file = open_regular_nofollow(&claimed_path).with_context(|| {
        format!(
            "Claimed update request {} is not a regular file",
            claimed_path.display()
        )
    })?;
    let mut buf = Vec::new();
    file.take((MAX_REQUEST_BYTES as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .with_context(|| format!("Failed to read claimed request {}", claimed_path.display()))?;
    let claimed_name = claimed_path.file_name().and_then(|n| n.to_str());
    prune_oldest_entries(
        &claimed_dir,
        DEFAULT_KEEP_CLAIMED_REQUESTS,
        false,
        claimed_name,
    );
    if buf.len() > MAX_REQUEST_BYTES {
        return Ok(ClaimResult::TooLarge { claimed_path });
    }
    Ok(ClaimResult::Claimed {
        claimed_path,
        bytes: buf,
    })
}

fn inspect_db_schema(data_dir: &Path) -> Result<DbSchemaReport> {
    ensure_dir_not_symlink(data_dir)?;
    let db_path = data_dir.join("mchub.sqlite");
    match fs::symlink_metadata(&db_path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                bail!("Database path {} is not a regular file", db_path.display());
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(DbSchemaReport {
                exists: false,
                schema_version: 0,
                min_reader_version: 0,
            });
        }
        Err(err) => {
            return Err(err).with_context(|| format!("Failed to stat {}", db_path.display()));
        }
    }
    read_sqlite_schema_report(&db_path)
}

fn read_sqlite_schema_report(db_path: &Path) -> Result<DbSchemaReport> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open SQLite database {}", db_path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA trusted_schema = OFF;")
        .context("Failed to configure SQLite safety pragmas")?;

    let user_version: i64 = conn
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .context("Failed to read SQLite PRAGMA user_version")?;
    let has_meta: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'schema_meta')",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    let min_reader_version = if has_meta {
        conn.query_row(
            "SELECT schema_version, min_reader_version FROM schema_meta WHERE id = 1",
            [],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()
        .ok()
        .flatten()
        .filter(|(recorded, _)| *recorded == user_version)
        .map(|(_, min_reader)| min_reader)
        .unwrap_or(user_version)
    } else {
        user_version
    };

    Ok(DbSchemaReport {
        exists: true,
        schema_version: user_version,
        min_reader_version,
    })
}

fn snapshot_db_for_op(data_dir: &Path, operation_id: &str) -> Result<Option<SnapshotMeta>> {
    if !is_valid_operation_id(operation_id) {
        bail!("Invalid operation_id '{operation_id}'");
    }
    let report = inspect_db_schema(data_dir)?;
    if !report.exists {
        return Ok(None);
    }

    let db_path = data_dir.join("mchub.sqlite");
    let updater_dir = data_dir.join("updater");
    let snapshots_root = updater_dir.join("snapshots");
    let op_dir = snapshots_root.join(operation_id);
    create_dir_if_missing_mode(&updater_dir, 0o700)?;
    create_dir_if_missing_mode(&snapshots_root, 0o700)?;
    create_dir_if_missing_mode(&op_dir, 0o700)?;

    let tmp_path = op_dir.join("mchub.sqlite.tmp");
    let final_path = op_dir.join("mchub.sqlite");
    let meta_path = op_dir.join("meta.json");
    if fs::symlink_metadata(&tmp_path).is_ok() {
        let _ = fs::remove_file(&tmp_path);
    }
    let tmp_str = tmp_path
        .to_str()
        .context("Snapshot destination path must be valid UTF-8")?;

    let conn = Connection::open_with_flags(
        &db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .or_else(|_| {
        Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
    })
    .with_context(|| format!("Failed to open live SQLite DB {}", db_path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA trusted_schema = OFF;")
        .context("Failed to configure SQLite safety pragmas")?;
    if let Err(err) = conn.execute("VACUUM INTO ?1", params![tmp_str]) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).context("VACUUM INTO snapshot failed");
    }
    drop(conn);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(err) = fs::set_permissions(&tmp_path, fs::Permissions::from_mode(0o600)) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err).context("Failed to chmod SQLite snapshot to 0600");
        }
    }

    if let Err(err) = verify_sqlite_integrity(&tmp_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).context("Snapshot failed SQLite integrity_check");
    }

    let (sha256, bytes) = match sha256_file(&tmp_path) {
        Ok(pair) => pair,
        Err(err) => {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
    };

    if let Err(err) = fs::rename(&tmp_path, &final_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err).context("Failed to finalize SQLite snapshot");
    }
    fsync_dir_best_effort(&op_dir);

    let meta = SnapshotMeta {
        operation_id: operation_id.to_string(),
        schema_version: report.schema_version,
        min_reader_version: report.min_reader_version,
        sha256,
        bytes,
        created_at: now_rfc3339(),
    };
    let meta_bytes = serde_json::to_vec_pretty(&meta).context("Failed to serialize meta.json")?;
    atomic_write_file(&meta_path, &meta_bytes, 0o600)?;

    rotate_snapshot_dirs(&snapshots_root, DEFAULT_KEEP_SLOTS, operation_id);
    Ok(Some(meta))
}

fn validate_snapshot_file(
    data_dir: &Path,
    snapshot_path: &Path,
    max_schema: Option<i64>,
) -> Result<PathBuf> {
    ensure_dir_not_symlink(data_dir)?;
    let sym_meta = fs::symlink_metadata(snapshot_path)
        .with_context(|| format!("Failed to stat snapshot {}", snapshot_path.display()))?;
    if sym_meta.file_type().is_symlink() || !sym_meta.is_file() {
        bail!(
            "Snapshot {} must be a regular file",
            snapshot_path.display()
        );
    }
    let canonical_snap = fs::canonicalize(snapshot_path).with_context(|| {
        format!(
            "Failed to canonicalize snapshot {}",
            snapshot_path.display()
        )
    })?;

    let allowed_snapshots = fs::canonicalize(data_dir.join("updater").join("snapshots")).ok();
    let allowed_backups = fs::canonicalize(data_dir.join("backups")).ok();
    let in_snapshots = allowed_snapshots
        .as_deref()
        .is_some_and(|dir| canonical_snap.starts_with(dir));
    let in_backups = allowed_backups
        .as_deref()
        .is_some_and(|dir| canonical_snap.starts_with(dir));
    if !in_snapshots && !in_backups {
        bail!(
            "Snapshot {} lies outside trusted snapshots/ and backups/ directories",
            canonical_snap.display()
        );
    }

    if let Some(snap_parent) = canonical_snap.parent() {
        let meta_path = snap_parent.join("meta.json");
        match fs::symlink_metadata(&meta_path) {
            Ok(meta_stat) => {
                if meta_stat.file_type().is_symlink() || !meta_stat.is_file() {
                    bail!("Snapshot meta.json must be a regular file");
                }
                let raw = read_bounded_regular_file(&meta_path, 16 * 1024)?;
                let meta: SnapshotMeta =
                    serde_json::from_slice(&raw).context("Failed to parse snapshot meta.json")?;
                if !is_valid_sha256_hex(&meta.sha256) {
                    bail!("Snapshot meta.json contains invalid sha256");
                }
                let (actual_sha, _) = sha256_file(&canonical_snap)?;
                if !verify_sha256_hex(&actual_sha, &meta.sha256) {
                    bail!("Snapshot SHA-256 mismatch against meta.json");
                }
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(err).context("Failed to inspect snapshot meta.json");
            }
        }
    }

    verify_sqlite_integrity(&canonical_snap)?;
    if let Some(limit_schema) = max_schema {
        let report = read_sqlite_schema_report(&canonical_snap)?;
        if report.schema_version > limit_schema {
            bail!(
                "Snapshot schema version v{} exceeds target binary schema v{limit_schema}",
                report.schema_version
            );
        }
    }
    Ok(canonical_snap)
}

fn restore_db_from_snapshot(
    data_dir: &Path,
    operation_id: &str,
    snapshot_path: &Path,
) -> Result<()> {
    if !is_valid_operation_id(operation_id) {
        bail!("Invalid operation_id '{operation_id}'");
    }
    let canonical_snap = validate_snapshot_file(data_dir, snapshot_path, None)?;

    let updater_dir = data_dir.join("updater");
    let quarantine_root = updater_dir.join("quarantine");
    let quarantine_dir = quarantine_root.join(operation_id);
    create_dir_if_missing_mode(&updater_dir, 0o700)?;
    create_dir_if_missing_mode(&quarantine_root, 0o700)?;
    create_dir_if_missing_mode(&quarantine_dir, 0o700)?;

    let restore_tmp = data_dir.join("mchub.sqlite.restore.tmp");
    if fs::symlink_metadata(&restore_tmp).is_ok() {
        let _ = fs::remove_file(&restore_tmp);
    }
    copy_regular_file_mode(&canonical_snap, &restore_tmp, 0o600)?;

    let mut moved: Vec<(PathBuf, PathBuf)> = Vec::new();
    for name in ["mchub.sqlite", "mchub.sqlite-wal", "mchub.sqlite-shm"] {
        let live_path = data_dir.join(name);
        if fs::symlink_metadata(&live_path).is_err() {
            continue;
        }
        let mut dest = quarantine_dir.join(name);
        if fs::symlink_metadata(&dest).is_ok() {
            dest = quarantine_dir.join(format!("{name}.{}", uuid::Uuid::new_v4()));
        }
        if let Err(err) = fs::rename(&live_path, &dest) {
            for (orig, quarantined) in moved.into_iter().rev() {
                let _ = fs::rename(quarantined, orig);
            }
            let _ = fs::remove_file(&restore_tmp);
            return Err(err).with_context(|| {
                format!(
                    "Failed to quarantine live SQLite file {}",
                    live_path.display()
                )
            });
        }
        moved.push((live_path, dest));
    }

    let live_db = data_dir.join("mchub.sqlite");
    if let Err(err) = fs::rename(&restore_tmp, &live_db) {
        let _ = fs::remove_file(&restore_tmp);
        for (orig, quarantined) in moved.into_iter().rev() {
            let _ = fs::rename(quarantined, orig);
        }
        return Err(err).context("Failed to move restored SQLite database into place");
    }

    fsync_dir_best_effort(&quarantine_dir);
    fsync_dir_best_effort(data_dir);
    prune_oldest_entries(
        &quarantine_root,
        DEFAULT_KEEP_QUARANTINE_DIRS,
        true,
        Some(operation_id),
    );
    Ok(())
}

fn find_compatible_pre_migration_backup_file(
    data_dir: &Path,
    max_schema: i64,
) -> Result<Option<PathBuf>> {
    ensure_dir_not_symlink(data_dir)?;
    let backups_dir = data_dir.join("backups");
    if ensure_dir_not_symlink(&backups_dir).is_err() {
        return Ok(None);
    }
    let mut candidates: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in fs::read_dir(&backups_dir)
        .with_context(|| format!("Failed to read backups directory {}", backups_dir.display()))?
        .flatten()
    {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("pre-migration-") || !name.ends_with(".sqlite") {
            continue;
        }
        if !parse_pre_migration_from_version(&name).is_some_and(|v| v <= max_schema) {
            continue;
        }
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        candidates.push((modified, name, entry.path()));
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));

    for (_, _, path) in candidates {
        if let Ok(canonical) = validate_snapshot_file(data_dir, &path, Some(max_schema)) {
            return Ok(Some(canonical));
        }
    }
    Ok(None)
}

fn verify_sqlite_integrity(db_path: &Path) -> Result<()> {
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .with_context(|| format!("Failed to open SQLite file {}", db_path.display()))?;
    conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA trusted_schema = OFF;")?;
    let mut stmt = conn.prepare("PRAGMA integrity_check")?;
    let rows: Vec<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    if rows.len() == 1 && rows[0].eq_ignore_ascii_case("ok") {
        Ok(())
    } else {
        let preview = rows.into_iter().take(3).collect::<Vec<_>>().join("; ");
        bail!("SQLite integrity_check failed: {preview}");
    }
}

fn rotate_snapshot_dirs(snapshots_root: &Path, keep: usize, protected_op_id: &str) {
    let Ok(entries) = fs::read_dir(snapshots_root) else {
        return;
    };
    let mut dirs: Vec<(String, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !is_valid_operation_id(&name) {
            continue;
        }
        let sort_key = read_bounded_regular_file(&entry.path().join("meta.json"), 16 * 1024)
            .ok()
            .and_then(|b| serde_json::from_slice::<SnapshotMeta>(&b).ok())
            .map(|m| m.created_at)
            .unwrap_or_else(|| {
                entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .map(|t| DateTime::<Utc>::from(t).to_rfc3339_opts(SecondsFormat::Millis, true))
                    .unwrap_or_default()
            });
        dirs.push((sort_key, name, entry.path()));
    }
    dirs.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (idx, (_, name, path)) in dirs.into_iter().enumerate() {
        if idx < keep || name == protected_op_id {
            continue;
        }
        let _ = fs::remove_dir_all(path);
    }
}

fn snapshot_created_at_rfc3339(canonical_snap: &Path) -> Result<String> {
    if canonical_snap.file_name().and_then(|n| n.to_str()) == Some("mchub.sqlite") {
        if let Some(parent) = canonical_snap.parent() {
            let meta_path = parent.join("meta.json");
            if is_regular_no_symlink(&meta_path) {
                if let Ok(raw) = read_bounded_regular_file(&meta_path, 16 * 1024) {
                    if let Ok(meta) = serde_json::from_slice::<SnapshotMeta>(&raw) {
                        let trimmed = meta.created_at.trim();
                        if !trimmed.is_empty() {
                            return Ok(trimmed.to_string());
                        }
                    }
                }
            }
        }
    }
    let modified = fs::symlink_metadata(canonical_snap)
        .and_then(|m| m.modified())
        .with_context(|| {
            format!(
                "Failed to read modification timestamp for {}",
                canonical_snap.display()
            )
        })?;
    Ok(DateTime::<Utc>::from(modified).to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn prune_oldest_entries(dir: &Path, keep: usize, dirs_only: bool, protected_name: Option<&str>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let mut items: Vec<(SystemTime, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || (dirs_only && !ft.is_dir()) || (!dirs_only && !ft.is_file()) {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let modified = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        items.push((modified, name, entry.path()));
    }
    items.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    for (idx, (_, name, path)) in items.into_iter().enumerate() {
        if idx < keep || protected_name == Some(name.as_str()) {
            continue;
        }
        if dirs_only {
            let _ = fs::remove_dir_all(path);
        } else {
            let _ = fs::remove_file(path);
        }
    }
}

fn prune_old_receipts(state_dir: &Path, keep: usize) {
    let receipts = read_recent_receipts(state_dir, usize::MAX);
    let receipts_dir = state_dir.join("receipts");
    let logs_dir = state_dir.join("logs");
    for old in receipts.into_iter().skip(keep) {
        if !is_valid_operation_id(&old.id) {
            continue;
        }
        let _ = fs::remove_file(receipts_dir.join(format!("{}.json", old.id)));
        let _ = fs::remove_file(logs_dir.join(format!("{}.log", old.id)));
    }
}

fn helper_db_schema(
    self_exe: &Path,
    uid: u32,
    gid: u32,
    data_dir: &Path,
) -> Result<DbSchemaReport> {
    let data_str = data_dir.to_str().context("data_dir must be valid UTF-8")?;
    let out = run_as_service_user(
        self_exe,
        uid,
        gid,
        &["release", "_helper", "db-schema", "--data-dir", data_str],
        HELPER_DEFAULT_TIMEOUT_SECS,
    )?;
    if !out.success() {
        bail!("db-schema helper failed: {}", out.stderr_text());
    }
    serde_json::from_slice(&out.stdout).context("Invalid JSON returned by db-schema helper")
}

fn helper_snapshot_db(
    self_exe: &Path,
    uid: u32,
    gid: u32,
    data_dir: &Path,
    op_id: &str,
) -> Result<SnapshotMeta> {
    let data_str = data_dir.to_str().context("data_dir must be valid UTF-8")?;
    let out = run_as_service_user(
        self_exe,
        uid,
        gid,
        &[
            "release",
            "_helper",
            "snapshot-db",
            "--data-dir",
            data_str,
            "--op-id",
            op_id,
        ],
        HELPER_SNAPSHOT_TIMEOUT_SECS,
    )?;
    if !out.success() {
        bail!("snapshot-db helper failed: {}", out.stderr_text());
    }
    serde_json::from_slice(&out.stdout).context("Invalid JSON returned by snapshot-db helper")
}

fn helper_restore_db(
    self_exe: &Path,
    uid: u32,
    gid: u32,
    data_dir: &Path,
    op_id: &str,
    snapshot_path: &Path,
) -> Result<()> {
    let data_str = data_dir.to_str().context("data_dir must be valid UTF-8")?;
    let snap_str = snapshot_path
        .to_str()
        .context("snapshot path must be valid UTF-8")?;
    let out = run_as_service_user(
        self_exe,
        uid,
        gid,
        &[
            "release",
            "_helper",
            "restore-db",
            "--data-dir",
            data_str,
            "--op-id",
            op_id,
            "--snapshot",
            snap_str,
        ],
        HELPER_SNAPSHOT_TIMEOUT_SECS,
    )?;
    if !out.success() {
        bail!("restore-db helper failed: {}", out.stderr_text());
    }
    Ok(())
}

fn helper_check_snapshot(
    self_exe: &Path,
    uid: u32,
    gid: u32,
    data_dir: &Path,
    snapshot_path: &Path,
    max_schema: Option<i64>,
) -> Option<RestoreSource> {
    let data_str = data_dir.to_str()?;
    let snap_str = snapshot_path.to_str()?;
    let max_str = max_schema.map(|v| v.to_string());
    let mut args = vec![
        "release",
        "_helper",
        "check-snapshot",
        "--data-dir",
        data_str,
        "--snapshot",
        snap_str,
    ];
    if let Some(ref s) = max_str {
        args.push("--max-schema");
        args.push(s);
    }
    let out = run_as_service_user(self_exe, uid, gid, &args, HELPER_SNAPSHOT_TIMEOUT_SECS).ok()?;
    if !out.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn helper_find_backup(
    self_exe: &Path,
    uid: u32,
    gid: u32,
    data_dir: &Path,
    max_schema: i64,
) -> Option<RestoreSource> {
    let data_str = data_dir.to_str()?;
    let max_str = max_schema.to_string();
    let out = run_as_service_user(
        self_exe,
        uid,
        gid,
        &[
            "release",
            "_helper",
            "find-backup",
            "--data-dir",
            data_str,
            "--max-schema",
            &max_str,
        ],
        HELPER_SNAPSHOT_TIMEOUT_SECS,
    )
    .ok()?;
    if !out.success() {
        return None;
    }
    serde_json::from_slice(&out.stdout).ok()
}

fn resolve_compatible_restore_source(
    cfg: &ManagerConfig,
    self_exe: &Path,
    uid: u32,
    gid: u32,
    target_schema: i64,
) -> Option<RestoreSource> {
    for op in read_recent_receipts(&cfg.state_dir, DEFAULT_KEEP_RECEIPTS) {
        if op.action != UpdateOperationAction::Apply || op.state != UpdateOperationState::Succeeded
        {
            continue;
        }
        if op
            .snapshot_schema_version
            .is_some_and(|v| v > target_schema)
        {
            continue;
        }
        if let Some(ref path_str) = op.snapshot_path {
            if let Some(valid) = helper_check_snapshot(
                self_exe,
                uid,
                gid,
                &cfg.data_dir,
                Path::new(path_str),
                Some(target_schema),
            ) {
                return Some(valid);
            }
        }
    }
    helper_find_backup(self_exe, uid, gid, &cfg.data_dir, target_schema)
}

fn find_rollback_snapshot(
    cfg: &ManagerConfig,
    self_exe: &Path,
    uid: u32,
    gid: u32,
    target_tag: &str,
    recovery_journal: Option<&RecoveryJournal>,
    target_schema: Option<i64>,
) -> Option<PathBuf> {
    if let Some(journal) = recovery_journal {
        if journal.previous_slot.as_deref() == Some(target_tag) {
            if let Some(ref snap) = journal.snapshot_path {
                if let Some(valid) =
                    helper_check_snapshot(self_exe, uid, gid, &cfg.data_dir, snap, target_schema)
                {
                    return Some(valid.path);
                }
            }
        }
    }
    let target_ver = strip_v(target_tag);
    for op in read_recent_receipts(&cfg.state_dir, DEFAULT_KEEP_RECEIPTS) {
        if op.action != UpdateOperationAction::Apply || op.state != UpdateOperationState::Succeeded
        {
            continue;
        }
        if strip_v(&op.from_version) != target_ver {
            continue;
        }
        if let Some(ref path_str) = op.snapshot_path {
            if let Some(valid) = helper_check_snapshot(
                self_exe,
                uid,
                gid,
                &cfg.data_dir,
                Path::new(path_str),
                target_schema,
            ) {
                return Some(valid.path);
            }
        }
    }
    None
}

fn smoke_test_build_info(binary_path: &Path, uid: u32, gid: u32) -> Result<UpdateBuildInfo> {
    let out = run_as_service_user(
        binary_path,
        uid,
        gid,
        &["build-info", "--json"],
        SMOKE_TEST_TIMEOUT_SECS,
    )?;
    if !out.success() {
        bail!(
            "Candidate build-info exited with {:?}: {}",
            out.exit_code,
            out.stderr_text()
        );
    }
    serde_json::from_slice(&out.stdout).context("Candidate build-info produced invalid JSON")
}

fn verify_gh_provenance(
    state_dir: &Path,
    tarball_path: &Path,
    repo: &str,
    token: Option<&str>,
) -> Result<()> {
    let gh_bin = find_executable_in_safe_path("gh")
        .context("gh CLI not found in system PATH for provenance attestation verification")?;
    ensure_dir_not_symlink(state_dir)?;
    let gh_home = state_dir.join("gh-home");
    let gh_cache = gh_home.join("cache");
    create_dir_if_missing_mode(&gh_home, 0o700)?;
    ensure_dir_mode(&gh_home, 0o700);
    create_dir_if_missing_mode(&gh_cache, 0o700)?;
    ensure_dir_mode(&gh_cache, 0o700);
    let mut cmd = Command::new(gh_bin);
    cmd.args(["attestation", "verify"])
        .arg(tarball_path)
        .args(["--repo", repo])
        .env_clear()
        .env("PATH", SAFE_PATH_ENV)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8")
        .env("HOME", &gh_home)
        .env("GH_CONFIG_DIR", &gh_home)
        .env("XDG_CACHE_HOME", &gh_cache);
    if let Some(tok) = token {
        cmd.env("GH_TOKEN", tok);
    }
    let out = run_command_bounded(
        cmd,
        PROVENANCE_TIMEOUT_SECS,
        MAX_HELPER_STDOUT_BYTES,
        MAX_HELPER_STDERR_BYTES,
    )?;
    if !out.success() {
        bail!(
            "gh attestation verify exited with {:?}: {}",
            out.exit_code,
            out.stderr_text()
        );
    }
    Ok(())
}

pub(crate) fn available_bytes_df(dir: &Path) -> Result<u64> {
    let mut cmd = Command::new("df");
    cmd.arg("-Pk")
        .arg(dir)
        .env_clear()
        .env("PATH", SAFE_PATH_ENV)
        .env("LC_ALL", "C");
    let out = run_command_bounded(cmd, 10, 8 * 1024, 4 * 1024)?;
    if !out.success() {
        bail!("df -Pk failed: {}", out.stderr_text());
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let data_line = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .nth(1)
        .context("Unexpected empty output from df -Pk")?;
    let avail_kib: u64 = data_line
        .split_whitespace()
        .nth(3)
        .context("Missing Available column in df -Pk output")?
        .parse()
        .context("Invalid numeric Available value in df -Pk output")?;
    Ok(avail_kib.saturating_mul(1024))
}

fn systemctl_action(action: &str, service_name: &str) -> Result<()> {
    let mut cmd = Command::new("systemctl");
    cmd.args([action, service_name])
        .env_clear()
        .env("PATH", SAFE_PATH_ENV)
        .env("LC_ALL", "C");
    let out = run_command_bounded(cmd, SYSTEMCTL_TIMEOUT_SECS, 8 * 1024, 8 * 1024)?;
    if !out.success() {
        bail!(
            "systemctl {action} {service_name} failed (exit {:?}): {}",
            out.exit_code,
            out.stderr_text()
        );
    }
    Ok(())
}

fn systemctl_show_value(service_name: &str, property: &str) -> Result<String> {
    let mut cmd = Command::new("systemctl");
    cmd.args(["show", "-p", property, "--value", service_name])
        .env_clear()
        .env("PATH", SAFE_PATH_ENV)
        .env("LC_ALL", "C");
    let out = run_command_bounded(cmd, 10, 4 * 1024, 4 * 1024)?;
    if !out.success() {
        bail!(
            "systemctl show -p {property} {service_name} failed: {}",
            out.stderr_text()
        );
    }
    Ok(out.stdout_text())
}

fn ready_probe_url(bind_addr: &SocketAddr) -> String {
    let port = bind_addr.port();
    match bind_addr.ip() {
        IpAddr::V4(v4) if v4.is_unspecified() => format!("http://127.0.0.1:{port}/api/hub/ready"),
        IpAddr::V6(v6) if v6.is_unspecified() => format!("http://[::1]:{port}/api/hub/ready"),
        IpAddr::V4(v4) => format!("http://{v4}:{port}/api/hub/ready"),
        IpAddr::V6(v6) => format!("http://[{v6}]:{port}/api/hub/ready"),
    }
}

fn probe_service_health(
    rt: &tokio::runtime::Runtime,
    cfg: &ManagerConfig,
    self_exe: &Path,
    service_ugid: (u32, u32),
    expected_exe: &Path,
    check_stability_window: bool,
    tracker: &mut OperationTracker,
) -> Result<()> {
    let (uid, gid) = service_ugid;
    let service_name = &cfg.service_name;
    let url = ready_probe_url(&cfg.bind_addr);
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(5))
        .build()
        .context("Failed to construct HTTP readiness probe client")?;

    let deadline = Instant::now() + Duration::from_secs(READY_TIMEOUT_SECS);
    let mut last_err: String;
    loop {
        match rt.block_on(client.get(&url).send()) {
            Ok(resp) if resp.status() == reqwest::StatusCode::OK => break,
            Ok(resp) => {
                last_err = format!("GET {url} returned HTTP {}", resp.status().as_u16());
            }
            Err(err) => {
                last_err = format!("GET {url} failed: {err}");
            }
        }
        if Instant::now() >= deadline {
            bail!("Readiness probe timed out after {READY_TIMEOUT_SECS}s ({last_err})");
        }
        thread::sleep(Duration::from_millis(READY_POLL_INTERVAL_MS));
    }

    let expected_canon = fs::canonicalize(expected_exe)
        .with_context(|| format!("Failed to canonicalize {}", expected_exe.display()))?;
    verify_service_main_exe(self_exe, uid, gid, service_name, &expected_canon)?;

    let initial_restarts: u64 = systemctl_show_value(service_name, "NRestarts")?
        .parse()
        .context("Invalid NRestarts value from systemctl")?;
    tracker.log(&format!(
        "readiness probe HTTP 200 ok; exe matches {}; NRestarts={initial_restarts}",
        expected_canon.display()
    ));

    if check_stability_window {
        let steps = STABILITY_WINDOW_SECS / STABILITY_POLL_INTERVAL_SECS;
        for _ in 0..steps {
            thread::sleep(Duration::from_secs(STABILITY_POLL_INTERVAL_SECS));
            let current_restarts: u64 = systemctl_show_value(service_name, "NRestarts")?
                .parse()
                .context("Invalid NRestarts value from systemctl")?;
            if current_restarts > initial_restarts {
                bail!(
                    "Service restarted during {STABILITY_WINDOW_SECS}s stability window \
                     (NRestarts {initial_restarts} -> {current_restarts})"
                );
            }
            verify_service_main_exe(self_exe, uid, gid, service_name, &expected_canon)?;
        }
        let resp = rt
            .block_on(client.get(&url).send())
            .with_context(|| format!("Final readiness check GET {url} failed"))?;
        if resp.status() != reqwest::StatusCode::OK {
            bail!(
                "Final readiness check GET {url} returned HTTP {}",
                resp.status().as_u16()
            );
        }
        tracker.log(&format!(
            "stability window ({STABILITY_WINDOW_SECS}s) passed with NRestarts={initial_restarts}"
        ));
    }

    Ok(())
}

fn verify_service_main_exe(
    self_exe: &Path,
    uid: u32,
    gid: u32,
    service_name: &str,
    expected_canon: &Path,
) -> Result<()> {
    let pid_raw = systemctl_show_value(service_name, "MainPID")?;
    let pid: u32 = pid_raw
        .parse()
        .with_context(|| format!("Invalid MainPID '{pid_raw}' from systemctl"))?;
    if pid <= 1 {
        bail!("Service {service_name} is not running (MainPID={pid})");
    }
    let pid_str = pid.to_string();
    let out = run_as_service_user(
        self_exe,
        uid,
        gid,
        &["release", "_helper", "read-pid-exe", "--pid", &pid_str],
        10,
    )
    .with_context(|| format!("Failed to inspect /proc/{pid}/exe as service user"))?;
    if !out.success() {
        bail!(
            "Failed to inspect /proc/{pid}/exe as service user: {}",
            out.stderr_text()
        );
    }
    let actual_raw = out.stdout_text();
    if actual_raw.is_empty() {
        bail!("read-pid-exe helper returned empty path for MainPID {pid}");
    }
    let actual_exe = PathBuf::from(actual_raw);
    if actual_exe != expected_canon {
        bail!(
            "Service MainPID {pid} executable {} does not match expected {}",
            actual_exe.display(),
            expected_canon.display()
        );
    }
    Ok(())
}

fn current_effective_ugid() -> Result<(u32, u32)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = fs::metadata("/proc/self")
            .context("Failed to inspect /proc/self for effective UID/GID")?;
        Ok((meta.uid(), meta.gid()))
    }
    #[cfg(not(unix))]
    {
        Ok((1000, 1000))
    }
}

fn resolve_service_ugid(service_user: &str, _data_dir: &Path) -> Result<(u32, u32)> {
    if service_user.is_empty()
        || !service_user
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        bail!("Invalid service username '{service_user}'");
    }
    let (cur_uid, cur_gid) = current_effective_ugid()?;
    let passwd = fs::read_to_string("/etc/passwd")
        .context("Failed to read /etc/passwd to resolve service user")?;
    for line in passwd.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split(':');
        let Some(name) = fields.next() else {
            continue;
        };
        if name != service_user {
            continue;
        }
        let _password = fields.next();
        let uid: u32 = fields
            .next()
            .context("Malformed UID field in /etc/passwd")?
            .parse()
            .context("Non-numeric UID in /etc/passwd")?;
        let gid: u32 = fields
            .next()
            .context("Malformed GID field in /etc/passwd")?
            .parse()
            .context("Non-numeric GID in /etc/passwd")?;
        if uid == 0 {
            bail!("Refusing to execute unprivileged helper as root user '{service_user}' (uid 0)");
        }
        return if cur_uid == 0 {
            Ok((uid, gid))
        } else {
            Ok((cur_uid, cur_gid))
        };
    }

    if cur_uid != 0 {
        Ok((cur_uid, cur_gid))
    } else {
        bail!("Service user '{service_user}' was not found in /etc/passwd")
    }
}

#[cfg(target_os = "linux")]
extern "C" {
    fn setgroups(size: usize, list: *const u32) -> i32;
    fn setgid(gid: u32) -> i32;
    fn setuid(uid: u32) -> i32;
}

#[cfg(target_os = "linux")]
unsafe fn drop_privileges_linux(uid: u32, gid: u32) -> io::Result<()> {
    if setgroups(0, std::ptr::null()) != 0 {
        return Err(io::Error::last_os_error());
    }
    if setgid(gid) != 0 {
        return Err(io::Error::last_os_error());
    }
    if setuid(uid) != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn run_as_service_user(
    exe: &Path,
    uid: u32,
    gid: u32,
    args: &[&str],
    timeout_secs: u64,
) -> Result<BoundedCommandOutput> {
    let (cur_uid, _) = current_effective_ugid()?;
    let mut cmd = Command::new(exe);
    cmd.args(args)
        .env_clear()
        .env("PATH", SAFE_PATH_ENV)
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8");

    if cur_uid == 0 {
        if uid == 0 {
            bail!("Refusing to spawn unprivileged helper with uid 0");
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::process::CommandExt;
            // Rust 1.93.1 keeps CommandExt::groups behind unstable #90747; drop supplementary
            // groups, gid, and uid together in pre_exec (before exec, while still root).
            unsafe {
                cmd.pre_exec(move || drop_privileges_linux(uid, gid));
            }
        }
        #[cfg(all(unix, not(target_os = "linux")))]
        {
            use std::os::unix::process::CommandExt;
            cmd.gid(gid).uid(uid);
        }
    }

    run_command_bounded(
        cmd,
        timeout_secs,
        MAX_HELPER_STDOUT_BYTES,
        MAX_HELPER_STDERR_BYTES,
    )
}

fn spawn_bounded_reader<R: Read + Send + 'static>(
    mut reader: R,
    max_bytes: usize,
) -> thread::JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut out = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let remaining = max_bytes.saturating_sub(out.len());
                    if remaining > 0 {
                        out.extend_from_slice(&buf[..n.min(remaining)]);
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        out
    })
}

fn run_command_bounded(
    mut cmd: Command,
    timeout_secs: u64,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<BoundedCommandOutput> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().context("Failed to spawn subprocess")?;
    let stdout_handle = child
        .stdout
        .take()
        .map(|r| spawn_bounded_reader(r, max_stdout));
    let stderr_handle = child
        .stderr
        .take()
        .map(|r| spawn_bounded_reader(r, max_stderr));

    let deadline = Instant::now() + Duration::from_secs(timeout_secs);
    let status = loop {
        match child.try_wait().context("Failed to poll subprocess")? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                bail!("Subprocess timed out after {timeout_secs}s");
            }
            None => thread::sleep(Duration::from_millis(50)),
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    Ok(BoundedCommandOutput {
        exit_code: status.code(),
        stdout,
        stderr,
    })
}

struct FallbackLayout {
    root_dir: PathBuf,
    data_dir: PathBuf,
    state_dir: PathBuf,
    service_user: String,
}

fn resolve_fallback_layout(trusted: Option<&HashMap<String, String>>) -> FallbackLayout {
    let is_root = current_effective_ugid().is_ok_and(|(uid, _)| uid == 0);
    let get_layout = |key: &str| {
        trusted.and_then(|m| m.get(key).cloned()).or_else(|| {
            if !is_root || trusted.is_none() {
                env_non_empty(key)
            } else {
                None
            }
        })
    };
    let state_dir = PathBuf::from(
        get_layout("MCHUB_UPDATE_STATE_DIR").unwrap_or_else(|| DEFAULT_STATE_DIR.to_string()),
    );
    let agent = read_trusted_agent_metadata(&state_dir, is_root);
    let root_dir = get_layout("MCHUB_UPDATE_ROOT_DIR")
        .or_else(|| get_layout("MCHUB_UPDATE_ROOT"))
        .map(PathBuf::from)
        .or_else(|| agent.as_ref().map(|a| a.root_dir.clone()))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT_DIR));
    let data_dir = get_layout("MCHUB_DATA_DIR")
        .map(PathBuf::from)
        .or_else(|| agent.as_ref().map(|a| a.data_dir.clone()))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
    let service_user = get_layout("MCHUB_UPDATE_SERVICE_USER")
        .or_else(|| agent.as_ref().map(|a| a.service_user.clone()))
        .unwrap_or_else(|| DEFAULT_SERVICE_USER.to_string());
    FallbackLayout {
        root_dir,
        data_dir,
        state_dir,
        service_user,
    }
}

fn best_effort_discard_unclaimed_request(
    fallback_data_dir: &Path,
    fallback_service_user: &str,
    fallback_state_dir: &Path,
    fallback_root_dir: &Path,
    reason: &str,
) {
    let Ok((cur_uid, _)) = current_effective_ugid() else {
        return;
    };
    let ugid = resolve_service_ugid(fallback_service_user, fallback_data_dir).or_else(|_| {
        if fallback_service_user != DEFAULT_SERVICE_USER {
            resolve_service_ugid(DEFAULT_SERVICE_USER, fallback_data_dir)
        } else {
            bail!("unable to resolve default service user")
        }
    });
    let Ok((uid, gid)) = ugid else {
        return;
    };
    if cur_uid == 0 && uid == 0 {
        return;
    }
    let Ok(self_exe) = env::current_exe() else {
        return;
    };
    let Some(data_dir_str) = fallback_data_dir.to_str() else {
        return;
    };
    let Ok(out) = run_as_service_user(
        &self_exe,
        uid,
        gid,
        &[
            "release",
            "_helper",
            "claim-request",
            "--data-dir",
            data_dir_str,
        ],
        HELPER_DEFAULT_TIMEOUT_SECS,
    ) else {
        return;
    };
    if out.exit_code == Some(EXIT_HELPER_NO_REQUEST) {
        return;
    }
    if ensure_state_dirs(fallback_state_dir, gid).is_err() {
        return;
    }
    let op_id = if out.success() {
        extract_valid_operation_id_best_effort(&out.stdout)
    } else {
        None
    }
    .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
    let from_version = detect_running_version(fallback_root_dir);
    let mut tracker = OperationTracker::new(
        fallback_state_dir.to_path_buf(),
        gid,
        None,
        op_id,
        UpdateOperationAction::Apply,
        None,
        from_version,
        None,
        detect_current_slot(fallback_root_dir),
        None,
    );
    let preserve_journal = is_recovery_required(read_recovery_journal(fallback_state_dir).as_ref());
    tracker.finish(
        UpdateOperationState::Rejected,
        EXIT_CONFIG_ERROR,
        Some(reason),
        "request rejected prior to claim",
        !preserve_journal,
    );
}

fn read_trusted_agent_metadata(state_dir: &Path, require_root: bool) -> Option<AgentMetadata> {
    #[cfg(unix)]
    if require_root {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if ensure_no_symlink_ancestors(state_dir).is_err() {
            return None;
        }
        let dir_meta = fs::symlink_metadata(state_dir).ok()?;
        if dir_meta.file_type().is_symlink()
            || !dir_meta.is_dir()
            || dir_meta.uid() != 0
            || (dir_meta.permissions().mode() & 0o022) != 0
        {
            return None;
        }
        let meta = fs::symlink_metadata(state_dir.join("agent.json")).ok()?;
        if meta.file_type().is_symlink()
            || !meta.is_file()
            || meta.uid() != 0
            || (meta.permissions().mode() & 0o022) != 0
        {
            return None;
        }
    }
    #[cfg(not(unix))]
    let _ = require_root;
    read_agent_metadata(state_dir)
}

impl ManagerConfig {
    fn load() -> Result<Self> {
        let trusted = load_trusted_env_file();
        Self::load_from_trusted(trusted.as_ref(), false)
    }

    fn load_from_trusted(
        trusted: Option<&HashMap<String, String>>,
        strict_root_env: bool,
    ) -> Result<Self> {
        let is_root = current_effective_ugid().is_ok_and(|(uid, _)| uid == 0);
        let strict = strict_root_env && is_root;
        let get_layout = |key: &str| {
            if strict {
                trusted.and_then(|m| m.get(key).cloned()).or_else(|| {
                    if trusted.is_none() {
                        env_non_empty(key)
                    } else {
                        None
                    }
                })
            } else {
                env_non_empty(key).or_else(|| trusted.and_then(|m| m.get(key).cloned()))
            }
        };
        let get_policy = |key: &str| {
            if strict {
                trusted.and_then(|m| m.get(key).cloned())
            } else {
                env_non_empty(key).or_else(|| trusted.and_then(|m| m.get(key).cloned()))
            }
        };

        let state_dir = PathBuf::from(
            get_layout("MCHUB_UPDATE_STATE_DIR").unwrap_or_else(|| DEFAULT_STATE_DIR.to_string()),
        );
        let agent = read_trusted_agent_metadata(&state_dir, is_root);

        let root_dir = get_layout("MCHUB_UPDATE_ROOT_DIR")
            .or_else(|| get_layout("MCHUB_UPDATE_ROOT"))
            .map(PathBuf::from)
            .or_else(|| agent.as_ref().map(|a| a.root_dir.clone()))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_ROOT_DIR));
        let data_dir = get_layout("MCHUB_DATA_DIR")
            .map(PathBuf::from)
            .or_else(|| agent.as_ref().map(|a| a.data_dir.clone()))
            .unwrap_or_else(|| PathBuf::from(DEFAULT_DATA_DIR));
        let service_name = get_layout("MCHUB_UPDATE_SERVICE_NAME")
            .or_else(|| get_layout("MCHUB_UPDATE_SERVICE"))
            .or_else(|| agent.as_ref().map(|a| a.service_name.clone()))
            .unwrap_or_else(|| DEFAULT_SERVICE_NAME.to_string());
        let service_user = get_layout("MCHUB_UPDATE_SERVICE_USER")
            .or_else(|| agent.as_ref().map(|a| a.service_user.clone()))
            .unwrap_or_else(|| DEFAULT_SERVICE_USER.to_string());
        let repo =
            get_policy("MCHUB_UPDATE_REPO").unwrap_or_else(|| DEFAULT_UPDATE_REPO.to_string());
        let api_base =
            get_policy("MCHUB_UPDATE_API_BASE").unwrap_or_else(|| DEFAULT_API_BASE.to_string());
        let download_base = get_policy("MCHUB_UPDATE_DOWNLOAD_BASE")
            .unwrap_or_else(|| DEFAULT_DOWNLOAD_BASE.to_string());
        let github_token =
            get_policy("MCHUB_UPDATE_GITHUB_TOKEN").or_else(|| get_policy("GITHUB_TOKEN"));
        let allow_insecure_loopback = if is_root {
            false
        } else {
            parse_bool_opt(get_policy("MCHUB_UPDATE_ALLOW_INSECURE_LOOPBACK"), false)
        };
        let allowed_authors = match get_policy("MCHUB_UPDATE_ALLOWED_AUTHORS") {
            Some(raw) => raw
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            None => DEFAULT_ALLOWED_AUTHORS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        };
        let bind_raw = get_policy("MCHUB_BIND").unwrap_or_else(|| DEFAULT_BIND_ADDR.to_string());
        let bind_addr: SocketAddr = bind_raw
            .parse()
            .with_context(|| format!("Invalid MCHUB_BIND address: {bind_raw}"))?;
        let allow_ui_downgrade =
            parse_bool_opt(get_policy("MCHUB_UPDATE_ALLOW_UI_DOWNGRADE"), false);
        let require_provenance =
            parse_bool_opt(get_policy("MCHUB_UPDATE_REQUIRE_PROVENANCE"), false);
        let signature_policy = match get_policy("MCHUB_UPDATE_SIGNATURE") {
            Some(raw) => UpdateSignaturePolicy::parse(&raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "MCHUB_UPDATE_SIGNATURE must be one of: auto, required, off (got '{raw}')"
                )
            })?,
            None => UpdateSignaturePolicy::Auto,
        };
        let trusted_keys = match get_policy("MCHUB_UPDATE_TRUSTED_KEYS") {
            Some(raw) => parse_trusted_keys_env(&raw).map_err(anyhow::Error::msg)?,
            None => Vec::new(),
        };
        let channel_setting = get_policy("MCHUB_UPDATE_CHANNEL");

        Ok(Self {
            root_dir,
            data_dir,
            state_dir,
            service_name,
            service_user,
            repo,
            api_base,
            download_base,
            github_token,
            allow_insecure_loopback,
            allowed_authors,
            bind_addr,
            allow_ui_downgrade,
            require_provenance,
            signature_policy,
            trusted_keys,
            channel_setting,
        })
    }

    /// The channel `release apply` uses: `--channel`, else the one `--tag` belongs to, else
    /// `MCHUB_UPDATE_CHANNEL`.
    fn apply_channel(
        &self,
        requested: Option<UpdateChannel>,
        tag: Option<&str>,
    ) -> Result<UpdateChannel> {
        match requested.or_else(|| tag.map(channel_of_tag)) {
            Some(channel) => Ok(channel),
            None => self.default_channel(),
        }
    }

    /// `MCHUB_UPDATE_CHANNEL`, or Stable if unset. Not part of `load` or `validate`: a typo here
    /// must not stop a rollback or an update started from the UI, which have no use for it.
    fn default_channel(&self) -> Result<UpdateChannel> {
        match self.channel_setting.as_deref().map(str::trim) {
            None | Some("") => Ok(UpdateChannel::Stable),
            Some(raw) => UpdateChannel::parse(raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "MCHUB_UPDATE_CHANNEL must be one of: stable, nightly (got '{raw}')"
                )
            }),
        }
    }

    fn validate(&self) -> Result<()> {
        if !is_valid_repo_slug(&self.repo) {
            bail!("Invalid MCHUB_UPDATE_REPO slug '{}'", self.repo);
        }
        if !is_valid_service_name(&self.service_name) {
            bail!("Invalid service name '{}'", self.service_name);
        }
        if self.allowed_authors.is_empty() {
            bail!("MCHUB_UPDATE_ALLOWED_AUTHORS must contain at least one author");
        }
        let resolved_keys =
            resolve_trusted_keys(&self.repo, &self.trusted_keys).map_err(anyhow::Error::msg)?;
        if self.signature_policy == UpdateSignaturePolicy::Required && resolved_keys.is_empty() {
            bail!(
                "MCHUB_UPDATE_SIGNATURE=required requires trusted Minisign keys for repository '{}'",
                self.repo
            );
        }
        let is_root = current_effective_ugid().is_ok_and(|(uid, _)| uid == 0);
        let allow_loopback = if is_root {
            false
        } else {
            self.allow_insecure_loopback
        };
        validate_github_base_url("MCHUB_UPDATE_API_BASE", &self.api_base, allow_loopback)
            .map_err(|msg| anyhow::anyhow!(msg))?;
        validate_github_base_url(
            "MCHUB_UPDATE_DOWNLOAD_BASE",
            &self.download_base,
            allow_loopback,
        )
        .map_err(|msg| anyhow::anyhow!(msg))?;
        Ok(())
    }
}

fn load_trusted_env_file() -> Option<HashMap<String, String>> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        for raw_path in [DEFAULT_UPDATER_ENV_FILE, DEFAULT_ENV_FILE] {
            let path = Path::new(raw_path);
            let meta = match fs::symlink_metadata(path) {
                Ok(meta) => meta,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => {
                    eprintln!(
                        "mchub updater: warning: ignoring env file {} ({err})",
                        path.display()
                    );
                    continue;
                }
            };
            if let Err(err) = ensure_no_symlink_ancestors(path) {
                eprintln!(
                    "mchub updater: warning: ignoring env file {} with unsafe ancestor ({err})",
                    path.display()
                );
                continue;
            }
            let mode = meta.permissions().mode() & 0o777;
            if meta.file_type().is_symlink() || !meta.is_file() {
                eprintln!(
                    "mchub updater: warning: ignoring non-regular env file {}",
                    path.display()
                );
                continue;
            }
            if meta.uid() != 0 || (mode & 0o022) != 0 {
                eprintln!(
                    "mchub updater: warning: ignoring untrusted env file {} \
                     (uid={}, mode={mode:04o}; expected uid=0 and not group/world-writable)",
                    path.display(),
                    meta.uid()
                );
                continue;
            }
            let iter = match dotenvy::from_path_iter(path) {
                Ok(iter) => iter,
                Err(err) => {
                    eprintln!(
                        "mchub updater: warning: failed to read trusted env file {}: {err}",
                        path.display()
                    );
                    continue;
                }
            };
            let mut map = HashMap::new();
            for item in iter {
                match item {
                    Ok((key, value)) => {
                        let trimmed = value.trim().to_string();
                        if !trimmed.is_empty() {
                            map.insert(key, trimmed);
                        }
                    }
                    Err(err) => {
                        eprintln!(
                            "mchub updater: warning: skipping malformed entry in {}: {err}",
                            path.display()
                        );
                    }
                }
            }
            return Some(map);
        }
        None
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn ensure_dir_mode(dir: &Path, mode: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if !meta.file_type().is_symlink()
                && meta.is_dir()
                && (meta.permissions().mode() & 0o777) != mode
            {
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(mode));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (dir, mode);
}

fn repair_regular_file_access(path: &Path, service_gid: u32, mode: Option<u32>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if meta.file_type().is_symlink() || !meta.is_file() {
        return;
    }
    #[cfg(unix)]
    if let Some(target_mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        if (meta.permissions().mode() & 0o777) != target_mode {
            if let Ok(file) = open_regular_nofollow(path) {
                let _ = file.set_permissions(fs::Permissions::from_mode(target_mode));
            }
        }
    }
    #[cfg(not(unix))]
    let _ = mode;
    ensure_group_owner(path, service_gid);
}

fn ensure_state_dirs(state_dir: &Path, service_gid: u32) -> Result<()> {
    ensure_no_symlink_ancestors(state_dir)?;
    create_dir_all_mode(state_dir, 0o750)?;
    let receipts_dir = state_dir.join("receipts");
    let logs_dir = state_dir.join("logs");
    create_dir_if_missing_mode(&receipts_dir, 0o750)?;
    create_dir_if_missing_mode(&logs_dir, 0o750)?;
    for dir in [state_dir, receipts_dir.as_path(), logs_dir.as_path()] {
        ensure_dir_mode(dir, 0o750);
        ensure_group_owner(dir, service_gid);
    }
    repair_regular_file_access(&state_dir.join(".lock"), service_gid, Some(0o640));
    repair_regular_file_access(&state_dir.join("agent.json"), service_gid, None);
    repair_regular_file_access(&state_dir.join("state.json"), service_gid, None);
    for dir in [&receipts_dir, &logs_dir] {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() || !ft.is_file() {
                    continue;
                }
                ensure_group_owner(&entry.path(), service_gid);
            }
        }
    }
    Ok(())
}

fn acquire_manager_lock(state_dir: &Path, service_gid: u32) -> Result<Option<File>> {
    let lock_path = state_dir.join(".lock");
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o640).custom_flags(open_nofollow_flag());
    }
    let file = opts
        .open(&lock_path)
        .with_context(|| format!("Failed to open lock file {}", lock_path.display()))?;
    if !file.metadata()?.is_file() {
        bail!("Lock path {} is not a regular file", lock_path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = file.set_permissions(fs::Permissions::from_mode(0o640));
    }
    ensure_group_owner(&lock_path, service_gid);
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(err).context("Failed to lock state_dir/.lock"),
    }
}

#[allow(clippy::too_many_arguments)]
fn write_rejected_receipt(
    cfg: &ManagerConfig,
    service_gid: u32,
    operation_id: String,
    action: UpdateOperationAction,
    channel: Option<UpdateChannel>,
    from_version: String,
    to_version: Option<String>,
    reason: &str,
    exit_code: i32,
) {
    let mut tracker = OperationTracker::new(
        cfg.state_dir.clone(),
        service_gid,
        cfg.github_token.clone(),
        operation_id,
        action,
        channel,
        from_version,
        to_version,
        detect_current_slot(&cfg.root_dir),
        None,
    );
    let preserve_journal = is_recovery_required(read_recovery_journal(&cfg.state_dir).as_ref());
    tracker.finish(
        UpdateOperationState::Rejected,
        exit_code,
        Some(reason),
        "request rejected",
        !preserve_journal,
    );
}

fn extract_valid_operation_id_best_effort(raw: &[u8]) -> Option<String> {
    let val: serde_json::Value = serde_json::from_slice(raw).ok()?;
    let id = val.get("operation_id")?.as_str()?;
    if is_valid_operation_id(id) {
        Some(id.to_string())
    } else {
        None
    }
}

fn detect_running_version(root_dir: &Path) -> String {
    let slot = detect_current_slot(root_dir);
    let build = current_build_info(slot.clone());
    match slot {
        Some(ref tag) if tag != &build.tag => strip_v(tag).to_string(),
        _ => build.version,
    }
}

fn resolve_slot_symlink(root_dir: &Path, link_path: &Path) -> Option<String> {
    let target = fs::read_link(link_path).ok()?;
    if target.is_relative() {
        let parts: Vec<&std::ffi::OsStr> = target
            .components()
            .filter_map(|c| match c {
                Component::CurDir => None,
                Component::Normal(s) => Some(Some(s)),
                _ => Some(None),
            })
            .collect::<Option<Vec<_>>>()?;
        if parts.len() == 2 && parts[0] == "releases" {
            let tag = parts[1].to_str()?;
            if parse_release_tag(tag).is_some() {
                return Some(tag.to_string());
            }
        }
        return None;
    }
    extract_slot_tag_under_releases(root_dir, &target)
}

fn extract_slot_tag_under_releases(root_dir: &Path, candidate_dir: &Path) -> Option<String> {
    let rel = candidate_dir.strip_prefix(root_dir).ok().or_else(|| {
        let canon_root = fs::canonicalize(root_dir).ok()?;
        let canon_cand = fs::canonicalize(candidate_dir).ok()?;
        let suffix = canon_cand.strip_prefix(&canon_root).ok()?;
        if suffix.components().count() == 2 {
            return candidate_dir.strip_prefix(&canon_root).ok();
        }
        None
    });
    let rel_owned: PathBuf = match rel {
        Some(r) => r.to_path_buf(),
        None => {
            let canon_root = fs::canonicalize(root_dir).ok()?;
            let canon_cand = fs::canonicalize(candidate_dir).ok()?;
            canon_cand.strip_prefix(&canon_root).ok()?.to_path_buf()
        }
    };
    let parts: Vec<&std::ffi::OsStr> = rel_owned
        .components()
        .filter_map(|c| match c {
            Component::CurDir => None,
            Component::Normal(s) => Some(Some(s)),
            _ => Some(None),
        })
        .collect::<Option<Vec<_>>>()?;
    if parts.len() == 2 && parts[0] == "releases" {
        let tag = parts[1].to_str()?;
        if parse_release_tag(tag).is_some() {
            return Some(tag.to_string());
        }
    }
    None
}

fn paths_match(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => false,
    }
}

fn open_regular_nofollow(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(open_nofollow_flag());
    }
    let file = opts.open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok(file)
}

fn read_bounded_regular_file(path: &Path, max_bytes: usize) -> Result<Vec<u8>> {
    let file = open_regular_nofollow(path)
        .with_context(|| format!("Failed to open regular file {}", path.display()))?;
    let mut buf = Vec::new();
    file.take((max_bytes as u64).saturating_add(1))
        .read_to_end(&mut buf)
        .with_context(|| format!("Failed to read {}", path.display()))?;
    if buf.len() > max_bytes {
        bail!(
            "File {} exceeds maximum allowed size of {} bytes",
            path.display(),
            max_bytes
        );
    }
    Ok(buf)
}

fn is_regular_no_symlink(path: &Path) -> bool {
    fs::symlink_metadata(path)
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

fn ensure_dir_not_symlink(dir: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(dir)
        .with_context(|| format!("Directory {} does not exist", dir.display()))?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        bail!("{} must be a real directory (not a symlink)", dir.display());
    }
    Ok(())
}

fn create_dir_if_missing_mode(dir: &Path, mode: u32) -> Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                bail!("{} must be a real directory (not a symlink)", dir.display());
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            fs::create_dir(dir)
                .with_context(|| format!("Failed to create directory {}", dir.display()))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(dir, fs::Permissions::from_mode(mode))
                    .with_context(|| format!("Failed to chmod directory {}", dir.display()))?;
            }
            #[cfg(not(unix))]
            let _ = mode;
            Ok(())
        }
        Err(err) => Err(err).with_context(|| format!("Failed to inspect {}", dir.display())),
    }
}

fn create_dir_all_mode(dir: &Path, mode: u32) -> Result<()> {
    ensure_no_symlink_ancestors(dir)?;
    if fs::symlink_metadata(dir).is_err() {
        fs::create_dir_all(dir)
            .with_context(|| format!("Failed to create directory {}", dir.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(dir, fs::Permissions::from_mode(mode))
                .with_context(|| format!("Failed to chmod directory {}", dir.display()))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        return Ok(());
    }
    ensure_dir_not_symlink(dir)
}

fn create_fresh_dir_mode(dir: &Path, mode: u32) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            bail!("Refusing non-directory staging path {}", dir.display());
        }
        fs::remove_dir_all(dir)
            .with_context(|| format!("Failed to clear stale staging dir {}", dir.display()))?;
    }
    create_dir_if_missing_mode(dir, mode)
}

fn check_dir_writable_no_symlink(dir: &Path) -> Result<()> {
    ensure_dir_not_symlink(dir)?;
    let probe = dir.join(format!(".mchub-doctor-probe.{}", uuid::Uuid::new_v4()));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(open_nofollow_flag());
    }
    let file = opts.open(&probe).context("directory is not writable")?;
    drop(file);
    let _ = fs::remove_file(&probe);
    Ok(())
}

fn append_log_line(path: &Path, line: &[u8], service_gid: u32) -> Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    ensure_dir_not_symlink(parent)?;
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o640).custom_flags(open_nofollow_flag());
    }
    let mut file = opts
        .open(path)
        .with_context(|| format!("Failed to open log file {}", path.display()))?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        bail!("Log file {} is not a regular file", path.display());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if (meta.permissions().mode() & 0o777) != 0o640 {
            let _ = file.set_permissions(fs::Permissions::from_mode(0o640));
        }
        if meta.gid() != service_gid {
            ensure_group_owner(path, service_gid);
        }
    }
    #[cfg(not(unix))]
    let _ = service_gid;
    file.write_all(line)?;
    Ok(())
}

fn copy_regular_file_mode(src: &Path, dst: &Path, mode: u32) -> Result<()> {
    let mut reader = open_regular_nofollow(src)
        .with_context(|| format!("Failed to open source file {}", src.display()))?;
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(mode).custom_flags(open_nofollow_flag());
    }
    let mut writer = opts
        .open(dst)
        .with_context(|| format!("Failed to create destination file {}", dst.display()))?;
    let res = (|| -> io::Result<()> {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            writer.set_permissions(fs::Permissions::from_mode(mode))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        io::copy(&mut reader, &mut writer)?;
        writer.sync_all()
    })();
    drop(writer);
    if let Err(err) = res {
        let _ = fs::remove_file(dst);
        return Err(err)
            .with_context(|| format!("Failed to copy {} to {}", src.display(), dst.display()));
    }
    Ok(())
}

fn copy_dir_recursive_no_symlinks(src: &Path, dst: &Path) -> Result<()> {
    ensure_dir_not_symlink(src)?;
    create_dir_if_missing_mode(dst, 0o755)?;
    for entry_res in
        fs::read_dir(src).with_context(|| format!("Failed to read {}", src.display()))?
    {
        let entry = entry_res?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            bail!("Refusing to copy symlink entry {}", entry.path().display());
        }
        let target = dst.join(entry.file_name());
        if ft.is_dir() {
            copy_dir_recursive_no_symlinks(&entry.path(), &target)?;
        } else if ft.is_file() {
            #[cfg(unix)]
            let mode = {
                use std::os::unix::fs::PermissionsExt;
                let m = entry.metadata()?.permissions().mode() & 0o755;
                if m == 0 {
                    0o644
                } else {
                    m
                }
            };
            #[cfg(not(unix))]
            let mode = 0o644;
            copy_regular_file_mode(&entry.path(), &target, mode)?;
        }
    }
    Ok(())
}

fn sha256_file(path: &Path) -> Result<(String, u64)> {
    let mut file = open_regular_nofollow(path)
        .with_context(|| format!("Failed to open {} for SHA-256", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hex::encode(hasher.finalize()), total))
}

fn ensure_group_owner(path: &Path, gid: u32) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok((cur_uid, _)) = current_effective_ugid() else {
            return;
        };
        if cur_uid != 0 {
            return;
        }
        if let Ok(meta) = fs::symlink_metadata(path) {
            if meta.gid() == gid {
                return;
            }
        }
        let _ = chown_numeric(path, None, Some(gid));
    }
    #[cfg(not(unix))]
    let _ = (path, gid);
}

fn chown_numeric(path: &Path, uid: Option<u32>, gid: Option<u32>) -> Result<()> {
    #[cfg(not(unix))]
    {
        let _ = (path, uid, gid);
        Ok(())
    }
    #[cfg(unix)]
    {
        let (cur_uid, _) = current_effective_ugid()?;
        if cur_uid != 0 {
            return Ok(());
        }
        let spec = match (uid, gid) {
            (Some(u), Some(g)) => format!("{u}:{g}"),
            (Some(u), None) => format!("{u}"),
            (None, Some(g)) => format!(":{g}"),
            (None, None) => return Ok(()),
        };
        let chown_bin = if Path::new("/usr/bin/chown").is_file() {
            "/usr/bin/chown"
        } else {
            "/bin/chown"
        };
        let mut cmd = Command::new(chown_bin);
        cmd.arg("--no-dereference")
            .arg(&spec)
            .arg("--")
            .arg(path)
            .env_clear()
            .env("PATH", SAFE_PATH_ENV)
            .env("LC_ALL", "C");
        let out = run_command_bounded(cmd, 10, 1024, 4096)?;
        if !out.success() {
            bail!(
                "chown --no-dereference {spec} {} failed: {}",
                path.display(),
                out.stderr_text()
            );
        }
        Ok(())
    }
}

fn fsync_dir_best_effort(dir: &Path) {
    if let Ok(file) = File::open(dir) {
        let _ = file.sync_all();
    }
}

fn find_executable_in_safe_path(name: &str) -> Option<PathBuf> {
    for dir in SAFE_PATH_ENV.split(':') {
        let candidate = Path::new(dir).join(name);
        if let Ok(meta) = fs::metadata(&candidate) {
            if meta.is_file() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if (meta.permissions().mode() & 0o111) != 0 {
                        return Some(candidate);
                    }
                }
                #[cfg(not(unix))]
                return Some(candidate);
            }
        }
    }
    None
}

fn parse_single_path_flag(args: &[String], flag: &str) -> Option<PathBuf> {
    if args.len() == 2 && args[0] == flag {
        Some(PathBuf::from(&args[1]))
    } else {
        None
    }
}

fn parse_flag_map(args: &[String], allowed: &[&str]) -> Result<HashMap<String, String>> {
    let mut map = HashMap::new();
    let mut idx = 0usize;
    while idx < args.len() {
        let flag = args[idx].as_str();
        if !allowed.contains(&flag) {
            bail!("Unknown flag: {flag}");
        }
        let value = args
            .get(idx + 1)
            .with_context(|| format!("Missing value for flag {flag}"))?;
        map.insert(flag.to_string(), value.clone());
        idx += 2;
    }
    Ok(map)
}

fn sanitize_error_message(raw: &str, secret_token: Option<&str>) -> String {
    let mut text = raw.to_string();
    if let Some(tok) = secret_token {
        if !tok.is_empty() {
            text = text.replace(tok, "[REDACTED]");
        }
    }
    let collapsed: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let mut redacted_words = Vec::new();
    let mut redact_next = false;
    for word in collapsed.split_whitespace() {
        if redact_next {
            redacted_words.push("[REDACTED]");
            redact_next = false;
            continue;
        }
        let lower = word.to_ascii_lowercase();
        if lower == "bearer" || lower == "authorization:" || lower == "token" {
            redacted_words.push(word);
            redact_next = true;
            continue;
        }
        if word.starts_with("ghp_")
            || word.starts_with("gho_")
            || word.starts_with("ghu_")
            || word.starts_with("ghs_")
            || word.starts_with("ghr_")
            || word.starts_with("github_pat_")
        {
            redacted_words.push("[REDACTED]");
            continue;
        }
        redacted_words.push(word);
    }
    let joined = redacted_words.join(" ");
    if joined.len() <= MAX_ERROR_LEN {
        return joined;
    }
    let mut end = MAX_ERROR_LEN.saturating_sub(3);
    while end > 0 && !joined.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &joined[..end])
}

fn strip_v(raw: &str) -> &str {
    raw.strip_prefix('v').unwrap_or(raw)
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_bool_opt(raw: Option<String>, default: bool) -> bool {
    match raw {
        Some(v) => matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        None => default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn atomic_swap_symlink_creates_and_replaces_target() {
        let dir = tempfile::tempdir().expect("tempdir");
        let link = dir.path().join("current");

        atomic_swap_symlink(&link, Path::new("releases/v0.1.0")).expect("create symlink");
        assert_eq!(
            fs::read_link(&link).expect("read initial symlink"),
            PathBuf::from("releases/v0.1.0")
        );

        atomic_swap_symlink(&link, Path::new("releases/v0.2.0")).expect("swap symlink");
        assert_eq!(
            fs::read_link(&link).expect("read swapped symlink"),
            PathBuf::from("releases/v0.2.0")
        );

        let leftovers: Vec<_> = fs::read_dir(dir.path())
            .expect("read dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".tmp."))
            .collect();
        assert!(leftovers.is_empty(), "unexpected temp files: {leftovers:?}");
    }

    #[test]
    fn prune_old_slots_keeps_newest_and_preserves_protected() {
        let dir = tempfile::tempdir().expect("tempdir");
        let releases = dir.path().join("releases");
        fs::create_dir(&releases).expect("create releases");
        for tag in ["v0.1.0", "v0.2.0", "v0.3.0", "v0.4.0", "v0.5.0"] {
            fs::create_dir(releases.join(tag)).expect("create slot");
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(releases.join("v0.5.0"), releases.join("v0.0.1"))
            .expect("create symlink");

        let removed =
            prune_old_slots(&releases, 3, &["v0.5.0", "v0.1.0"]).expect("prune with old protected");
        assert_eq!(removed, vec!["v0.2.0".to_string()]);
        assert!(releases.join("v0.5.0").is_dir());
        assert!(releases.join("v0.4.0").is_dir());
        assert!(releases.join("v0.3.0").is_dir());
        assert!(!releases.join("v0.2.0").exists());
        assert!(releases.join("v0.1.0").is_dir());
        #[cfg(unix)]
        assert!(fs::symlink_metadata(releases.join("v0.0.1")).is_ok());

        let removed_next = prune_old_slots(&releases, 3, &["v0.5.0", "v0.4.0"])
            .expect("prune after unprotecting v0.1.0");
        assert_eq!(removed_next, vec!["v0.1.0".to_string()]);
        assert!(!releases.join("v0.1.0").exists());
    }

    #[test]
    fn is_recovery_required_matches_cutover_states() {
        let make_journal = |state: UpdateOperationState| RecoveryJournal {
            operation_id: uuid::Uuid::new_v4().to_string(),
            action: UpdateOperationAction::Apply,
            state,
            from_version: "0.1.7".to_string(),
            to_version: Some("0.1.8".to_string()),
            previous_slot: Some("v0.1.7".to_string()),
            candidate_slot: Some("v0.1.8".to_string()),
            snapshot_path: None,
            snapshot_schema_version: None,
            snapshot_sha256: None,
            started_at: now_rfc3339(),
            updated_at: now_rfc3339(),
            error: None,
        };

        assert!(!is_recovery_required(None));
        for state in [
            UpdateOperationState::Swapping,
            UpdateOperationState::Starting,
            UpdateOperationState::Probing,
            UpdateOperationState::RollingBack,
            UpdateOperationState::RecoveryRequired,
        ] {
            assert!(
                is_recovery_required(Some(&make_journal(state))),
                "expected recovery required for {state:?}"
            );
        }
        for state in [
            UpdateOperationState::Idle,
            UpdateOperationState::Requested,
            UpdateOperationState::Claimed,
            UpdateOperationState::Resolving,
            UpdateOperationState::Downloading,
            UpdateOperationState::Verifying,
            UpdateOperationState::Staged,
            UpdateOperationState::Stopping,
            UpdateOperationState::Snapshotting,
            UpdateOperationState::Succeeded,
            UpdateOperationState::RolledBack,
            UpdateOperationState::Rejected,
            UpdateOperationState::FailedPreflight,
            UpdateOperationState::Failed,
        ] {
            assert!(
                !is_recovery_required(Some(&make_journal(state))),
                "did not expect recovery required for {state:?}"
            );
        }
    }

    #[test]
    fn claim_request_file_moves_malformed_and_unknown_field_json() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert_eq!(
            claim_request_file(dir.path()).expect("empty claim"),
            ClaimResult::NoRequest
        );

        let updater_dir = dir.path().join("updater");
        let req_path = updater_dir.join("request.json");
        fs::write(&req_path, b"{not valid json").expect("write malformed");
        match claim_request_file(dir.path()).expect("claim malformed") {
            ClaimResult::Claimed {
                claimed_path,
                bytes,
            } => {
                assert!(!req_path.exists());
                assert!(claimed_path.starts_with(updater_dir.join("claimed")));
                assert!(claimed_path.is_file());
                assert_eq!(bytes, b"{not valid json");
            }
            other => panic!("expected Claimed, got {other:?}"),
        }

        let unknown_payload = serde_json::json!({
            "operation_id": uuid::Uuid::new_v4().to_string(),
            "action": "apply",
            "target_tag": "v0.1.8",
            "expected_current_version": "0.1.7",
            "requested_at": "2026-12-11T00:00:00Z",
            "evil_url": "https://attacker.example/payload.tar.gz"
        });
        let raw = serde_json::to_vec(&unknown_payload).expect("serialize");
        fs::write(&req_path, &raw).expect("write unknown field json");
        match claim_request_file(dir.path()).expect("claim unknown field json") {
            ClaimResult::Claimed {
                claimed_path,
                bytes,
            } => {
                assert!(!req_path.exists());
                assert!(claimed_path.is_file());
                assert!(serde_json::from_slice::<UpdateRequestFile>(&bytes).is_err());
            }
            other => panic!("expected Claimed, got {other:?}"),
        }

        fs::write(&req_path, vec![b'x'; MAX_REQUEST_BYTES + 1]).expect("write oversized");
        match claim_request_file(dir.path()).expect("claim oversized") {
            ClaimResult::TooLarge { claimed_path } => {
                assert!(!req_path.exists());
                assert!(claimed_path.is_file());
            }
            other => panic!("expected TooLarge, got {other:?}"),
        }
    }

    #[test]
    fn apply_channel_follows_flag_then_tag_then_setting() {
        use UpdateChannel::{Nightly, Stable};
        let dir = tempfile::tempdir().expect("tempdir");
        let load = |setting: Option<&str>, strict_root_env: bool| {
            let mut trusted = HashMap::from([(
                "MCHUB_UPDATE_STATE_DIR".to_string(),
                dir.path().display().to_string(),
            )]);
            if let Some(raw) = setting {
                trusted.insert("MCHUB_UPDATE_CHANNEL".to_string(), raw.to_string());
            }
            // `rollback` and `process-request` need exactly these two steps to succeed.
            let cfg = ManagerConfig::load_from_trusted(Some(&trusted), strict_root_env)
                .expect("no channel setting may stop the config from loading");
            cfg.validate().expect("nor from validating");
            cfg
        };
        let (stable_tag, nightly_tag) = (Some("v0.2.3"), Some("v0.2.3-nightly.7.1"));

        let nightly = load(Some("nightly"), false);
        assert_eq!(nightly.apply_channel(None, None).unwrap(), Nightly);
        assert_eq!(nightly.apply_channel(None, stable_tag).unwrap(), Stable);
        assert_eq!(nightly.apply_channel(Some(Stable), None).unwrap(), Stable);
        assert_eq!(
            nightly.apply_channel(Some(Stable), nightly_tag).unwrap(),
            Stable
        );
        for unset in [None, Some(""), Some("  ")] {
            let cfg = load(unset, false);
            assert_eq!(cfg.apply_channel(None, None).unwrap(), Stable);
            assert_eq!(cfg.apply_channel(None, nightly_tag).unwrap(), Nightly);
        }

        for strict_root_env in [false, true] {
            let typo = load(Some("nightyl"), strict_root_env);
            assert_eq!(
                typo.apply_channel(None, None).unwrap_err().to_string(),
                "MCHUB_UPDATE_CHANNEL must be one of: stable, nightly (got 'nightyl')"
            );
            assert_eq!(typo.apply_channel(Some(Nightly), None).unwrap(), Nightly);
            assert_eq!(typo.apply_channel(None, stable_tag).unwrap(), Stable);
        }
    }

    #[test]
    fn update_request_file_rejects_unknown_fields() {
        let op_id = uuid::Uuid::new_v4().to_string();
        let valid = format!(
            r#"{{
                "operation_id": "{op_id}",
                "action": "apply",
                "channel": "stable",
                "target_tag": "v0.1.8",
                "expected_current_version": "0.1.7",
                "requested_at": "2026-12-11T00:00:00Z"
            }}"#
        );
        let parsed: UpdateRequestFile = serde_json::from_str(&valid).expect("valid request");
        assert_eq!(parsed.operation_id, op_id);

        let with_extra = format!(
            r#"{{
                "operation_id": "{op_id}",
                "action": "apply",
                "target_tag": "v0.1.8",
                "expected_current_version": "0.1.7",
                "requested_at": "2026-12-11T00:00:00Z",
                "unexpected": true
            }}"#
        );
        assert!(serde_json::from_str::<UpdateRequestFile>(&with_extra).is_err());
    }

    #[test]
    fn read_recent_receipts_orders_newest_first_and_log_tail_caps_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let receipts_dir = dir.path().join("receipts");
        let logs_dir = dir.path().join("logs");
        fs::create_dir_all(&receipts_dir).expect("receipts dir");
        fs::create_dir_all(&logs_dir).expect("logs dir");

        let id_old = "00000000-0000-4000-8000-000000000001";
        let id_tie_a = "00000000-0000-4000-8000-000000000002";
        let id_tie_b = "00000000-0000-4000-8000-000000000003";
        let id_new = "00000000-0000-4000-8000-000000000004";

        for (id, started_at) in [
            (id_old, "2026-12-01T10:00:00.000Z"),
            (id_tie_a, "2026-12-05T10:00:00.000Z"),
            (id_tie_b, "2026-12-05T10:00:00.000Z"),
            (id_new, "2026-12-10T10:00:00.000Z"),
        ] {
            let summary = UpdateOperationSummary {
                id: id.to_string(),
                action: UpdateOperationAction::Apply,
                state: UpdateOperationState::Succeeded,
                channel: Some(UpdateChannel::Stable),
                from_version: "0.1.7".to_string(),
                to_version: Some("0.1.8".to_string()),
                started_at: started_at.to_string(),
                updated_at: started_at.to_string(),
                completed_at: Some(started_at.to_string()),
                exit_code: Some(0),
                error: None,
                snapshot_path: None,
                snapshot_schema_version: None,
                has_log: true,
                signature_status: None,
                signature_key_id: None,
            };
            fs::write(
                receipts_dir.join(format!("{id}.json")),
                serde_json::to_vec(&summary).expect("serialize summary"),
            )
            .expect("write receipt");
        }

        // Invalid entries that must be skipped.
        fs::write(receipts_dir.join("not-a-uuid.json"), b"{}").expect("write invalid name");
        fs::write(
            receipts_dir.join("00000000-0000-4000-8000-000000000099.json"),
            b"not-json",
        )
        .expect("write invalid json");
        let mismatched = UpdateOperationSummary {
            id: id_old.to_string(),
            action: UpdateOperationAction::Apply,
            state: UpdateOperationState::Succeeded,
            channel: None,
            from_version: "0.1.7".to_string(),
            to_version: None,
            started_at: "2027-01-01T00:00:00.000Z".to_string(),
            updated_at: "2027-01-01T00:00:00.000Z".to_string(),
            completed_at: None,
            exit_code: Some(0),
            error: None,
            snapshot_path: None,
            snapshot_schema_version: None,
            has_log: false,
            signature_status: None,
            signature_key_id: None,
        };
        fs::write(
            receipts_dir.join("00000000-0000-4000-8000-000000000088.json"),
            serde_json::to_vec(&mismatched).expect("serialize mismatch"),
        )
        .expect("write mismatched receipt");

        let listed = read_recent_receipts(dir.path(), 3);
        let ids: Vec<&str> = listed.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, vec![id_new, id_tie_b, id_tie_a]);

        let log_path = logs_dir.join(format!("{id_new}.log"));
        fs::write(&log_path, "0123456789abcdefXYZ").expect("write log");
        let tail = read_operation_log_tail(dir.path(), id_new, 5).expect("read tail");
        assert_eq!(tail, "efXYZ");
        assert!(read_operation_log_tail(dir.path(), "../evil", 5).is_none());
    }

    #[test]
    fn snapshot_and_restore_db_roundtrip() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("mchub.sqlite");
        {
            let conn = Connection::open(&db_path).expect("create sqlite");
            conn.execute_batch(
                "PRAGMA user_version = 10;
                 CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL);
                 INSERT INTO items (name) VALUES ('alpha'), ('beta');",
            )
            .expect("seed db");
        }

        let op_id = uuid::Uuid::new_v4().to_string();
        let meta = snapshot_db_for_op(dir.path(), &op_id)
            .expect("snapshot db")
            .expect("snapshot present");
        assert_eq!(meta.operation_id, op_id);
        assert_eq!(meta.schema_version, 10);
        assert_eq!(meta.min_reader_version, 10);
        assert!(meta.bytes > 0);
        assert!(is_valid_sha256_hex(&meta.sha256));

        let snap_path = dir
            .path()
            .join("updater")
            .join("snapshots")
            .join(&op_id)
            .join("mchub.sqlite");
        assert!(snap_path.is_file());

        // Corrupt live DB and leave a stale WAL sidecar behind.
        fs::write(&db_path, b"corrupted-database-bytes").expect("corrupt live db");
        let wal_path = dir.path().join("mchub.sqlite-wal");
        fs::write(&wal_path, b"stale-wal-bytes").expect("write stale wal");

        let restore_op_id = uuid::Uuid::new_v4().to_string();
        restore_db_from_snapshot(dir.path(), &restore_op_id, &snap_path).expect("restore db");

        assert!(!wal_path.exists());
        let quarantine_dir = dir
            .path()
            .join("updater")
            .join("quarantine")
            .join(&restore_op_id);
        assert_eq!(
            fs::read(quarantine_dir.join("mchub.sqlite")).expect("quarantined db"),
            b"corrupted-database-bytes"
        );
        assert_eq!(
            fs::read(quarantine_dir.join("mchub.sqlite-wal")).expect("quarantined wal"),
            b"stale-wal-bytes"
        );

        let conn = Connection::open(&db_path).expect("reopen restored db");
        let mut stmt = conn
            .prepare("SELECT name FROM items ORDER BY id")
            .expect("prepare");
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .expect("query")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("collect");
        assert_eq!(names, vec!["alpha".to_string(), "beta".to_string()]);
    }

    #[test]
    fn is_manager_lock_held_tracks_exclusive_lock() {
        let dir = tempfile::tempdir().expect("tempdir");
        assert!(!is_manager_lock_held(dir.path()));

        let guard = acquire_manager_lock(dir.path(), 0)
            .expect("acquire lock")
            .expect("lock guard");
        assert!(is_manager_lock_held(dir.path()));

        drop(guard);
        assert!(!is_manager_lock_held(dir.path()));
    }
}
