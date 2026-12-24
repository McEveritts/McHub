pub mod archive;
pub mod container_hook;
pub mod github;
pub mod manager;
pub mod signing;
pub mod version;

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path as AxumPath, State};
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use chrono::{DateTime, SecondsFormat, Timelike, Utc};
use mchub_models::{
    ApplyUpdateRequest, RollbackUpdateRequest, SetUpdateChannelRequest, UpdateAutoWindowSummary,
    UpdateCapabilities, UpdateChannel, UpdateCheckSummary, UpdateContainerHookKind,
    UpdateDisabledReason, UpdateMode, UpdateOperationAccepted, UpdateOperationAction,
    UpdateOperationState, UpdateOperationSummary, UpdateReadinessCheck, UpdateReadinessResponse,
    UpdateReadinessStatus, UpdateReleaseInfo, UpdateSchemaChange, UpdateSignaturePolicy,
    UpdateSignatureStatus, UpdateSkippedRelease, UpdateStatusResponse,
};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use tokio::sync::{watch, Mutex, RwLock};
use tracing::{debug, info, warn};

use crate::auth::{self, AuthUser, OptionalConnectInfo};
use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::jellyfin;
use crate::state::AppState;
use crate::supervisor::contain;

use self::container_hook::{
    dispatch_container_hook, ContainerHookDispatchRequest, ContainerHookError,
};
use self::github::{
    FetchReleasesResult, GitHubClient, GitHubClientConfig, GitHubError, MAX_TEXT_ASSET_BYTES,
};
use self::manager::{
    available_bytes_df, check_layout_ok, detect_current_slot, is_manager_lock_held,
    is_recovery_required, is_valid_operation_id, read_operation_log_tail,
    read_pending_request_as_operation, read_previous_slot_info, read_receipt, read_recent_receipts,
    read_recovery_journal, UpdateRequestFile, MAX_LOG_TAIL_BYTES,
};
use self::signing::{
    resolve_trusted_keys, verify_sha256sums_signature, SignatureVerificationOutcome,
    MAX_MINISIG_BYTES, MINISIG_ASSET,
};
use self::version::{
    build_download_url, classify_schema_change, current_build_info, docker_pull_command,
    parse_release_tag, parse_sha256sums, parse_version_lenient, sanitize_github_html_url,
    sanitize_release_notes, select_release_for_channel, GitHubRelease, ReleaseManifest,
    SelectedRelease, UPDATER_PROTOCOL_VERSION,
};

const UPDATE_CHANNEL_SETTING_KEY: &str = "update_channel";
const CONTAINER_HOOK_PENDING_KEY: &str = "update_container_hook_pending";
const CONTAINER_HOOK_RECEIPTS_KEY: &str = "update_container_hook_receipts";
const CONTAINER_PREVIOUS_TAG_KEY: &str = "update_container_previous_tag";
pub const CONTAINER_HOOK_TIMEOUT_SECS: i64 = 15 * 60;
const READINESS_DISK_PASS_BYTES: u64 = 512 * 1024 * 1024;
const READINESS_DISK_WARN_BYTES: u64 = 128 * 1024 * 1024;
const SUCCESS_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const ERROR_CACHE_TTL: Duration = Duration::from_secs(60);
const MANUAL_CHECK_MIN_INTERVAL: Duration = Duration::from_secs(60);
const RECENT_RECEIPTS_LIMIT: usize = 10;
const WEBHOOK_CHECK_MIN_INTERVAL: Duration = Duration::from_secs(60);
const MAX_SEEN_WEBHOOK_DELIVERIES: usize = 256;
const ORPHAN_CUTOVER_ERROR: &str =
    "Previous update manager exited unexpectedly during cutover. Run rollback to recover.";
const ORPHAN_PRE_SWAP_ERROR: &str =
    "Previous update manager exited unexpectedly before switching release slots.";

/// Daily half-open UTC maintenance window `[start_minute, end_minute)` in minutes since
/// UTC midnight (`0..1440`). Supports overnight wrap-around when `start_minute > end_minute`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UtcMaintenanceWindow {
    pub start_minute: u16,
    pub end_minute: u16,
}

impl UtcMaintenanceWindow {
    /// Returns `true` if the UTC time `(hour, minute)` falls inside `[start_minute, end_minute)`
    /// modulo 1440 minutes.
    pub fn contains_utc_time(&self, hour: u32, minute: u32) -> bool {
        if hour >= 24 || minute >= 60 {
            return false;
        }
        let now = (hour * 60 + minute) as u16;
        if self.start_minute < self.end_minute {
            now >= self.start_minute && now < self.end_minute
        } else if self.start_minute > self.end_minute {
            now >= self.start_minute || now < self.end_minute
        } else {
            false
        }
    }

    /// Computes the next UTC start timestamp for this daily maintenance window strictly after `now`.
    pub fn next_window_start_utc(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        let hour = u32::from(self.start_minute / 60);
        let minute = u32::from(self.start_minute % 60);
        let today = now
            .date_naive()
            .and_hms_opt(hour, minute, 0)
            .expect("validated UTC HH:MM")
            .and_utc();
        if today > now {
            today
        } else {
            today + chrono::Duration::days(1)
        }
    }

    pub fn to_summary(&self, now: DateTime<Utc>) -> UpdateAutoWindowSummary {
        let active_now = self.contains_utc_time(now.hour(), now.minute());
        let next_start = self.next_window_start_utc(now);
        UpdateAutoWindowSummary {
            window: self.to_string(),
            next_start_at: next_start.to_rfc3339_opts(SecondsFormat::Secs, true),
            active_now,
        }
    }
}

impl fmt::Display for UtcMaintenanceWindow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02}:{:02}-{:02}:{:02}",
            self.start_minute / 60,
            self.start_minute % 60,
            self.end_minute / 60,
            self.end_minute % 60
        )
    }
}

fn parse_utc_hhmm(raw: &str) -> Result<u16, String> {
    let bytes = raw.as_bytes();
    if bytes.len() != 5 || bytes[2] != b':' {
        return Err("expected strict HH:MM-HH:MM UTC maintenance window".to_string());
    }
    if !bytes[0].is_ascii_digit()
        || !bytes[1].is_ascii_digit()
        || !bytes[3].is_ascii_digit()
        || !bytes[4].is_ascii_digit()
    {
        return Err("hours and minutes must use two ASCII digits (HH:MM-HH:MM)".to_string());
    }
    let hour = u16::from(bytes[0] - b'0') * 10 + u16::from(bytes[1] - b'0');
    let minute = u16::from(bytes[3] - b'0') * 10 + u16::from(bytes[4] - b'0');
    if hour > 23 || minute > 59 {
        return Err("hour must be 00..=23 and minute must be 00..=59".to_string());
    }
    Ok(hour * 60 + minute)
}

/// Parses a strict `"HH:MM-HH:MM"` UTC maintenance window (trimmed; 2 ASCII digits per field).
/// Overnight wrap-around windows (e.g. `"23:00-02:00"`) are allowed; equal endpoints are rejected.
pub fn parse_utc_maintenance_window(raw: &str) -> Result<UtcMaintenanceWindow, String> {
    let trimmed = raw.trim();
    let Some((start_raw, end_raw)) = trimmed.split_once('-') else {
        return Err("expected strict HH:MM-HH:MM UTC maintenance window".to_string());
    };
    let start_minute = parse_utc_hhmm(start_raw)?;
    let end_minute = parse_utc_hhmm(end_raw)?;
    if start_minute == end_minute {
        return Err("start and end times must differ".to_string());
    }
    Ok(UtcMaintenanceWindow {
        start_minute,
        end_minute,
    })
}

/// Computes how long the background updater loop should sleep when a daily UTC maintenance
/// window is configured, waking shortly after the next window start (with jitter strictly
/// shorter than the window duration) whenever that arrives sooner than the regular interval.
pub fn duration_until_window_wake(
    window: UtcMaintenanceWindow,
    now: DateTime<Utc>,
    max_interval_secs: u64,
    jitter_seed: u64,
) -> Duration {
    const DAY_SECS: u64 = 24 * 60 * 60;
    let start_sec = u64::from(window.start_minute) * 60;
    let end_sec = u64::from(window.end_minute) * 60;
    let window_secs = if end_sec > start_sec {
        end_sec - start_sec
    } else {
        DAY_SECS - start_sec + end_sec
    };
    let now_sec = u64::from(now.hour()) * 3600
        + u64::from(now.minute()) * 60
        + u64::from(now.second()).min(59);
    let until_next_start = if now_sec < start_sec {
        start_sec - now_sec
    } else {
        DAY_SECS - now_sec + start_sec
    };
    let max_window_jitter = (window_secs / 4).min(300);
    let window_jitter = if max_window_jitter == 0 {
        0
    } else {
        jitter_seed % max_window_jitter
    };
    let step_jitter = jitter_seed % 300;
    let base_sleep = max_interval_secs.saturating_add(step_jitter);
    let target_wake = until_next_start.saturating_add(window_jitter);
    Duration::from_secs(base_sleep.min(target_wake).max(1))
}

#[derive(Clone, Debug)]
struct CachedManifest {
    manifest: Option<ReleaseManifest>,
    asset_sha256: Option<String>,
    signature_status: UpdateSignatureStatus,
    signature_key_id: Option<String>,
    signature_detail: Option<String>,
    fetched_at: Instant,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingContainerHookOp {
    pub id: String,
    pub channel: UpdateChannel,
    pub from_version: String,
    pub target_tag: String,
    pub target_version: String,
    pub target_host: String,
    pub kind: UpdateContainerHookKind,
    #[serde(default)]
    pub signature_status: UpdateSignatureStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signature_key_id: Option<String>,
    pub started_at: String,
    pub updated_at: String,
}

impl PendingContainerHookOp {
    pub fn to_operation_summary(&self) -> UpdateOperationSummary {
        UpdateOperationSummary {
            id: self.id.clone(),
            action: UpdateOperationAction::Apply,
            state: UpdateOperationState::Starting,
            channel: Some(self.channel),
            from_version: self.from_version.clone(),
            to_version: Some(self.target_version.clone()),
            started_at: self.started_at.clone(),
            updated_at: self.updated_at.clone(),
            completed_at: None,
            exit_code: None,
            error: None,
            snapshot_path: None,
            snapshot_schema_version: None,
            has_log: false,
            signature_status: Some(self.signature_status),
            signature_key_id: self.signature_key_id.clone(),
        }
    }
}

fn strip_leading_v(raw: &str) -> &str {
    raw.trim().strip_prefix('v').unwrap_or(raw.trim())
}

pub fn read_pending_container_hook_op(db: &crate::db::Db) -> Option<PendingContainerHookOp> {
    let raw = db
        .get_app_setting(CONTAINER_HOOK_PENDING_KEY)
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())?;
    serde_json::from_str::<PendingContainerHookOp>(&raw).ok()
}

pub fn write_pending_container_hook_op(
    db: &crate::db::Db,
    op: Option<&PendingContainerHookOp>,
    actor_id: Option<&str>,
) -> ApiResult<()> {
    match op {
        Some(pending) => {
            let raw = serde_json::to_string(pending).map_err(|e| {
                ApiError::Internal(format!(
                    "Failed to serialize pending container hook op: {e}"
                ))
            })?;
            db.set_app_setting(CONTAINER_HOOK_PENDING_KEY, &raw, actor_id)
        }
        None => db.set_app_setting(CONTAINER_HOOK_PENDING_KEY, "", actor_id),
    }
}

pub fn read_container_hook_receipts(db: &crate::db::Db) -> Vec<UpdateOperationSummary> {
    let Some(raw) = db
        .get_app_setting(CONTAINER_HOOK_RECEIPTS_KEY)
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty())
    else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<UpdateOperationSummary>>(&raw).unwrap_or_default()
}

pub fn upsert_container_hook_receipt(
    db: &crate::db::Db,
    receipt: UpdateOperationSummary,
    actor_id: Option<&str>,
) -> ApiResult<()> {
    let mut list = read_container_hook_receipts(db);
    list.retain(|existing| existing.id != receipt.id);
    list.push(receipt);
    list.sort_by(|a, b| {
        b.started_at
            .cmp(&a.started_at)
            .then_with(|| b.id.cmp(&a.id))
    });
    list.truncate(RECENT_RECEIPTS_LIMIT);
    let raw = serde_json::to_string(&list).map_err(|e| {
        ApiError::Internal(format!("Failed to serialize container hook receipts: {e}"))
    })?;
    db.set_app_setting(CONTAINER_HOOK_RECEIPTS_KEY, &raw, actor_id)
}

pub fn read_container_previous_tag(db: &crate::db::Db) -> Option<String> {
    db.get_app_setting(CONTAINER_PREVIOUS_TAG_KEY)
        .ok()
        .flatten()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && parse_release_tag(s).is_some())
}

/// Reconciles any pending container-hook update operation persisted in `app_settings`:
/// - Marks `Succeeded` when `running_version` matches `pending.target_version`.
/// - Marks `Failed` when older than 15 minutes (`CONTAINER_HOOK_TIMEOUT_SECS`) without a version change.
/// - Leaves pending untouched otherwise.
pub fn reconcile_container_hook_with_version(
    db: &crate::db::Db,
    running_version: &str,
    now: DateTime<Utc>,
) -> Option<UpdateOperationSummary> {
    let pending = read_pending_container_hook_op(db)?;
    let now_iso = now.to_rfc3339_opts(SecondsFormat::Millis, true);
    let running_clean = strip_leading_v(running_version);
    let target_clean = strip_leading_v(&pending.target_version);
    let from_clean = strip_leading_v(&pending.from_version);

    let upgraded_to_or_past_target = running_clean == target_clean
        || match (
            parse_version_lenient(from_clean),
            parse_version_lenient(target_clean),
            parse_version_lenient(running_clean),
        ) {
            (Some(from_v), Some(target_v), Some(running_v)) => {
                target_v > from_v && running_v >= target_v
            }
            _ => false,
        };

    if upgraded_to_or_past_target {
        let landed_version = running_clean.to_string();
        let landed_tag = format!("v{landed_version}");
        let receipt = UpdateOperationSummary {
            id: pending.id.clone(),
            action: UpdateOperationAction::Apply,
            state: UpdateOperationState::Succeeded,
            channel: Some(pending.channel),
            from_version: pending.from_version.clone(),
            to_version: Some(landed_version.clone()),
            started_at: pending.started_at.clone(),
            updated_at: now_iso.clone(),
            completed_at: Some(now_iso),
            exit_code: Some(0),
            error: None,
            snapshot_path: None,
            snapshot_schema_version: None,
            has_log: false,
            signature_status: Some(pending.signature_status),
            signature_key_id: pending.signature_key_id.clone(),
        };
        let prev_tag = format!("v{from_clean}");
        if parse_release_tag(&prev_tag).is_some() {
            let _ = db.set_app_setting(CONTAINER_PREVIOUS_TAG_KEY, &prev_tag, None);
        }
        let _ = write_pending_container_hook_op(db, None, None);
        let _ = upsert_container_hook_receipt(db, receipt.clone(), None);
        if !db
            .audit_exists("update_succeeded", "update", &receipt.id)
            .unwrap_or(true)
        {
            let summary = format!(
                "Container update ({} -> {} via {}): Completed",
                pending.from_version, landed_tag, pending.target_host
            );
            let meta = serde_json::json!({
                "operation_id": receipt.id,
                "action": "apply",
                "state": "succeeded",
                "from_version": pending.from_version,
                "to_version": landed_version,
                "requested_target_version": pending.target_version,
                "kind": pending.kind.as_str(),
                "target_host": pending.target_host,
                "image_digest_verified": false,
            });
            let _ = db.record_audit(
                None,
                "update_succeeded",
                "update",
                &receipt.id,
                &summary,
                Some(&meta),
            );
        }
        return Some(receipt);
    }

    let timed_out = DateTime::parse_from_rfc3339(&pending.started_at)
        .map(|dt| {
            now.signed_duration_since(dt.with_timezone(&Utc))
                .num_seconds()
                >= CONTAINER_HOOK_TIMEOUT_SECS
        })
        .unwrap_or(true);
    if !timed_out {
        return None;
    }

    let err_msg = format!(
        "Container update to {} via {} did not complete within 15 minutes (still running v{}).",
        pending.target_tag, pending.target_host, running_clean
    );
    let receipt = UpdateOperationSummary {
        id: pending.id.clone(),
        action: UpdateOperationAction::Apply,
        state: UpdateOperationState::Failed,
        channel: Some(pending.channel),
        from_version: pending.from_version.clone(),
        to_version: Some(pending.target_version.clone()),
        started_at: pending.started_at.clone(),
        updated_at: now_iso.clone(),
        completed_at: Some(now_iso),
        exit_code: Some(1),
        error: Some(err_msg.clone()),
        snapshot_path: None,
        snapshot_schema_version: None,
        has_log: false,
        signature_status: Some(pending.signature_status),
        signature_key_id: pending.signature_key_id.clone(),
    };
    let _ = write_pending_container_hook_op(db, None, None);
    let _ = upsert_container_hook_receipt(db, receipt.clone(), None);
    if !db
        .audit_exists("update_failed", "update", &receipt.id)
        .unwrap_or(true)
    {
        let summary = format!(
            "Container update ({} -> {} via {}): Failed — {}",
            pending.from_version, pending.target_tag, pending.target_host, err_msg
        );
        let meta = serde_json::json!({
            "operation_id": receipt.id,
            "action": "apply",
            "state": "failed",
            "from_version": pending.from_version,
            "to_version": pending.target_version,
            "kind": pending.kind.as_str(),
            "target_host": pending.target_host,
        });
        let _ = db.record_audit(
            None,
            "update_failed",
            "update",
            &receipt.id,
            &summary,
            Some(&meta),
        );
    }
    Some(receipt)
}

#[derive(Clone, Debug)]
struct ChannelCacheEntry {
    etag: Option<String>,
    releases: Vec<GitHubRelease>,
    checked_at: DateTime<Utc>,
    fetched_instant: Instant,
    ok: bool,
    error: Option<String>,
    rate_limited_until: Option<DateTime<Utc>>,
}

#[derive(Default)]
struct UpdaterCache {
    channels: HashMap<UpdateChannel, ChannelCacheEntry>,
    manifests: HashMap<String, CachedManifest>,
    global_rate_limit_until: Option<DateTime<Utc>>,
    last_manual_check: Option<Instant>,
    last_webhook_check: HashMap<UpdateChannel, Instant>,
    webhook_refresh_in_flight: HashSet<UpdateChannel>,
    seen_webhook_deliveries: HashSet<String>,
    seen_webhook_delivery_order: VecDeque<String>,
}

pub struct UpdaterService {
    client: Option<GitHubClient>,
    cache: RwLock<UpdaterCache>,
    check_lock: Mutex<()>,
    action_lock: Mutex<()>,
}

impl UpdaterService {
    pub fn new(config: &Config) -> anyhow::Result<Arc<Self>> {
        let mode = detect_update_mode(config);
        let client = if matches!(mode, UpdateMode::Demo | UpdateMode::Off) {
            None
        } else {
            let gh_cfg = GitHubClientConfig {
                repo: config.update_repo.clone(),
                api_base: config.update_api_base.clone(),
                download_base: config.update_download_base.clone(),
                token: config.update_github_token.clone(),
                allow_insecure_loopback: config.update_allow_insecure_loopback,
            };
            Some(GitHubClient::new(gh_cfg).map_err(|e| anyhow::anyhow!("{e}"))?)
        };

        Ok(Arc::new(Self {
            client,
            cache: RwLock::new(UpdaterCache::default()),
            check_lock: Mutex::new(()),
            action_lock: Mutex::new(()),
        }))
    }

    pub async fn refresh_channel_cache(
        &self,
        config: &Config,
        channel: UpdateChannel,
        force_bypass_ttl: bool,
        is_manual: bool,
    ) {
        let mode = detect_update_mode(config);
        if matches!(mode, UpdateMode::Demo | UpdateMode::Off) {
            return;
        }
        let Some(ref client) = self.client else {
            return;
        };

        let _guard = self.check_lock.lock().await;
        let now_utc = Utc::now();
        let now_inst = Instant::now();

        let existing_etag = {
            let cache = self.cache.read().await;
            if let Some(until) = cache.global_rate_limit_until {
                if until > now_utc {
                    return;
                }
            }
            if is_manual {
                if let Some(prev_manual) = cache.last_manual_check {
                    if now_inst.duration_since(prev_manual) < MANUAL_CHECK_MIN_INTERVAL {
                        if let Some(entry) = cache.channels.get(&channel) {
                            if entry.ok {
                                return;
                            }
                        }
                    }
                }
            }
            if let Some(entry) = cache.channels.get(&channel) {
                let ttl = if entry.ok {
                    SUCCESS_CACHE_TTL
                } else {
                    ERROR_CACHE_TTL
                };
                if !force_bypass_ttl && now_inst.duration_since(entry.fetched_instant) < ttl {
                    return;
                }
                entry.etag.clone()
            } else {
                None
            }
        };

        if is_manual {
            self.cache.write().await.last_manual_check = Some(now_inst);
        }

        let result = client
            .fetch_releases_for_channel(channel, existing_etag.as_deref())
            .await;

        let new_entry = match result {
            Ok(FetchReleasesResult::NotModified { etag }) => {
                let prev = self.cache.read().await.channels.get(&channel).cloned();
                ChannelCacheEntry {
                    etag: etag.or_else(|| prev.as_ref().and_then(|p| p.etag.clone())),
                    releases: prev.map(|p| p.releases).unwrap_or_default(),
                    checked_at: now_utc,
                    fetched_instant: now_inst,
                    ok: true,
                    error: None,
                    rate_limited_until: None,
                }
            }
            Ok(FetchReleasesResult::Fetched { releases, etag }) => ChannelCacheEntry {
                etag,
                releases,
                checked_at: now_utc,
                fetched_instant: now_inst,
                ok: true,
                error: None,
                rate_limited_until: None,
            },
            Err(GitHubError::RateLimited { retry_at, message }) => {
                let parsed_until = retry_at
                    .as_deref()
                    .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
                    .map(|dt| dt.with_timezone(&Utc))
                    .unwrap_or_else(|| now_utc + chrono::Duration::seconds(60));
                let prev = self.cache.read().await.channels.get(&channel).cloned();
                self.cache.write().await.global_rate_limit_until = Some(parsed_until);
                ChannelCacheEntry {
                    etag: prev.as_ref().and_then(|p| p.etag.clone()),
                    releases: prev.map(|p| p.releases).unwrap_or_default(),
                    checked_at: now_utc,
                    fetched_instant: now_inst,
                    ok: false,
                    error: Some(message),
                    rate_limited_until: Some(parsed_until),
                }
            }
            Err(err) => {
                let prev = self.cache.read().await.channels.get(&channel).cloned();
                ChannelCacheEntry {
                    etag: prev.as_ref().and_then(|p| p.etag.clone()),
                    releases: prev.map(|p| p.releases).unwrap_or_default(),
                    checked_at: now_utc,
                    fetched_instant: now_inst,
                    ok: false,
                    error: Some(err.to_string()),
                    rate_limited_until: None,
                }
            }
        };

        // Best-effort metadata & signature hydration (`sha256sums.txt` + `.minisig` + `release-manifest.json`) for the top candidate.
        let arch = env!("MCHUB_EFFECTIVE_TARGET_ARCH");
        if new_entry.ok {
            let selection = select_release_for_channel(
                &new_entry.releases,
                channel,
                arch,
                &config.update_allowed_authors,
            );
            if let Some(selected) = selection.candidate {
                let tag = selected.release.tag_name.clone();
                let already_cached = !force_bypass_ttl
                    && self
                        .cache
                        .read()
                        .await
                        .manifests
                        .get(&tag)
                        .is_some_and(|entry| {
                            ((entry.manifest.is_some() && entry.asset_sha256.is_some())
                                && !entry.signature_status.blocks_apply()
                                && entry.signature_status != UpdateSignatureStatus::Unknown)
                                || Instant::now().duration_since(entry.fetched_at) < ERROR_CACHE_TTL
                        });
                if !already_cached {
                    let meta = hydrate_candidate_metadata(client, config, &selected).await;
                    let mut cache = self.cache.write().await;
                    if cache.manifests.len() >= 16 {
                        cache.manifests.clear();
                    }
                    cache.manifests.insert(tag, meta);
                }
            }
        }

        self.cache.write().await.channels.insert(channel, new_entry);
    }

    pub async fn build_status(&self, state: &AppState) -> ApiResult<UpdateStatusResponse> {
        let mode = detect_update_mode(&state.config);
        let root_dir = state.config.update_root_dir.clone();
        let data_dir = state.config.data_dir.clone();
        let state_dir = state.config.update_state_dir.clone();
        let service_name = state.config.update_service_name.clone();
        let db = state.db.clone();
        let cfg = state.config.clone();

        let (
            saved_channel,
            live_schema,
            live_min_reader,
            current_slot,
            layout_check,
            lock_held,
            journal,
            previous,
            pending_req,
            mut recent_operations,
            pending_container_op,
            container_receipts,
            container_prev_tag,
        ) = tokio::task::spawn_blocking(move || {
            let channel = read_saved_channel(&db, &cfg);
            let live_schema = db
                .schema_version()
                .unwrap_or(crate::db::LATEST_SCHEMA_VERSION);
            let live_min_reader = db.schema_min_reader_version().unwrap_or(live_schema);
            let current_slot = detect_current_slot(&root_dir);
            let layout_check = check_layout_ok(&root_dir, &data_dir, &state_dir, &service_name);
            let mut lock_held = is_manager_lock_held(&state_dir);
            let journal = read_recovery_journal(&state_dir);
            let previous = read_previous_slot_info(&root_dir, &state_dir);
            let pending_req = read_pending_request_as_operation(&data_dir);
            let recent_operations = read_recent_receipts(&state_dir, RECENT_RECEIPTS_LIMIT);
            let pending_container_op = read_pending_container_hook_op(&db);
            let container_receipts = read_container_hook_receipts(&db);
            let container_prev_tag = read_container_previous_tag(&db);
            if !lock_held
                && (journal.as_ref().is_some_and(|j| j.state.is_active())
                    || recent_operations.iter().any(|op| op.state.is_active()))
            {
                lock_held = is_manager_lock_held(&state_dir);
            }
            (
                channel,
                live_schema,
                live_min_reader,
                current_slot,
                layout_check,
                lock_held,
                journal,
                previous,
                pending_req,
                recent_operations,
                pending_container_op,
                container_receipts,
                container_prev_tag,
            )
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Updater status task failed: {e}")))?;

        let mut current = current_build_info(current_slot);
        current.db_schema_version = live_schema;
        current.db_min_reader_version = live_min_reader;

        let layout_ok = mode == UpdateMode::Systemd && layout_check.is_ok();
        let mut recovery_required = is_recovery_required(journal.as_ref());

        let (mut active_operation, from_pending) = if mode == UpdateMode::Container {
            if let Some(ref pending) = pending_container_op {
                (Some(pending.to_operation_summary()), true)
            } else {
                (None, false)
            }
        } else {
            match pending_req {
                Some(req) => (Some(req), true),
                None => {
                    let op = recent_operations
                        .iter()
                        .find(|op| op.state.is_active())
                        .cloned()
                        .or_else(|| {
                            journal
                                .as_ref()
                                .filter(|j| j.state.is_active() || recovery_required)
                                .map(|j| UpdateOperationSummary {
                                    id: j.operation_id.clone(),
                                    action: j.action,
                                    state: j.state,
                                    channel: None,
                                    from_version: j.from_version.clone(),
                                    to_version: j.to_version.clone(),
                                    started_at: j.started_at.clone(),
                                    updated_at: j.updated_at.clone(),
                                    completed_at: None,
                                    exit_code: None,
                                    error: j.error.clone(),
                                    snapshot_path: j
                                        .snapshot_path
                                        .as_ref()
                                        .map(|p| p.display().to_string()),
                                    snapshot_schema_version: j.snapshot_schema_version,
                                    has_log: false,
                                    signature_status: None,
                                    signature_key_id: None,
                                })
                        });
                    (op, false)
                }
            }
        };
        if !from_pending {
            if let Some(ref mut op) = active_operation {
                if reconcile_orphaned_operation(op, lock_held) {
                    recovery_required = true;
                }
            }
        }
        for op in &mut recent_operations {
            reconcile_orphaned_operation(op, lock_held);
        }
        if mode == UpdateMode::Container {
            for op in container_receipts {
                if !recent_operations
                    .iter()
                    .any(|existing| existing.id == op.id)
                {
                    recent_operations.push(op);
                }
            }
            recent_operations.sort_by(|a, b| {
                b.started_at
                    .cmp(&a.started_at)
                    .then_with(|| b.id.cmp(&a.id))
            });
            recent_operations.truncate(RECENT_RECEIPTS_LIMIT);
        }

        let has_previous = previous.is_some()
            || journal
                .as_ref()
                .and_then(|j| j.previous_slot.as_deref())
                .is_some();

        let container_hook_summary = (mode == UpdateMode::Container)
            .then(|| {
                state
                    .config
                    .update_container_hook
                    .as_ref()
                    .map(|h| h.summary())
            })
            .flatten();

        let (capabilities, disabled_reason) = compute_capabilities(
            mode,
            &layout_check,
            has_previous,
            recovery_required,
            container_hook_summary.is_some(),
            &state.config.update_repo,
            saved_channel,
        );

        let default_pull = (mode == UpdateMode::Container).then(|| {
            let tag_hint = match saved_channel {
                UpdateChannel::Stable => "latest",
                UpdateChannel::Nightly => "nightly",
            };
            docker_pull_command(&state.config.update_repo, tag_hint)
        });
        let rollback_pull_command = (mode == UpdateMode::Container).then(|| {
            let rb_tag = container_prev_tag
                .as_deref()
                .filter(|tag| *tag != current.tag.as_str())
                .unwrap_or(current.tag.as_str());
            docker_pull_command(&state.config.update_repo, rb_tag)
        });
        let auto_window = state
            .config
            .update_auto_window
            .map(|w| w.to_summary(Utc::now()));
        let signature_policy = state.config.update_signature_policy;

        if matches!(mode, UpdateMode::Demo | UpdateMode::Off) {
            return Ok(UpdateStatusResponse {
                mode,
                repo: state.config.update_repo.clone(),
                capabilities,
                disabled_reason,
                pull_command: None,
                rollback_pull_command: None,
                layout_ok: false,
                recovery_required: false,
                allow_ui_downgrade: false,
                require_password: false,
                signature_policy,
                container_hook: None,
                auto_window,
                current,
                previous: None,
                channel: saved_channel,
                update_available: false,
                pinned_ahead_of_channel: false,
                last_check: UpdateCheckSummary::default(),
                available: None,
                skipped: Vec::new(),
                operation: None,
                recent_operations: Vec::new(),
            });
        }

        let (cached_entry, cached_manifests) = {
            let cache = self.cache.read().await;
            (
                cache.channels.get(&saved_channel).cloned(),
                cache.manifests.clone(),
            )
        };

        let Some(entry) = cached_entry else {
            return Ok(UpdateStatusResponse {
                mode,
                repo: state.config.update_repo.clone(),
                capabilities,
                disabled_reason,
                pull_command: default_pull,
                rollback_pull_command,
                layout_ok,
                recovery_required,
                allow_ui_downgrade: state.config.update_allow_ui_downgrade,
                require_password: state.config.update_require_password,
                signature_policy,
                container_hook: container_hook_summary,
                auto_window,
                current,
                previous,
                channel: saved_channel,
                update_available: false,
                pinned_ahead_of_channel: false,
                last_check: UpdateCheckSummary::default(),
                available: None,
                skipped: Vec::new(),
                operation: active_operation,
                recent_operations,
            });
        };

        let last_check = UpdateCheckSummary {
            checked_at: Some(
                entry
                    .checked_at
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
            ),
            ok: entry.ok,
            error: entry.error.clone(),
            rate_limited_until: entry
                .rate_limited_until
                .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true)),
            from_cache: Instant::now().duration_since(entry.fetched_instant)
                > Duration::from_secs(2),
        };

        let selection = select_release_for_channel(
            &entry.releases,
            saved_channel,
            &current.arch,
            &state.config.update_allowed_authors,
        );
        let mut skipped: Vec<UpdateSkippedRelease> = selection.skipped;
        let current_parsed = parse_version_lenient(&current.version);

        let mut pinned_ahead_of_channel = false;
        let mut update_available = false;
        let mut pull_command = default_pull;

        let available = if let Some(selected) = selection.candidate {
            let tag = selected.release.tag_name.clone();
            let hydrated = cached_manifests.get(&tag);
            let manifest = hydrated.and_then(|h| h.manifest.as_ref());
            let asset_sha256 = hydrated.and_then(|h| h.asset_sha256.clone()).or_else(|| {
                manifest.and_then(|m| {
                    m.artifacts
                        .iter()
                        .find(|a| a.name == selected.asset_name)
                        .map(|a| a.sha256.clone())
                })
            });
            let (is_upgrade, is_downgrade) = match &current_parsed {
                Some(cur) => (selected.version > *cur, selected.version < *cur),
                None => (selected.version.to_string() != current.version, false),
            };
            if is_downgrade && saved_channel == UpdateChannel::Stable {
                pinned_ahead_of_channel = true;
            }
            let cand_schema = manifest.map(|m| m.db_schema_version);
            let schema_change =
                classify_schema_change(live_schema, live_min_reader, cand_schema, is_downgrade);
            let requires_schema_restore =
                matches!(schema_change, UpdateSchemaChange::IncompatibleDowngrade)
                    || (is_downgrade && schema_change == UpdateSchemaChange::Unknown);

            let protocol_ok =
                manifest.is_some_and(|m| m.updater_protocol >= UPDATER_PROTOCOL_VERSION);
            if mode == UpdateMode::Systemd && is_upgrade && manifest.is_some() && !protocol_ok {
                skipped.push(UpdateSkippedRelease {
                    tag: tag.clone(),
                    reason: "unsupported_updater_protocol".to_string(),
                    detail: "Release manifest does not advertise updater_protocol >= 1".to_string(),
                });
            }

            let recommended = if requires_schema_restore {
                if let Some(target_schema) = cand_schema {
                    let cfg_clone = state.config.clone();
                    tokio::task::spawn_blocking(move || {
                        crate::backup::find_latest_compatible_pre_migration_backup(
                            &cfg_clone,
                            target_schema,
                        )
                    })
                    .await
                    .ok()
                    .flatten()
                } else {
                    None
                }
            } else {
                None
            };

            let rel_pull = (mode == UpdateMode::Container)
                .then(|| docker_pull_command(&state.config.update_repo, &tag));
            if is_upgrade {
                update_available = true;
                if rel_pull.is_some() {
                    pull_command = rel_pull.clone();
                }
            }

            let (signature_status, signature_key_id, signature_detail) = match hydrated {
                Some(h) => (
                    h.signature_status,
                    h.signature_key_id.clone(),
                    h.signature_detail.clone(),
                ),
                None if signature_policy == UpdateSignaturePolicy::Off => (
                    UpdateSignatureStatus::Disabled,
                    None,
                    Some(
                        "Signature verification is turned off (MCHUB_UPDATE_SIGNATURE=off)."
                            .to_string(),
                    ),
                ),
                None if !selected.has_minisig => {
                    let outcome = verify_sha256sums_signature(
                        signature_policy,
                        &state.config.update_repo,
                        &state.config.update_trusted_keys,
                        &selected.version,
                        &tag,
                        selected.channel,
                        &[],
                        None,
                    );
                    (outcome.status, outcome.key_id, outcome.detail)
                }
                None => (UpdateSignatureStatus::Unknown, None, None),
            };

            Some(UpdateReleaseInfo {
                html_url: sanitize_github_html_url(
                    &state.config.update_download_base,
                    &state.config.update_repo,
                    &tag,
                ),
                download_url: build_download_url(
                    &state.config.update_download_base,
                    &state.config.update_repo,
                    &tag,
                    &selected.asset_name,
                ),
                version: selected.version.to_string(),
                tag,
                channel: selected.channel,
                prerelease: selected.release.prerelease,
                published_at: selected.release.published_at,
                asset_name: selected.asset_name,
                asset_sha256,
                asset_size: selected.asset_size,
                git_sha: manifest.map(|m| m.git_sha.clone()),
                notes_text: sanitize_release_notes(selected.release.body.as_deref()),
                db_schema_version: cand_schema,
                db_min_reader_version: manifest.map(|m| m.db_min_reader_version),
                updater_protocol: manifest.map(|m| m.updater_protocol),
                schema_change,
                is_upgrade,
                is_downgrade,
                requires_schema_restore,
                recommended_snapshot: recommended.as_ref().map(|b| b.filename.clone()),
                recommended_snapshot_at: recommended.map(|b| b.created_at),
                pull_command: rel_pull,
                signature_status,
                signature_key_id,
                signature_detail,
            })
        } else {
            None
        };

        Ok(UpdateStatusResponse {
            mode,
            repo: state.config.update_repo.clone(),
            capabilities,
            disabled_reason,
            pull_command,
            rollback_pull_command,
            layout_ok,
            recovery_required,
            allow_ui_downgrade: state.config.update_allow_ui_downgrade,
            require_password: state.config.update_require_password,
            signature_policy,
            container_hook: container_hook_summary,
            auto_window,
            current,
            previous,
            channel: saved_channel,
            update_available,
            pinned_ahead_of_channel,
            last_check,
            available,
            skipped,
            operation: active_operation,
            recent_operations,
        })
    }
}

async fn hydrate_candidate_metadata(
    client: &GitHubClient,
    config: &Config,
    selected: &SelectedRelease,
) -> CachedManifest {
    let tag = &selected.release.tag_name;
    let asset_name = &selected.asset_name;
    let sums_bytes = client
        .fetch_bytes_asset_bounded(tag, "sha256sums.txt", MAX_TEXT_ASSET_BYTES)
        .await
        .ok();

    let sig_outcome = match sums_bytes.as_deref() {
        Some(raw_sums) => {
            if config.update_signature_policy == UpdateSignaturePolicy::Off {
                verify_sha256sums_signature(
                    config.update_signature_policy,
                    &config.update_repo,
                    &config.update_trusted_keys,
                    &selected.version,
                    tag,
                    selected.channel,
                    raw_sums,
                    None,
                )
            } else if selected.has_minisig {
                match client
                    .fetch_bytes_asset_bounded(tag, MINISIG_ASSET, MAX_MINISIG_BYTES)
                    .await
                {
                    Ok(sig_bytes) => verify_sha256sums_signature(
                        config.update_signature_policy,
                        &config.update_repo,
                        &config.update_trusted_keys,
                        &selected.version,
                        tag,
                        selected.channel,
                        raw_sums,
                        Some(&sig_bytes),
                    ),
                    Err(GitHubError::HttpStatus { status: 404, .. }) => {
                        verify_sha256sums_signature(
                            config.update_signature_policy,
                            &config.update_repo,
                            &config.update_trusted_keys,
                            &selected.version,
                            tag,
                            selected.channel,
                            raw_sums,
                            None,
                        )
                    }
                    Err(GitHubError::TooLarge { .. }) => SignatureVerificationOutcome {
                        status: UpdateSignatureStatus::Invalid,
                        key_id: None,
                        detail: Some(format!(
                            "{MINISIG_ASSET} exceeds maximum size of {MAX_MINISIG_BYTES} bytes"
                        )),
                    },
                    Err(err) => SignatureVerificationOutcome {
                        status: UpdateSignatureStatus::Unknown,
                        key_id: None,
                        detail: Some(format!(
                            "Transient error downloading {MINISIG_ASSET}: {err}"
                        )),
                    },
                }
            } else {
                verify_sha256sums_signature(
                    config.update_signature_policy,
                    &config.update_repo,
                    &config.update_trusted_keys,
                    &selected.version,
                    tag,
                    selected.channel,
                    raw_sums,
                    None,
                )
            }
        }
        None => {
            if config.update_signature_policy == UpdateSignaturePolicy::Off {
                SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::Disabled,
                    key_id: None,
                    detail: Some(
                        "Signature verification is turned off (MCHUB_UPDATE_SIGNATURE=off)."
                            .to_string(),
                    ),
                }
            } else {
                SignatureVerificationOutcome {
                    status: UpdateSignatureStatus::Unknown,
                    key_id: None,
                    detail: Some("Could not fetch sha256sums.txt for verification.".to_string()),
                }
            }
        }
    };

    let sums_text = sums_bytes.and_then(|b| String::from_utf8(b).ok());
    let asset_sha256 = sums_text
        .as_deref()
        .and_then(|txt| parse_sha256sums(txt, asset_name).ok());

    let manifest = if selected.has_manifest {
        if let Ok(raw_manifest) = client.fetch_text_asset(tag, "release-manifest.json").await {
            let digest_ok = match sums_text
                .as_deref()
                .and_then(|txt| parse_sha256sums(txt, "release-manifest.json").ok())
            {
                Some(expected) => {
                    use sha2::{Digest, Sha256};
                    let actual = hex::encode(Sha256::digest(raw_manifest.as_bytes()));
                    version::verify_sha256_hex(&actual, &expected)
                }
                None => false,
            };
            if digest_ok {
                serde_json::from_str::<ReleaseManifest>(&raw_manifest)
                    .ok()
                    .filter(|m| {
                        asset_sha256.as_deref().is_none_or(|sha| {
                            m.validate_for(
                                tag,
                                env!("MCHUB_EFFECTIVE_TARGET_ARCH"),
                                asset_name,
                                sha,
                            )
                            .is_ok()
                        })
                    })
            } else {
                warn!(tag = %tag, "Skipping release-manifest.json whose SHA-256 did not match sha256sums.txt");
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    CachedManifest {
        manifest,
        asset_sha256,
        signature_status: sig_outcome.status,
        signature_key_id: sig_outcome.key_id,
        signature_detail: sig_outcome.detail,
        fetched_at: Instant::now(),
    }
}

fn reconcile_orphaned_operation(op: &mut UpdateOperationSummary, lock_held: bool) -> bool {
    if lock_held || !op.state.is_active() || op.state == UpdateOperationState::Requested {
        return op.state == UpdateOperationState::RecoveryRequired;
    }
    if matches!(
        op.state,
        UpdateOperationState::Swapping
            | UpdateOperationState::Starting
            | UpdateOperationState::Probing
            | UpdateOperationState::RollingBack
    ) {
        op.state = UpdateOperationState::RecoveryRequired;
        if op.error.as_deref().map(str::trim).is_none_or(str::is_empty) {
            op.error = Some(ORPHAN_CUTOVER_ERROR.to_string());
        }
        true
    } else {
        op.state = UpdateOperationState::Failed;
        if op.error.as_deref().map(str::trim).is_none_or(str::is_empty) {
            op.error = Some(ORPHAN_PRE_SWAP_ERROR.to_string());
        }
        false
    }
}

pub fn detect_update_mode(config: &Config) -> UpdateMode {
    if config.demo_mode {
        return UpdateMode::Demo;
    }
    if let Some(explicit) = config.update_mode_override {
        return explicit;
    }
    if Path::new("/.dockerenv").exists()
        || Path::new("/run/.containerenv").exists()
        || std::env::var_os("KUBERNETES_SERVICE_HOST").is_some()
    {
        return UpdateMode::Container;
    }
    if std::env::var_os("INVOCATION_ID").is_some()
        && check_layout_ok(
            &config.update_root_dir,
            &config.data_dir,
            &config.update_state_dir,
            &config.update_service_name,
        )
        .is_ok()
    {
        return UpdateMode::Systemd;
    }
    UpdateMode::Notify
}

fn compute_capabilities(
    mode: UpdateMode,
    layout_check: &Result<(), (String, String)>,
    has_previous: bool,
    recovery_required: bool,
    container_hook_configured: bool,
    repo: &str,
    channel: UpdateChannel,
) -> (UpdateCapabilities, Option<UpdateDisabledReason>) {
    match mode {
        UpdateMode::Demo => (
            UpdateCapabilities::default(),
            Some(UpdateDisabledReason {
                code: "demo_mode".to_string(),
                message:
                    "Updater checks, channel changes, and host upgrades are disabled in demo mode."
                        .to_string(),
            }),
        ),
        UpdateMode::Off => (
            UpdateCapabilities::default(),
            Some(UpdateDisabledReason {
                code: "disabled_by_config".to_string(),
                message: "Internal updater is disabled (MCHUB_UPDATE_MODE=off).".to_string(),
            }),
        ),
        UpdateMode::Managed => (
            UpdateCapabilities {
                can_check: true,
                can_change_channel: false,
                can_apply: false,
                can_rollback: false,
            },
            Some(UpdateDisabledReason {
                code: "managed_by_marketplace".to_string(),
                message: "This McHub installation is managed externally by AetherFlow Marketplace."
                    .to_string(),
            }),
        ),
        UpdateMode::Container => {
            if container_hook_configured {
                (
                    UpdateCapabilities {
                        can_check: true,
                        can_change_channel: true,
                        can_apply: true,
                        can_rollback: false,
                    },
                    None,
                )
            } else {
                let tag_hint = match channel {
                    UpdateChannel::Stable => "latest",
                    UpdateChannel::Nightly => "nightly",
                };
                (
                    UpdateCapabilities {
                        can_check: true,
                        can_change_channel: true,
                        can_apply: false,
                        can_rollback: false,
                    },
                    Some(UpdateDisabledReason {
                        code: "immutable_container".to_string(),
                        message: format!(
                            "Container deployments update by pulling {} and recreating the container.",
                            docker_pull_command(repo, tag_hint)
                        ),
                    }),
                )
            }
        }
        UpdateMode::Notify => {
            let msg = if cfg!(debug_assertions) {
                "Running a local development build. Release checks work, but in-place updates require a systemd release-slot install."
            } else {
                "No systemd updater unit detected. Release checks are active; apply updates manually or adopt this install into systemd release slots."
            };
            (
                UpdateCapabilities {
                    can_check: true,
                    can_change_channel: true,
                    can_apply: false,
                    can_rollback: false,
                },
                Some(UpdateDisabledReason {
                    code: if cfg!(debug_assertions) {
                        "development".to_string()
                    } else {
                        "no_supervisor".to_string()
                    },
                    message: msg.to_string(),
                }),
            )
        }
        UpdateMode::Systemd => match layout_check {
            Ok(()) => (
                UpdateCapabilities {
                    can_check: true,
                    can_change_channel: true,
                    can_apply: !recovery_required,
                    can_rollback: has_previous,
                },
                if recovery_required {
                    Some(UpdateDisabledReason {
                        code: "recovery_required".to_string(),
                        message: "A previous update interrupted during cutover. Run rollback before starting another update."
                            .to_string(),
                    })
                } else {
                    None
                },
            ),
            Err((code, message)) => (
                UpdateCapabilities {
                    can_check: true,
                    can_change_channel: true,
                    can_apply: false,
                    can_rollback: false,
                },
                Some(UpdateDisabledReason {
                    code: code.clone(),
                    message: message.clone(),
                }),
            ),
        },
    }
}

pub fn read_saved_channel(db: &crate::db::Db, _config: &Config) -> UpdateChannel {
    if let Ok(Some(raw)) = db.get_app_setting(UPDATE_CHANNEL_SETTING_KEY) {
        if let Some(parsed) = UpdateChannel::parse(&raw) {
            return parsed;
        }
    }
    if env!("MCHUB_EFFECTIVE_BUILD_CHANNEL") == "nightly" {
        UpdateChannel::Nightly
    } else {
        UpdateChannel::Stable
    }
}

/// Idempotently reconciles terminal receipts written by the privileged release manager
/// into `admin_audit_log` and enqueues an admin webhook alert on non-success outcomes.
pub async fn reconcile_receipts_on_startup(state: Arc<AppState>) {
    if matches!(
        detect_update_mode(&state.config),
        UpdateMode::Demo | UpdateMode::Off
    ) {
        return;
    }
    let state_dir = state.config.update_state_dir.clone();
    let db = state.db.clone();
    let running_version = current_build_info(None).version;
    let alerts_to_send = tokio::task::spawn_blocking(move || {
        let mut alerts = Vec::new();
        if let Some(op) = reconcile_container_hook_with_version(&db, &running_version, Utc::now()) {
            if matches!(
                op.state,
                UpdateOperationState::Failed | UpdateOperationState::RecoveryRequired
            ) {
                let target = op.to_version.as_deref().unwrap_or("target");
                let mut summary = format!(
                    "Container update ({} -> {}): {}",
                    op.from_version,
                    target,
                    op.state.label()
                );
                if let Some(ref err) = op.error {
                    summary.push_str(" — ");
                    summary.push_str(err);
                }
                alerts.push((op.id, op.state.label().to_string(), summary));
            }
        }
        let receipts = read_recent_receipts(&state_dir, 5);
        for op in receipts {
            if !op.state.is_terminal() {
                continue;
            }
            let action = match op.state {
                UpdateOperationState::Succeeded => "update_succeeded",
                UpdateOperationState::RolledBack => "update_rolled_back",
                UpdateOperationState::RecoveryRequired => "update_recovery_required",
                UpdateOperationState::Failed
                | UpdateOperationState::FailedPreflight
                | UpdateOperationState::Rejected => "update_failed",
                _ => continue,
            };
            if db.audit_exists(action, "update", &op.id).unwrap_or(true) {
                continue;
            }
            let target = op.to_version.as_deref().unwrap_or("previous");
            let mut summary = format!(
                "{} ({} -> {}): {}",
                op.action.label(),
                op.from_version,
                target,
                op.state.label()
            );
            if let Some(ref err) = op.error {
                summary.push_str(" — ");
                summary.push_str(err);
            }
            let meta = serde_json::json!({
                "operation_id": op.id,
                "action": op.action.as_str(),
                "state": op.state.as_str(),
                "from_version": op.from_version,
                "to_version": op.to_version,
                "exit_code": op.exit_code,
            });
            if let Err(err) = db.record_audit(None, action, "update", &op.id, &summary, Some(&meta))
            {
                warn!(error = %err, op_id = %op.id, "Failed to reconcile updater audit entry");
                continue;
            }
            if matches!(
                op.state,
                UpdateOperationState::RolledBack
                    | UpdateOperationState::Failed
                    | UpdateOperationState::RecoveryRequired
            ) {
                alerts.push((op.id, op.state.label().to_string(), summary));
            }
        }
        alerts
    })
    .await
    .unwrap_or_default();

    for (operation_id, state_label, summary) in alerts_to_send {
        crate::webhooks::enqueue_and_dispatch(
            Arc::clone(&state),
            crate::webhooks::AlertEvent::SystemUpdate {
                operation_id,
                state_label,
                summary,
            },
        )
        .await;
    }
}

/// Spawns the periodic background GitHub release check loop with deterministic jitter.
pub async fn run_background_checker(state: Arc<AppState>, mut shutdown_rx: watch::Receiver<bool>) {
    let mode = detect_update_mode(&state.config);
    if matches!(mode, UpdateMode::Demo | UpdateMode::Off) {
        let _ = shutdown_rx.changed().await;
        return;
    }

    // Short startup delay with tiny jitter (25..85s) so boot stays snappy.
    let jitter_secs = 25 + (uuid::Uuid::new_v4().as_bytes()[0] as u64 % 60);
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_secs(jitter_secs)) => {}
        _ = shutdown_rx.changed() => return,
    }

    let interval_secs = state
        .config
        .update_check_interval_hours
        .saturating_mul(3600)
        .max(3600);

    loop {
        let db = state.db.clone();
        let cfg = state.config.clone();
        let channel = tokio::task::spawn_blocking(move || read_saved_channel(&db, &cfg))
            .await
            .unwrap_or(UpdateChannel::Stable);
        let in_auto_window = state.config.update_auto_window.is_some_and(|window| {
            let now = Utc::now();
            window.contains_utc_time(now.hour(), now.minute())
        });
        tokio::select! {
            _ = state
                .updater
                .refresh_channel_cache(&state.config, channel, in_auto_window, false) => {}
            _ = shutdown_rx.changed() => break,
        }

        if *shutdown_rx.borrow() {
            break;
        }
        if let Some(window) = state.config.update_auto_window {
            let now = Utc::now();
            if window.contains_utc_time(now.hour(), now.minute()) {
                maybe_queue_scheduled_upgrade(&state, channel).await;
            }
        }

        let jitter_bytes = *uuid::Uuid::new_v4().as_bytes();
        let jitter_seed = u64::from_le_bytes([
            jitter_bytes[0],
            jitter_bytes[1],
            jitter_bytes[2],
            jitter_bytes[3],
            jitter_bytes[4],
            jitter_bytes[5],
            jitter_bytes[6],
            jitter_bytes[7],
        ]);
        let sleep_dur = match state.config.update_auto_window {
            Some(window) => {
                duration_until_window_wake(window, Utc::now(), interval_secs, jitter_seed)
            }
            None => Duration::from_secs(interval_secs + (jitter_seed % 300)),
        };
        tokio::select! {
            _ = tokio::time::sleep(sleep_dur) => {}
            _ = shutdown_rx.changed() => break,
        }
    }
}

async fn maybe_queue_scheduled_upgrade(state: &AppState, channel: UpdateChannel) {
    let Some(window) = state.config.update_auto_window else {
        return;
    };
    if detect_update_mode(&state.config) != UpdateMode::Systemd {
        return;
    }
    let Ok(_action_guard) = state.updater.action_lock.try_lock() else {
        debug!(
            channel = channel.as_str(),
            "Skipping scheduled auto-apply because another update action is holding the lock"
        );
        return;
    };

    let current = current_build_info(None);
    let Some(current_parsed) = parse_version_lenient(&current.version) else {
        warn!(
            version = %current.version,
            "Skipping scheduled auto-apply because current build version could not be parsed"
        );
        return;
    };

    let (selected, manifest, signature_status) = {
        let cache = state.updater.cache.read().await;
        let Some(entry) = cache.channels.get(&channel).filter(|e| e.ok) else {
            return;
        };
        let selection = select_release_for_channel(
            &entry.releases,
            channel,
            &current.arch,
            &state.config.update_allowed_authors,
        );
        let Some(selected) = selection.candidate else {
            return;
        };
        let cached = cache.manifests.get(&selected.release.tag_name);
        let manifest = cached.and_then(|c| c.manifest.clone());
        let sig_status = cached
            .map(|c| c.signature_status)
            .unwrap_or(UpdateSignatureStatus::Unknown);
        (selected, manifest, sig_status)
    };

    if signature_status.blocks_apply()
        || (state.config.update_signature_policy != UpdateSignaturePolicy::Off
            && signature_status == UpdateSignatureStatus::Unknown)
    {
        info!(
            channel = channel.as_str(),
            tag = %selected.release.tag_name,
            signature_status = signature_status.as_str(),
            "Skipping scheduled auto-apply because release signature check did not pass"
        );
        return;
    }

    if channel == UpdateChannel::Stable && selected.channel != UpdateChannel::Stable {
        debug!(
            expected_channel = channel.as_str(),
            candidate_channel = selected.channel.as_str(),
            tag = %selected.release.tag_name,
            "Skipping scheduled auto-apply due to channel mismatch"
        );
        return;
    }
    if selected.version.cmp(&current_parsed) != Ordering::Greater {
        return;
    }

    let target_tag = selected.release.tag_name;
    let selected_channel = selected.channel;
    let Some(manifest) = manifest.filter(|m| m.tag == target_tag && m.channel == selected_channel)
    else {
        debug!(
            channel = channel.as_str(),
            tag = %target_tag,
            "Skipping scheduled auto-apply because verified release manifest is unavailable"
        );
        return;
    };
    if manifest.updater_protocol < UPDATER_PROTOCOL_VERSION {
        info!(
            channel = channel.as_str(),
            tag = %target_tag,
            updater_protocol = manifest.updater_protocol,
            required_protocol = UPDATER_PROTOCOL_VERSION,
            "Skipping scheduled auto-apply due to unsupported updater_protocol"
        );
        return;
    }

    let cfg = state.config.clone();
    let db = state.db.clone();
    let from_version = current.version;
    let tag_for_task = target_tag.clone();
    let candidate_schema = manifest.db_schema_version;
    let candidate_min_reader = manifest.db_min_reader_version;

    let result = tokio::task::spawn_blocking(move || -> ApiResult<Option<String>> {
        if read_saved_channel(&db, &cfg) != channel {
            debug!(
                channel = channel.as_str(),
                tag = %tag_for_task,
                "Skipping scheduled auto-apply because saved update channel changed"
            );
            return Ok(None);
        }

        let live_schema = db.schema_version()?;
        let live_min_reader = db.schema_min_reader_version().unwrap_or(live_schema);
        let effective_reader_floor = live_schema.min(crate::db::LATEST_SCHEMA_VERSION);
        let schema_change =
            classify_schema_change(live_schema, live_min_reader, Some(candidate_schema), false);
        let schema_allowed = match schema_change {
            UpdateSchemaChange::None => true,
            UpdateSchemaChange::Upgrade => candidate_min_reader <= effective_reader_floor,
            UpdateSchemaChange::CompatibleDowngrade
            | UpdateSchemaChange::IncompatibleDowngrade
            | UpdateSchemaChange::Unknown => false,
        };
        if !schema_allowed {
            info!(
                channel = channel.as_str(),
                tag = %tag_for_task,
                schema_change = schema_change.as_str(),
                live_schema,
                candidate_schema,
                candidate_min_reader,
                "Skipping scheduled auto-apply due to non-additive or incompatible database schema change"
            );
            return Ok(None);
        }

        if check_layout_ok(
            &cfg.update_root_dir,
            &cfg.data_dir,
            &cfg.update_state_dir,
            &cfg.update_service_name,
        )
        .is_err()
        {
            debug!(
                channel = channel.as_str(),
                tag = %tag_for_task,
                "Skipping scheduled auto-apply because systemd release-slot layout check failed"
            );
            return Ok(None);
        }

        let journal = read_recovery_journal(&cfg.update_state_dir);
        if is_recovery_required(journal.as_ref()) {
            debug!(
                channel = channel.as_str(),
                tag = %tag_for_task,
                "Skipping scheduled auto-apply because recovery is required"
            );
            return Ok(None);
        }
        if is_manager_lock_held(&cfg.update_state_dir) {
            debug!(
                channel = channel.as_str(),
                tag = %tag_for_task,
                "Skipping scheduled auto-apply because update manager lock is held"
            );
            return Ok(None);
        }
        if read_pending_request_as_operation(&cfg.data_dir).is_some() {
            debug!(
                channel = channel.as_str(),
                tag = %tag_for_task,
                "Skipping scheduled auto-apply because an update request is already pending"
            );
            return Ok(None);
        }
        if let Some(failed_receipt) = read_recent_receipts(&cfg.update_state_dir, RECENT_RECEIPTS_LIMIT)
            .into_iter()
            .find(|r| {
                let target_version = tag_for_task.trim_start_matches('v');
                let failed_apply = r.action == UpdateOperationAction::Apply
                    && r.to_version
                        .as_deref()
                        .map(|v| v.trim_start_matches('v'))
                        == Some(target_version)
                    && matches!(
                        r.state,
                        UpdateOperationState::RolledBack
                            | UpdateOperationState::Failed
                            | UpdateOperationState::FailedPreflight
                    );
                // An operator-initiated rollback away from this tag is an explicit rejection of it.
                let rolled_back_from_target = r.action == UpdateOperationAction::Rollback
                    && r.state == UpdateOperationState::Succeeded
                    && r.from_version.trim_start_matches('v') == target_version;
                failed_apply || rolled_back_from_target
            })
        {
            info!(
                channel = channel.as_str(),
                tag = %tag_for_task,
                prior_operation_id = %failed_receipt.id,
                prior_state = failed_receipt.state.as_str(),
                "Skipping scheduled auto-apply because target tag previously failed; waiting for a newer release or manual apply"
            );
            let window_str = window.to_string();
            let summary = format!(
                "Skipped scheduled auto-apply for {tag_for_task} after prior {} outcome",
                failed_receipt.state.as_str()
            );
            let meta = serde_json::json!({
                "window": window_str,
                "channel": channel.as_str(),
                "target_tag": tag_for_task,
                "prior_operation_id": failed_receipt.id,
                "prior_state": failed_receipt.state.as_str(),
            });
            let _ = db.record_audit(
                None,
                "update_auto_apply_skipped",
                "update",
                &failed_receipt.id,
                &summary,
                Some(&meta),
            );
            return Ok(None);
        }

        let operation_id = uuid::Uuid::new_v4().to_string();
        let req_file = UpdateRequestFile {
            operation_id: operation_id.clone(),
            action: UpdateOperationAction::Apply,
            channel: Some(channel),
            target_tag: Some(tag_for_task.clone()),
            expected_current_version: from_version.clone(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            restore_snapshot: false,
            requested_by: Some("auto-updater".to_string()),
            requested_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        };
        let req_bytes = serde_json::to_vec_pretty(&req_file)?;
        let updater_dir = cfg.updater_dir();
        match write_request_file_exclusive(&updater_dir, &req_bytes) {
            Ok(()) => {}
            Err(ApiError::Conflict(_)) => {
                debug!(
                    channel = channel.as_str(),
                    tag = %tag_for_task,
                    "Skipping scheduled auto-apply because an update request is already queued"
                );
                return Ok(None);
            }
            Err(err) => return Err(err),
        }

        let window_str = window.to_string();
        let summary = format!(
            "Queued scheduled system update from v{from_version} to {tag_for_task} (UTC window {window_str})"
        );
        let meta = serde_json::json!({
            "window": window_str,
            "channel": channel.as_str(),
            "from_version": from_version,
            "target_tag": tag_for_task,
            "operation_id": operation_id,
        });
        if let Err(err) = db.record_audit(
            None,
            "update_auto_apply_queued",
            "update",
            &operation_id,
            &summary,
            Some(&meta),
        ) {
            warn!(
                error = %err,
                operation_id = %operation_id,
                "Failed to record scheduled auto-apply audit entry"
            );
        }
        Ok(Some(operation_id))
    })
    .await;

    match result {
        Ok(Ok(Some(operation_id))) => {
            info!(
                operation_id = %operation_id,
                channel = channel.as_str(),
                target = %target_tag,
                window = %window,
                "Queued scheduled system update request"
            );
        }
        Ok(Ok(None)) => {}
        Ok(Err(err)) => {
            warn!(
                error = %err,
                channel = channel.as_str(),
                target = %target_tag,
                "Failed to queue scheduled system update request"
            );
        }
        Err(err) => {
            warn!(
                error = %err,
                channel = channel.as_str(),
                target = %target_tag,
                "Scheduled system update task failed"
            );
        }
    }
}

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(get_update_status))
        .route("/readiness", get(get_update_readiness))
        .route("/check", post(trigger_update_check))
        .route("/channel", put(set_update_channel))
        .route("/apply", post(apply_update))
        .route("/rollback", post(rollback_update))
        .route("/operations/{id}", get(get_operation_receipt))
        .route("/operations/{id}/log", get(get_operation_log))
}

fn no_store_json<T: serde::Serialize>(status: StatusCode, value: T) -> Response {
    let mut resp = (status, Json(value)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

async fn require_admin_fresh(state: &AppState, auth: &mut AuthUser) -> ApiResult<()> {
    jellyfin::revalidate_session(state, auth, true).await?;
    if !auth.session.user.is_admin {
        return Err(ApiError::Forbidden("Admin privileges required".into()));
    }
    Ok(())
}

async fn verify_step_up_password(
    state: &AppState,
    headers: &HeaderMap,
    remote: Option<SocketAddr>,
    auth: &AuthUser,
    password: Option<&str>,
) -> ApiResult<()> {
    if !state.config.update_require_password {
        return Ok(());
    }
    let Some(pw) = password.filter(|pw| !pw.is_empty()) else {
        return Err(ApiError::with_code(
            StatusCode::BAD_REQUEST,
            "step_up_required",
            "Password confirmation is required to perform this update action.",
        ));
    };
    if pw.len() > 512 {
        return Err(ApiError::with_code(
            StatusCode::BAD_REQUEST,
            "step_up_invalid",
            "Password confirmation exceeds the 512-byte limit.",
        ));
    }
    let ip_key = auth::client_ip_key(&state.config, headers, remote);
    if let Err(retry_secs) = state
        .update_password_limiter
        .check_and_record(&ip_key, &auth.session.user.username)
    {
        return Err(ApiError::TooManyRequests(format!(
            "Too many password verification attempts. Please wait {retry_secs}s and try again."
        )));
    }
    let verified = match jellyfin::authenticate(state, &auth.session.user.username, pw).await {
        Ok(v) => v,
        Err(ApiError::Unauthorized(_)) => {
            return Err(ApiError::with_code(
                StatusCode::UNAUTHORIZED,
                "step_up_failed",
                "Incorrect password. Check your media account password and try again.",
            ));
        }
        Err(ApiError::BadGateway(_) | ApiError::ServiceUnavailable(_)) => {
            return Err(ApiError::with_code(
                StatusCode::CONFLICT,
                "step_up_unavailable",
                "Couldn't verify your password with the media server. Try again shortly.",
            ));
        }
        Err(other) => return Err(other),
    };
    // Best-effort logout of the temporary verification token we just minted.
    jellyfin::notify_logout(state, &verified.access_token, &verified.device_id).await;
    if verified.user_id != auth.session.user.id {
        return Err(ApiError::Forbidden(
            "Verified credentials do not match the signed-in account.".into(),
        ));
    }
    Ok(())
}

async fn get_update_status(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    if matches!(
        detect_update_mode(&state.config),
        UpdateMode::Systemd | UpdateMode::Container
    ) {
        reconcile_receipts_on_startup(Arc::clone(&state)).await;
    }
    let status = state.updater.build_status(&state).await?;
    Ok(no_store_json(StatusCode::OK, status))
}

fn format_free_space(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1} GB", bytes as f64 / GIB)
    } else {
        format!("{} MB", (bytes as f64 / MIB).round() as u64)
    }
}

async fn get_update_readiness(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    let mode = detect_update_mode(&state.config);
    let cfg = state.config.clone();
    let db = state.db.clone();

    let (saved_channel, disk_check, deploy_check) = tokio::task::spawn_blocking(move || {
        let saved_channel = read_saved_channel(&db, &cfg);

        // 1. Disk space check on data dir and (in systemd mode) releases dir.
        let disk_target = if mode == UpdateMode::Systemd {
            let releases_dir = cfg.update_root_dir.join("releases");
            if releases_dir.is_dir() {
                releases_dir
            } else if cfg.update_root_dir.is_dir() {
                cfg.update_root_dir.clone()
            } else {
                cfg.data_dir.clone()
            }
        } else {
            cfg.data_dir.clone()
        };
        let disk_check = match available_bytes_df(&disk_target) {
            Ok(avail) if avail >= READINESS_DISK_PASS_BYTES => UpdateReadinessCheck {
                id: "disk_space".to_string(),
                title: "Storage space".to_string(),
                status: UpdateReadinessStatus::Pass,
                summary: format!(
                    "Plenty of free space available ({} free) for update staging and database backups.",
                    format_free_space(avail)
                ),
                detail: Some(disk_target.display().to_string()),
            },
            Ok(avail) if avail >= READINESS_DISK_WARN_BYTES => UpdateReadinessCheck {
                id: "disk_space".to_string(),
                title: "Storage space".to_string(),
                status: UpdateReadinessStatus::Warn,
                summary: format!(
                    "Disk space is getting low ({} free). Free up storage before applying an update.",
                    format_free_space(avail)
                ),
                detail: Some(disk_target.display().to_string()),
            },
            Ok(avail) => UpdateReadinessCheck {
                id: "disk_space".to_string(),
                title: "Storage space".to_string(),
                status: UpdateReadinessStatus::Fail,
                summary: format!(
                    "Not enough free space ({} free; at least 128 MB is recommended for safe updates and backups).",
                    format_free_space(avail)
                ),
                detail: Some(disk_target.display().to_string()),
            },
            Err(err) => UpdateReadinessCheck {
                id: "disk_space".to_string(),
                title: "Storage space".to_string(),
                status: UpdateReadinessStatus::Warn,
                summary: "Could not measure free disk space on the host storage volume.".to_string(),
                detail: Some(format!("{}: {err}", disk_target.display())),
            },
        };

        // 2. Release layout / container hook readiness check.
        let deploy_check = match mode {
            UpdateMode::Systemd => {
                let journal = read_recovery_journal(&cfg.update_state_dir);
                let recovery = is_recovery_required(journal.as_ref());
                if recovery {
                    UpdateReadinessCheck {
                        id: "deployment".to_string(),
                        title: "Release layout & service".to_string(),
                        status: UpdateReadinessStatus::Fail,
                        summary: "A previous update interrupted during cutover. Run Rollback before starting another update.".to_string(),
                        detail: journal.map(|j| format!("Interrupted operation {}", j.operation_id)),
                    }
                } else {
                    match check_layout_ok(
                        &cfg.update_root_dir,
                        &cfg.data_dir,
                        &cfg.update_state_dir,
                        &cfg.update_service_name,
                    ) {
                        Ok(()) => UpdateReadinessCheck {
                            id: "deployment".to_string(),
                            title: "Release layout & service".to_string(),
                            status: UpdateReadinessStatus::Pass,
                            summary: "Systemd release slots and privileged updater agent are ready for one-click updates and rollbacks.".to_string(),
                            detail: Some(format!("Service: {}", cfg.update_service_name)),
                        },
                        Err((code, msg)) => UpdateReadinessCheck {
                            id: "deployment".to_string(),
                            title: "Release layout & service".to_string(),
                            status: UpdateReadinessStatus::Fail,
                            summary: msg,
                            detail: Some(format!("Code: {code}")),
                        },
                    }
                }
            }
            UpdateMode::Container => match &cfg.update_container_hook {
                Some(hook) => UpdateReadinessCheck {
                    id: "deployment".to_string(),
                    title: "Container update hook".to_string(),
                    status: UpdateReadinessStatus::Pass,
                    summary: format!(
                        "One-click container updates are connected via {} ({}).",
                        hook.kind().label(),
                        hook.target_host()
                    ),
                    detail: Some(if hook.token_configured() {
                        format!("Target {} · Auth token configured", hook.target_host())
                    } else {
                        format!("Target {} · No auth token configured", hook.target_host())
                    }),
                },
                None => UpdateReadinessCheck {
                    id: "deployment".to_string(),
                    title: "Container update hook".to_string(),
                    status: UpdateReadinessStatus::Warn,
                    summary: "Running in a container without an update hook. Pull new Docker images manually or configure MCHUB_UPDATE_CONTAINER_HOOK_URL.".to_string(),
                    detail: None,
                },
            },
            UpdateMode::Managed => UpdateReadinessCheck {
                id: "deployment".to_string(),
                title: "Managed deployment".to_string(),
                status: UpdateReadinessStatus::Pass,
                summary: "Updates for this installation are handled automatically by AetherFlow Marketplace.".to_string(),
                detail: None,
            },
            UpdateMode::Notify => UpdateReadinessCheck {
                id: "deployment".to_string(),
                title: "Update mode".to_string(),
                status: UpdateReadinessStatus::Warn,
                summary: "Notify-only mode checks for new releases, but updates must be installed manually on this host.".to_string(),
                detail: None,
            },
            UpdateMode::Off => UpdateReadinessCheck {
                id: "deployment".to_string(),
                title: "Update mode".to_string(),
                status: UpdateReadinessStatus::Warn,
                summary: "The internal updater is turned off (MCHUB_UPDATE_MODE=off).".to_string(),
                detail: None,
            },
            UpdateMode::Demo => UpdateReadinessCheck {
                id: "deployment".to_string(),
                title: "Update mode".to_string(),
                status: UpdateReadinessStatus::Warn,
                summary: "Update checks and upgrades are disabled in demo mode.".to_string(),
                detail: None,
            },
        };

        (saved_channel, disk_check, deploy_check)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Readiness check task failed: {e}")))?;

    // 3. Signing key & policy check.
    let signing_check = match state.config.update_signature_policy {
        UpdateSignaturePolicy::Off => UpdateReadinessCheck {
            id: "signing".to_string(),
            title: "Release signature verification".to_string(),
            status: UpdateReadinessStatus::Warn,
            summary: "Minisign signature checks are turned off (MCHUB_UPDATE_SIGNATURE=off). Downloads will only check SHA-256 hashes.".to_string(),
            detail: Some("Policy: off".to_string()),
        },
        policy => match resolve_trusted_keys(
            &state.config.update_repo,
            &state.config.update_trusted_keys,
        ) {
            Ok(keys) if !keys.is_empty() => {
                let ids: Vec<&str> = keys.iter().map(|k| k.key_id.as_str()).collect();
                let mut summary = match policy {
                    UpdateSignaturePolicy::Required => format!(
                        "Every update must pass cryptographic Minisign verification against {} trusted key(s).",
                        keys.len()
                    ),
                    UpdateSignaturePolicy::Auto => format!(
                        "Releases from v0.1.9 onward are verified with Minisign ({} trusted key(s)); legacy v0.1.8 releases remain checksum-verified.",
                        keys.len()
                    ),
                    UpdateSignaturePolicy::Off => unreachable!(),
                };
                if mode == UpdateMode::Container {
                    summary.push_str(
                        " In container mode this verifies GitHub release checksum metadata; your container orchestrator pulls the image tag directly.",
                    );
                }
                UpdateReadinessCheck {
                    id: "signing".to_string(),
                    title: "Release signature verification".to_string(),
                    status: UpdateReadinessStatus::Pass,
                    summary,
                    detail: Some(format!("Policy: {} · Key ID(s): {}", policy.as_str(), ids.join(", "))),
                }
            }
            Ok(_) => {
                let (status, summary) = if policy == UpdateSignaturePolicy::Required {
                    (
                        UpdateReadinessStatus::Fail,
                        format!(
                            "Signatures are required, but no trusted Minisign keys are configured for custom repository '{}'.",
                            state.config.update_repo
                        ),
                    )
                } else {
                    (
                        UpdateReadinessStatus::Warn,
                        format!(
                            "Custom repository '{}' has no MCHUB_UPDATE_TRUSTED_KEYS configured. Releases will only be checked with SHA-256 hashes.",
                            state.config.update_repo
                        ),
                    )
                };
                UpdateReadinessCheck {
                    id: "signing".to_string(),
                    title: "Release signature verification".to_string(),
                    status,
                    summary,
                    detail: Some(format!("Policy: {} · Repo: {}", policy.as_str(), state.config.update_repo)),
                }
            }
            Err(err) => UpdateReadinessCheck {
                id: "signing".to_string(),
                title: "Release signature verification".to_string(),
                status: UpdateReadinessStatus::Fail,
                summary: "Configured Minisign public keys could not be parsed.".to_string(),
                detail: Some(err),
            },
        },
    };

    // 4. GitHub API reachability check (reuses fresh TTL cache, or performs one bounded check if uncached).
    let github_check = if matches!(mode, UpdateMode::Demo | UpdateMode::Off) {
        UpdateReadinessCheck {
            id: "github_api".to_string(),
            title: "GitHub release server".to_string(),
            status: UpdateReadinessStatus::Warn,
            summary: "Outbound GitHub release checks are disabled in the current mode.".to_string(),
            detail: Some(format!("Repository: {}", state.config.update_repo)),
        }
    } else {
        let timed_out = tokio::time::timeout(
            Duration::from_secs(8),
            state
                .updater
                .refresh_channel_cache(&state.config, saved_channel, false, false),
        )
        .await
        .is_err();
        if timed_out {
            UpdateReadinessCheck {
                id: "github_api".to_string(),
                title: "GitHub release server".to_string(),
                status: UpdateReadinessStatus::Warn,
                summary: "GitHub reachability check timed out after 8 seconds.".to_string(),
                detail: Some(format!("Repository: {}", state.config.update_repo)),
            }
        } else {
            let cached = state
                .updater
                .cache
                .read()
                .await
                .channels
                .get(&saved_channel)
                .cloned();
            match cached {
                Some(entry) if entry.ok => UpdateReadinessCheck {
                    id: "github_api".to_string(),
                    title: "GitHub release server".to_string(),
                    status: UpdateReadinessStatus::Pass,
                    summary: format!(
                        "Connected to {} ({} channel) and retrieved release metadata.",
                        state.config.update_repo,
                        saved_channel.label()
                    ),
                    detail: Some(format!(
                        "Last checked {}",
                        entry.checked_at.to_rfc3339_opts(SecondsFormat::Secs, true)
                    )),
                },
                Some(entry) if entry.rate_limited_until.is_some() => UpdateReadinessCheck {
                    id: "github_api".to_string(),
                    title: "GitHub release server".to_string(),
                    status: UpdateReadinessStatus::Warn,
                    summary: "GitHub API rate limit reached. Add MCHUB_UPDATE_GITHUB_TOKEN or wait for the rate limit window to reset.".to_string(),
                    detail: entry.error,
                },
                Some(entry) => UpdateReadinessCheck {
                    id: "github_api".to_string(),
                    title: "GitHub release server".to_string(),
                    status: UpdateReadinessStatus::Fail,
                    summary: "Could not reach the GitHub release server to check for updates.".to_string(),
                    detail: entry.error,
                },
                None => UpdateReadinessCheck {
                    id: "github_api".to_string(),
                    title: "GitHub release server".to_string(),
                    status: UpdateReadinessStatus::Warn,
                    summary: "Release server reachability has not been verified yet.".to_string(),
                    detail: Some(format!("Repository: {}", state.config.update_repo)),
                },
            }
        }
    };

    let checks = vec![disk_check, deploy_check, signing_check, github_check];
    let overall = if checks
        .iter()
        .any(|c| c.status == UpdateReadinessStatus::Fail)
    {
        UpdateReadinessStatus::Fail
    } else if checks
        .iter()
        .any(|c| c.status == UpdateReadinessStatus::Warn)
    {
        UpdateReadinessStatus::Warn
    } else {
        UpdateReadinessStatus::Pass
    };

    Ok(no_store_json(
        StatusCode::OK,
        UpdateReadinessResponse {
            mode,
            overall,
            checked_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            checks,
        },
    ))
}

async fn trigger_update_check(
    State(state): State<Arc<AppState>>,
    remote: OptionalConnectInfo,
    headers: HeaderMap,
    mut auth: AuthUser,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    if state.config.demo_mode {
        return Err(ApiError::Forbidden(
            "Update checks are disabled in demo mode".into(),
        ));
    }
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;

    let mode = detect_update_mode(&state.config);
    if mode == UpdateMode::Off {
        return Err(ApiError::Forbidden(
            "Internal updater is disabled by configuration".into(),
        ));
    }
    if state
        .update_check_limiter
        .check_and_record(&auth.session.user.id)
        .is_err()
    {
        return Err(ApiError::TooManyRequests(
            "Too many update checks; wait a minute before retrying.".into(),
        ));
    }

    let db = state.db.clone();
    let cfg = state.config.clone();
    let channel = tokio::task::spawn_blocking(move || read_saved_channel(&db, &cfg))
        .await
        .map_err(|e| ApiError::Internal(format!("Channel read task failed: {e}")))?;

    if detect_update_mode(&state.config) == UpdateMode::Container {
        reconcile_receipts_on_startup(Arc::clone(&state)).await;
    }

    state
        .updater
        .refresh_channel_cache(&state.config, channel, true, true)
        .await;
    let status = state.updater.build_status(&state).await?;
    Ok(no_store_json(StatusCode::OK, status))
}

async fn set_update_channel(
    State(state): State<Arc<AppState>>,
    remote: OptionalConnectInfo,
    headers: HeaderMap,
    mut auth: AuthUser,
    Json(body): Json<SetUpdateChannelRequest>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    if state.config.demo_mode {
        return Err(ApiError::Forbidden(
            "Release channel cannot be changed in demo mode".into(),
        ));
    }
    require_admin_fresh(&state, &mut auth).await?;

    let mode = detect_update_mode(&state.config);
    if matches!(mode, UpdateMode::Off | UpdateMode::Managed) {
        return Err(ApiError::Forbidden(
            "Release channel cannot be modified in the current deployment mode".into(),
        ));
    }

    let normalized = body.channel.as_str().to_string();
    let db = state.db.clone();
    let cfg = state.config.clone();
    let actor = auth.session.user.clone();
    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        let previous = read_saved_channel(&db, &cfg);
        db.set_app_setting(UPDATE_CHANNEL_SETTING_KEY, &normalized, Some(&actor.id))?;
        if previous != body.channel {
            let summary = format!(
                "Switched update channel from {} to {}",
                previous.as_str(),
                normalized
            );
            let meta = serde_json::json!({
                "from": previous.as_str(),
                "to": normalized,
            });
            let _ = db.record_audit(
                Some(&actor),
                "update_channel_changed",
                "update",
                &normalized,
                &summary,
                Some(&meta),
            );
        }
        Ok(())
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Channel update task failed: {e}")))??;

    let status = state.updater.build_status(&state).await?;
    Ok(no_store_json(StatusCode::OK, status))
}

async fn apply_update(
    State(state): State<Arc<AppState>>,
    remote: OptionalConnectInfo,
    headers: HeaderMap,
    mut auth: AuthUser,
    Json(body): Json<ApplyUpdateRequest>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    if state.config.demo_mode {
        return Err(ApiError::Forbidden(
            "System updates are disabled in demo mode".into(),
        ));
    }
    require_admin_fresh(&state, &mut auth).await?;

    if state
        .update_action_limiter
        .check_and_record(&auth.session.user.id)
        .is_err()
    {
        return Err(ApiError::TooManyRequests(
            "Too many update requests; wait a few minutes before retrying.".into(),
        ));
    }

    let _action_guard = state.updater.action_lock.lock().await;
    if detect_update_mode(&state.config) == UpdateMode::Container {
        reconcile_receipts_on_startup(Arc::clone(&state)).await;
    }
    let status = state.updater.build_status(&state).await?;
    if !status.capabilities.can_apply {
        let reason = status
            .disabled_reason
            .map(|r| r.message)
            .unwrap_or_else(|| "Applying updates is not supported in this deployment mode.".into());
        return Err(if status.recovery_required {
            ApiError::Conflict(reason)
        } else {
            ApiError::Forbidden(reason)
        });
    }
    verify_step_up_password(&state, &headers, remote.0, &auth, body.password.as_deref()).await?;
    let state_dir = state.config.update_state_dir.clone();
    let lock_held = tokio::task::spawn_blocking(move || is_manager_lock_held(&state_dir))
        .await
        .unwrap_or(false);
    if status
        .operation
        .as_ref()
        .is_some_and(|op| op.state.is_active())
        || lock_held
    {
        return Err(ApiError::Conflict(
            "An update operation is already in progress.".into(),
        ));
    }

    let target_tag = body.target_tag.trim().to_string();
    if parse_release_tag(&target_tag).is_none() {
        return Err(ApiError::BadRequest("Invalid release tag format.".into()));
    }
    let expected = body
        .expected_current_version
        .trim()
        .strip_prefix('v')
        .unwrap_or(body.expected_current_version.trim());
    if expected != status.current.version {
        return Err(ApiError::Conflict(format!(
            "Running version mismatch: expected {expected}, currently running {}. Refresh and retry.",
            status.current.version
        )));
    }

    let Some(ref offered) = status.available else {
        return Err(ApiError::Conflict(
            "No eligible release is currently offered. Run Check now first.".into(),
        ));
    };
    if offered.tag != target_tag {
        return Err(ApiError::Conflict(format!(
            "Requested tag {target_tag} does not match the currently offered release {}.",
            offered.tag
        )));
    }
    if offered.is_downgrade && !state.config.update_allow_ui_downgrade {
        return Err(ApiError::Forbidden(
            "Downgrades from the UI are disabled. Enable MCHUB_UPDATE_ALLOW_UI_DOWNGRADE=true or run the CLI as root."
                .into(),
        ));
    }
    if offered.signature_status.blocks_apply() {
        let msg = offered.signature_detail.clone().unwrap_or_else(|| {
            format!(
                "Release {target_tag} failed Minisign signature verification ({}).",
                offered.signature_status.label()
            )
        });
        return Err(ApiError::UnprocessableEntity(msg));
    }
    if state.config.update_signature_policy != UpdateSignaturePolicy::Off
        && offered.signature_status == UpdateSignatureStatus::Unknown
    {
        return Err(ApiError::UnprocessableEntity(format!(
            "Release {target_tag} signature status could not be verified. Run Check now and try again."
        )));
    }

    if status.mode == UpdateMode::Container {
        let Some(hook_cfg) = state.config.update_container_hook.clone() else {
            return Err(ApiError::Forbidden(
                "Container update hook is not configured.".into(),
            ));
        };
        if offered.schema_change == UpdateSchemaChange::IncompatibleDowngrade {
            return Err(ApiError::UnprocessableEntity(
                "Target release is incompatible with the live database schema.".into(),
            ));
        }

        let operation_id = uuid::Uuid::new_v4().to_string();
        let now_iso = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let pending = PendingContainerHookOp {
            id: operation_id.clone(),
            channel: status.channel,
            from_version: status.current.version.clone(),
            target_tag: target_tag.clone(),
            target_version: offered.version.clone(),
            target_host: hook_cfg.target_host().to_string(),
            kind: hook_cfg.kind(),
            signature_status: offered.signature_status,
            signature_key_id: offered.signature_key_id.clone(),
            started_at: now_iso.clone(),
            updated_at: now_iso,
        };

        let db = state.db.clone();
        let actor = auth.session.user.clone();
        let pending_for_db = pending.clone();
        tokio::task::spawn_blocking(move || -> ApiResult<()> {
            write_pending_container_hook_op(&db, Some(&pending_for_db), Some(&actor.id))?;
            upsert_container_hook_receipt(
                &db,
                pending_for_db.to_operation_summary(),
                Some(&actor.id),
            )?;
            let summary = format!(
                "Requested container update from v{} to {} via {} ({})",
                pending_for_db.from_version,
                pending_for_db.target_tag,
                pending_for_db.kind.label(),
                pending_for_db.target_host
            );
            let meta = serde_json::json!({
                "operation_id": pending_for_db.id,
                "from_version": pending_for_db.from_version,
                "target_tag": pending_for_db.target_tag,
                "kind": pending_for_db.kind.as_str(),
                "target_host": pending_for_db.target_host,
                "signature_status": pending_for_db.signature_status.as_str(),
                "signature_key_id": pending_for_db.signature_key_id,
                "image_digest_verified": false,
            });
            let _ = db.record_audit(
                Some(&actor),
                "update_container_hook_requested",
                "update",
                &pending_for_db.id,
                &summary,
                Some(&meta),
            );
            Ok(())
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Container hook state task failed: {e}")))??;

        let dispatch_req = ContainerHookDispatchRequest {
            target_tag: target_tag.clone(),
            target_version: offered.version.clone(),
            current_version: status.current.version.clone(),
            channel: status.channel,
        };
        match dispatch_container_hook(&hook_cfg, &dispatch_req).await {
            Ok(outcome) => {
                info!(
                    operation_id = %operation_id,
                    target = %target_tag,
                    kind = hook_cfg.kind().as_str(),
                    target_host = %hook_cfg.target_host(),
                    http_status = outcome.status_code,
                    "Dispatched container update hook"
                );
                return Ok(no_store_json(
                    StatusCode::ACCEPTED,
                    UpdateOperationAccepted {
                        operation_id,
                        action: UpdateOperationAction::Apply,
                        state: UpdateOperationState::Starting,
                    },
                ));
            }
            Err(err) => {
                let err_msg = err.to_string();
                let fail_now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
                let failed_receipt = UpdateOperationSummary {
                    id: pending.id.clone(),
                    action: UpdateOperationAction::Apply,
                    state: UpdateOperationState::Failed,
                    channel: Some(pending.channel),
                    from_version: pending.from_version.clone(),
                    to_version: Some(pending.target_version.clone()),
                    started_at: pending.started_at.clone(),
                    updated_at: fail_now.clone(),
                    completed_at: Some(fail_now),
                    exit_code: Some(1),
                    error: Some(err_msg.clone()),
                    snapshot_path: None,
                    snapshot_schema_version: None,
                    has_log: false,
                    signature_status: Some(pending.signature_status),
                    signature_key_id: pending.signature_key_id.clone(),
                };
                let db = state.db.clone();
                let actor = auth.session.user.clone();
                let err_for_audit = err_msg.clone();
                let target_host = hook_cfg.target_host().to_string();
                let kind_str = hook_cfg.kind().as_str();
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = write_pending_container_hook_op(&db, None, Some(&actor.id));
                    let _ =
                        upsert_container_hook_receipt(&db, failed_receipt.clone(), Some(&actor.id));
                    let summary = format!(
                        "Container update hook to {} via {} failed: {}",
                        pending.target_tag, target_host, err_for_audit
                    );
                    let meta = serde_json::json!({
                        "operation_id": pending.id,
                        "from_version": pending.from_version,
                        "target_tag": pending.target_tag,
                        "kind": kind_str,
                        "target_host": target_host,
                    });
                    let _ = db.record_audit(
                        Some(&actor),
                        "update_failed",
                        "update",
                        &pending.id,
                        &summary,
                        Some(&meta),
                    );
                })
                .await;

                return Err(match err {
                    ContainerHookError::BlockedAddress(_) => ApiError::Forbidden(err_msg),
                    ContainerHookError::InvalidConfig(_) => ApiError::UnprocessableEntity(err_msg),
                    ContainerHookError::UpstreamRejected { .. }
                    | ContainerHookError::Transport(_) => ApiError::BadGateway(err_msg),
                });
            }
        }
    }

    if status.mode != UpdateMode::Systemd {
        return Err(ApiError::Forbidden(
            "Applying updates is not supported in this deployment mode.".into(),
        ));
    }

    if offered.updater_protocol.unwrap_or(0) < UPDATER_PROTOCOL_VERSION {
        return Err(ApiError::UnprocessableEntity(format!(
            "Release {target_tag} does not declare updater_protocol >= {UPDATER_PROTOCOL_VERSION} and cannot be applied from the UI."
        )));
    }
    if offered.requires_schema_restore {
        if !body.allow_schema_restore
            || body
                .acknowledge_data_loss_since
                .as_deref()
                .map(str::trim)
                .is_none_or(str::is_empty)
        {
            return Err(ApiError::UnprocessableEntity(
                "Target release requires an older database schema; confirm schema snapshot restore and acknowledge potential data loss."
                    .into(),
            ));
        }
    } else if offered.schema_change == UpdateSchemaChange::IncompatibleDowngrade {
        return Err(ApiError::UnprocessableEntity(
            "Target release is incompatible with the live database schema.".into(),
        ));
    }

    let operation_id = uuid::Uuid::new_v4().to_string();
    let req_file = UpdateRequestFile {
        operation_id: operation_id.clone(),
        action: UpdateOperationAction::Apply,
        channel: Some(status.channel),
        target_tag: Some(target_tag.clone()),
        expected_current_version: status.current.version.clone(),
        allow_schema_restore: body.allow_schema_restore,
        acknowledge_data_loss_since: body.acknowledge_data_loss_since,
        restore_snapshot: false,
        requested_by: Some(auth.session.user.username.clone()),
        requested_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    };

    let updater_dir = state.config.updater_dir();
    let req_bytes = serde_json::to_vec_pretty(&req_file)?;
    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let from_ver = status.current.version.clone();
    let op_id_clone = operation_id.clone();
    let tag_clone = target_tag.clone();

    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        write_request_file_exclusive(&updater_dir, &req_bytes)?;
        let summary = format!("Requested system update from v{from_ver} to {tag_clone}");
        let meta = serde_json::json!({
            "operation_id": op_id_clone,
            "from_version": from_ver,
            "target_tag": tag_clone,
        });
        let _ = db.record_audit(
            Some(&actor),
            "update_requested",
            "update",
            &op_id_clone,
            &summary,
            Some(&meta),
        );
        Ok(())
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Request dispatch task failed: {e}")))??;

    info!(operation_id = %operation_id, target = %target_tag, "Queued system update request");
    Ok(no_store_json(
        StatusCode::ACCEPTED,
        UpdateOperationAccepted {
            operation_id,
            action: UpdateOperationAction::Apply,
            state: UpdateOperationState::Requested,
        },
    ))
}

async fn rollback_update(
    State(state): State<Arc<AppState>>,
    remote: OptionalConnectInfo,
    headers: HeaderMap,
    mut auth: AuthUser,
    Json(body): Json<RollbackUpdateRequest>,
) -> ApiResult<Response> {
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;
    if state.config.demo_mode {
        return Err(ApiError::Forbidden(
            "System rollbacks are disabled in demo mode".into(),
        ));
    }
    require_admin_fresh(&state, &mut auth).await?;

    if state
        .update_action_limiter
        .check_and_record(&auth.session.user.id)
        .is_err()
    {
        return Err(ApiError::TooManyRequests(
            "Too many update requests; wait a few minutes before retrying.".into(),
        ));
    }

    let _action_guard = state.updater.action_lock.lock().await;
    if detect_update_mode(&state.config) == UpdateMode::Container {
        reconcile_receipts_on_startup(Arc::clone(&state)).await;
    }
    let status = state.updater.build_status(&state).await?;
    if !status.capabilities.can_rollback {
        let reason = status
            .disabled_reason
            .map(|r| r.message)
            .unwrap_or_else(|| {
                "No previous release slot is available for rollback in this deployment mode.".into()
            });
        return Err(ApiError::Forbidden(reason));
    }
    verify_step_up_password(&state, &headers, remote.0, &auth, body.password.as_deref()).await?;
    let state_dir = state.config.update_state_dir.clone();
    let lock_held = tokio::task::spawn_blocking(move || is_manager_lock_held(&state_dir))
        .await
        .unwrap_or(false);
    if status
        .operation
        .as_ref()
        .is_some_and(|op| op.state.is_active())
        || lock_held
    {
        return Err(ApiError::Conflict(
            "An update operation is already in progress.".into(),
        ));
    }
    let expected = body
        .expected_current_version
        .trim()
        .strip_prefix('v')
        .unwrap_or(body.expected_current_version.trim());
    if expected != status.current.version {
        return Err(ApiError::Conflict(format!(
            "Running version mismatch: expected {expected}, currently running {}. Refresh and retry.",
            status.current.version
        )));
    }
    if let Some(ref prev) = status.previous {
        if prev.updater_protocol.unwrap_or(0) < UPDATER_PROTOCOL_VERSION
            && !status.recovery_required
        {
            return Err(ApiError::UnprocessableEntity(format!(
                "Previous slot {} does not support updater_protocol >= {UPDATER_PROTOCOL_VERSION}; roll back via CLI with --force.",
                prev.tag
            )));
        }
    }

    let operation_id = uuid::Uuid::new_v4().to_string();
    let target_tag = status.previous.as_ref().map(|p| p.tag.clone());
    let req_file = UpdateRequestFile {
        operation_id: operation_id.clone(),
        action: UpdateOperationAction::Rollback,
        channel: Some(status.channel),
        target_tag: target_tag.clone(),
        expected_current_version: status.current.version.clone(),
        allow_schema_restore: body.restore_snapshot,
        acknowledge_data_loss_since: None,
        restore_snapshot: body.restore_snapshot,
        requested_by: Some(auth.session.user.username.clone()),
        requested_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    };

    let updater_dir = state.config.updater_dir();
    let req_bytes = serde_json::to_vec_pretty(&req_file)?;
    let db = state.db.clone();
    let actor = auth.session.user.clone();
    let from_ver = status.current.version.clone();
    let op_id_clone = operation_id.clone();
    let tag_label = target_tag.unwrap_or_else(|| "previous".to_string());

    tokio::task::spawn_blocking(move || -> ApiResult<()> {
        write_request_file_exclusive(&updater_dir, &req_bytes)?;
        let summary = format!(
            "Requested system rollback from v{from_ver} to {tag_label}{}",
            if body.restore_snapshot {
                " (with database snapshot restore)"
            } else {
                ""
            }
        );
        let meta = serde_json::json!({
            "operation_id": op_id_clone,
            "from_version": from_ver,
            "target_tag": tag_label,
            "restore_snapshot": body.restore_snapshot,
        });
        let _ = db.record_audit(
            Some(&actor),
            "update_rollback_requested",
            "update",
            &op_id_clone,
            &summary,
            Some(&meta),
        );
        Ok(())
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Rollback dispatch task failed: {e}")))??;

    info!(operation_id = %operation_id, "Queued system rollback request");
    Ok(no_store_json(
        StatusCode::ACCEPTED,
        UpdateOperationAccepted {
            operation_id,
            action: UpdateOperationAction::Rollback,
            state: UpdateOperationState::Requested,
        },
    ))
}

async fn get_operation_receipt(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Response> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    if !is_valid_operation_id(&id) {
        return Err(ApiError::BadRequest("Invalid operation ID".into()));
    }
    let state_dir = state.config.update_state_dir.clone();
    if detect_update_mode(&state.config) == UpdateMode::Container {
        reconcile_receipts_on_startup(Arc::clone(&state)).await;
    }

    let data_dir = state.config.data_dir.clone();
    let db = state.db.clone();
    let op_id = id.clone();
    let found = tokio::task::spawn_blocking(move || {
        let mut lock_held = is_manager_lock_held(&state_dir);
        if let Some(mut receipt) = read_receipt(&state_dir, &op_id) {
            if !lock_held && receipt.state.is_active() {
                lock_held = is_manager_lock_held(&state_dir);
            }
            reconcile_orphaned_operation(&mut receipt, lock_held);
            Some(receipt)
        } else if let Some(pending) =
            read_pending_request_as_operation(&data_dir).filter(|pending| pending.id == op_id)
        {
            Some(pending)
        } else if let Some(pending_hook) =
            read_pending_container_hook_op(&db).filter(|p| p.id == op_id)
        {
            Some(pending_hook.to_operation_summary())
        } else {
            read_container_hook_receipts(&db)
                .into_iter()
                .find(|r| r.id == op_id)
        }
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Receipt lookup task failed: {e}")))?;

    match found {
        Some(receipt) => Ok(no_store_json(StatusCode::OK, receipt)),
        None => Err(ApiError::NotFound("Update operation not found".into())),
    }
}

async fn get_operation_log(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    AxumPath(id): AxumPath<String>,
) -> ApiResult<Response> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    if !is_valid_operation_id(&id) {
        return Err(ApiError::BadRequest("Invalid operation ID".into()));
    }
    let state_dir = state.config.update_state_dir.clone();
    let text = tokio::task::spawn_blocking(move || {
        read_operation_log_tail(&state_dir, &id, MAX_LOG_TAIL_BYTES)
    })
    .await
    .map_err(|e| ApiError::Internal(format!("Log lookup task failed: {e}")))?;

    match text {
        Some(body) => {
            let mut resp = (StatusCode::OK, body).into_response();
            resp.headers_mut().insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            );
            resp.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            Ok(resp)
        }
        None => Err(ApiError::NotFound("Update operation log not found".into())),
    }
}

/// Atomically writes `data_dir/updater/request.json` using `O_CREAT | O_EXCL | O_NOFOLLOW`
/// (mode `0600`) via a sibling temp file + `hard_link` so systemd `PathExists` never observes
/// a half-written request JSON and concurrent callers deterministically receive HTTP 409.
pub fn write_request_file_exclusive(updater_dir: &Path, bytes: &[u8]) -> ApiResult<()> {
    fs::create_dir_all(updater_dir)
        .map_err(|e| ApiError::Internal(format!("Failed to create updater directory: {e}")))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(updater_dir, fs::Permissions::from_mode(0o700));
    }

    let tmp_name = format!(".request.tmp.{}", uuid::Uuid::new_v4());
    let tmp_path = updater_dir.join(tmp_name);
    let final_path = updater_dir.join("request.json");

    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600).custom_flags(archive::open_nofollow_flag());
    }

    let mut file = opts
        .open(&tmp_path)
        .map_err(|e| ApiError::Internal(format!("Failed to create staged update request: {e}")))?;
    if let Err(err) = file.write_all(bytes).and_then(|()| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_path);
        return Err(ApiError::Internal(format!(
            "Failed to write update request: {err}"
        )));
    }
    drop(file);

    let link_res = fs::hard_link(&tmp_path, &final_path);
    let _ = fs::remove_file(&tmp_path);
    match link_res {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Err(ApiError::Conflict(
            "An update request is already queued.".into(),
        )),
        Err(err) => Err(ApiError::Internal(format!(
            "Failed to publish update request: {err}"
        ))),
    }
}

#[derive(Deserialize)]
struct GitHubReleaseWebhookPayload {
    action: Option<String>,
    repository: Option<GitHubWebhookRepo>,
    release: Option<GitHubWebhookRelease>,
}

#[derive(Deserialize)]
struct GitHubWebhookRepo {
    full_name: Option<String>,
}

#[derive(Deserialize)]
struct GitHubWebhookRelease {
    draft: Option<bool>,
    prerelease: Option<bool>,
}

/// Verifies a GitHub `X-Hub-Signature-256` HMAC-SHA256 webhook signature header
/// formatted as `"sha256=<64 hex chars>"` using constant-time byte comparison.
pub fn verify_github_signature_256(secret: &str, body: &[u8], header_val: &str) -> bool {
    let Some(sig_hex) = header_val.trim().strip_prefix("sha256=") else {
        return false;
    };
    if sig_hex.len() != 64 {
        return false;
    }
    let Ok(decoded) = hex::decode(sig_hex) else {
        return false;
    };
    if decoded.len() != 32 {
        return false;
    }
    let expected = crate::crypto::hmac_sha256(secret.as_bytes(), body);
    bool::from(expected.as_slice().ct_eq(decoded.as_slice()))
}

/// Handles signed inbound GitHub `release` (and `ping`) webhooks to refresh the
/// cached channel release metadata with per-IP rate limiting, delivery deduplication,
/// and coalesced background dispatch.
pub async fn github_release_webhook_handler(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    remote: OptionalConnectInfo,
    body: axum::body::Bytes,
) -> ApiResult<Response> {
    let ip = auth::client_ip_key(&state.config, &headers, remote.0);
    if let Err(retry_secs) = state.webhook_limiter.check_and_record(&ip) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many webhook requests. Wait {retry_secs}s and try again."
        )));
    }
    if let Err(retry_secs) = state.webhook_auth_fail_limiter.check_only(&ip) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many failed webhook authentication attempts. Wait {retry_secs}s and try again."
        )));
    }

    let secret = state
        .config
        .update_webhook_secret
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            ApiError::ServiceUnavailable("MCHUB_UPDATE_WEBHOOK_SECRET is not configured".into())
        })?;

    let Some(signature) = headers
        .get("x-hub-signature-256")
        .and_then(|v| v.to_str().ok())
    else {
        state.webhook_auth_fail_limiter.record(&ip);
        return Err(ApiError::Unauthorized("Invalid webhook signature".into()));
    };
    if !verify_github_signature_256(secret, &body, signature) {
        state.webhook_auth_fail_limiter.record(&ip);
        return Err(ApiError::Unauthorized("Invalid webhook signature".into()));
    }

    if let Some(delivery_id) = headers
        .get("x-github-delivery")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() <= 128)
    {
        let mut cache = state.updater.cache.write().await;
        if cache.seen_webhook_deliveries.contains(delivery_id) {
            return Ok(no_store_json(
                StatusCode::OK,
                serde_json::json!({
                    "ok": true,
                    "ignored": true,
                    "reason": "duplicate_delivery",
                }),
            ));
        }
        if cache.seen_webhook_delivery_order.len() >= MAX_SEEN_WEBHOOK_DELIVERIES {
            if let Some(oldest) = cache.seen_webhook_delivery_order.pop_front() {
                cache.seen_webhook_deliveries.remove(&oldest);
            }
        }
        cache
            .seen_webhook_deliveries
            .insert(delivery_id.to_string());
        cache
            .seen_webhook_delivery_order
            .push_back(delivery_id.to_string());
    }

    let event = headers
        .get("x-github-event")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    match event.as_str() {
        "ping" => Ok(no_store_json(
            StatusCode::OK,
            serde_json::json!({ "ok": true, "event": "ping" }),
        )),
        "release" => {
            let payload: GitHubReleaseWebhookPayload = serde_json::from_slice(&body)
                .map_err(|_| ApiError::BadRequest("Invalid webhook JSON payload".into()))?;
            let repo_matches = payload
                .repository
                .as_ref()
                .and_then(|repo| repo.full_name.as_deref())
                .map(str::trim)
                .is_some_and(|full_name| full_name.eq_ignore_ascii_case(&state.config.update_repo));
            if !repo_matches {
                return Ok(no_store_json(
                    StatusCode::OK,
                    serde_json::json!({
                        "ok": true,
                        "ignored": true,
                        "reason": "repository_mismatch",
                    }),
                ));
            }
            let action_allowed = payload
                .action
                .as_deref()
                .is_some_and(|a| matches!(a, "published" | "released" | "prereleased"));
            let is_draft = payload.release.as_ref().and_then(|rel| rel.draft) == Some(true);
            if !action_allowed || is_draft {
                return Ok(no_store_json(
                    StatusCode::OK,
                    serde_json::json!({ "ok": true, "ignored": true }),
                ));
            }
            if matches!(
                detect_update_mode(&state.config),
                UpdateMode::Demo | UpdateMode::Off
            ) {
                return Ok(no_store_json(
                    StatusCode::OK,
                    serde_json::json!({
                        "ok": true,
                        "ignored": true,
                        "reason": "updater_disabled",
                    }),
                ));
            }
            let channel = if payload.release.as_ref().and_then(|rel| rel.prerelease) == Some(true) {
                UpdateChannel::Nightly
            } else {
                UpdateChannel::Stable
            };

            let should_spawn = {
                let mut cache = state.updater.cache.write().await;
                let now_inst = Instant::now();
                let cooling_down = cache.last_webhook_check.get(&channel).is_some_and(|prev| {
                    now_inst.duration_since(*prev) < WEBHOOK_CHECK_MIN_INTERVAL
                });
                if cache.webhook_refresh_in_flight.contains(&channel) || cooling_down {
                    false
                } else {
                    cache.webhook_refresh_in_flight.insert(channel);
                    cache.last_webhook_check.insert(channel, now_inst);
                    true
                }
            };
            if should_spawn {
                let state_clone = Arc::clone(&state);
                tokio::spawn(async move {
                    // Contained, so a crash still clears `webhook_refresh_in_flight` below.
                    let refresh = state_clone.updater.refresh_channel_cache(
                        &state_clone.config,
                        channel,
                        true,
                        false,
                    );
                    contain("release webhook refresh", refresh).await;
                    state_clone
                        .updater
                        .cache
                        .write()
                        .await
                        .webhook_refresh_in_flight
                        .remove(&channel);
                });
            }
            info!(
                channel = channel.as_str(),
                dispatched = should_spawn,
                "Accepted GitHub release webhook"
            );
            Ok(no_store_json(
                StatusCode::ACCEPTED,
                serde_json::json!({
                    "ok": true,
                    "queued": should_spawn,
                    "channel": channel,
                }),
            ))
        }
        _ => Ok(no_store_json(
            StatusCode::OK,
            serde_json::json!({ "ok": true, "ignored": true }),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_utc_maintenance_window_accepts_valid_and_formats() {
        let normal = parse_utc_maintenance_window(" 02:00-04:30 ").expect("normal window");
        assert_eq!(
            normal,
            UtcMaintenanceWindow {
                start_minute: 120,
                end_minute: 270,
            }
        );
        assert_eq!(normal.to_string(), "02:00-04:30");

        let overnight = parse_utc_maintenance_window("23:00-02:00").expect("overnight window");
        assert_eq!(
            overnight,
            UtcMaintenanceWindow {
                start_minute: 23 * 60,
                end_minute: 2 * 60,
            }
        );
        assert_eq!(overnight.to_string(), "23:00-02:00");

        let boundary = parse_utc_maintenance_window("00:00-23:59").expect("boundary window");
        assert_eq!(
            boundary,
            UtcMaintenanceWindow {
                start_minute: 0,
                end_minute: 23 * 60 + 59,
            }
        );
        assert_eq!(boundary.to_string(), "00:00-23:59");
    }

    #[test]
    fn parse_utc_maintenance_window_rejects_invalid_inputs() {
        let equal_err = parse_utc_maintenance_window("03:15-03:15").unwrap_err();
        assert!(
            equal_err.contains("start and end times must differ"),
            "unexpected error: {equal_err}"
        );
        assert!(parse_utc_maintenance_window("00:00-00:00").is_err());

        for bad in [
            "",
            "02:00",
            "02:00/04:00",
            "02:00-03:00-04:00",
            "2:00-04:00",
            "02:0-04:00",
            "02:00-4:00",
            "02:00-04:0",
            "02:00 - 04:00",
            "ab:00-04:00",
            "+2:00-04:00",
            "24:00-01:00",
            "01:00-24:00",
            "01:60-02:00",
            "01:00-02:60",
            "99:99-00:00",
        ] {
            assert!(
                parse_utc_maintenance_window(bad).is_err(),
                "expected '{bad}' to be rejected"
            );
        }
    }

    #[test]
    fn utc_maintenance_window_contains_half_open_and_wrap() {
        let normal = parse_utc_maintenance_window("02:00-04:30").expect("normal");
        assert!(!normal.contains_utc_time(1, 59));
        assert!(normal.contains_utc_time(2, 0));
        assert!(normal.contains_utc_time(3, 15));
        assert!(normal.contains_utc_time(4, 29));
        assert!(!normal.contains_utc_time(4, 30));
        assert!(!normal.contains_utc_time(12, 0));

        let overnight = parse_utc_maintenance_window("23:00-02:00").expect("overnight");
        assert!(!overnight.contains_utc_time(22, 59));
        assert!(overnight.contains_utc_time(23, 0));
        assert!(overnight.contains_utc_time(23, 30));
        assert!(overnight.contains_utc_time(0, 0));
        assert!(overnight.contains_utc_time(1, 59));
        assert!(!overnight.contains_utc_time(2, 0));
        assert!(!overnight.contains_utc_time(12, 0));

        let boundary = parse_utc_maintenance_window("00:00-23:59").expect("boundary");
        assert!(boundary.contains_utc_time(0, 0));
        assert!(boundary.contains_utc_time(12, 0));
        assert!(boundary.contains_utc_time(23, 58));
        assert!(!boundary.contains_utc_time(23, 59));
        assert!(!boundary.contains_utc_time(24, 0));
        assert!(!boundary.contains_utc_time(0, 60));
    }

    #[test]
    fn utc_maintenance_window_computes_next_start_utc() {
        let win = parse_utc_maintenance_window("03:00-05:00").expect("win");
        let before = DateTime::parse_from_rfc3339("2026-12-13T01:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            win.next_window_start_utc(before)
                .to_rfc3339_opts(SecondsFormat::Secs, true),
            "2026-12-13T03:00:00Z"
        );
        let at_start = DateTime::parse_from_rfc3339("2026-12-13T03:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let summary = win.to_summary(at_start);
        assert!(summary.active_now);
        assert_eq!(summary.window, "03:00-05:00");
        assert_eq!(summary.next_start_at, "2026-12-14T03:00:00Z");
    }

    #[test]
    fn verify_github_signature_256_checks_format_case_body_and_secret() {
        let secret = "It's a Secret to Everybody";
        let body = b"Hello, World!";
        let digest = "757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";

        let lower = format!("sha256={digest}");
        let upper = format!("sha256={}", digest.to_ascii_uppercase());
        assert!(verify_github_signature_256(secret, body, &lower));
        assert!(verify_github_signature_256(
            secret,
            body,
            &format!("  {lower}  ")
        ));
        assert!(verify_github_signature_256(secret, body, &upper));

        // Wrong or missing prefix
        assert!(!verify_github_signature_256(secret, body, digest));
        assert!(!verify_github_signature_256(
            secret,
            body,
            &format!("sha1={digest}")
        ));
        assert!(!verify_github_signature_256(
            secret,
            body,
            &format!("SHA256={digest}")
        ));

        // Wrong digest lengths or non-hex
        assert!(!verify_github_signature_256(
            secret,
            body,
            &format!("sha256={}", &digest[..62])
        ));
        assert!(!verify_github_signature_256(
            secret,
            body,
            &format!("sha256={digest}00")
        ));
        assert!(!verify_github_signature_256(
            secret,
            body,
            &format!("sha256={}", "z".repeat(64))
        ));

        // Tampered payload and wrong secret
        assert!(!verify_github_signature_256(
            secret,
            b"Hello, World?",
            &lower
        ));
        assert!(!verify_github_signature_256("wrong-secret", body, &lower));
    }

    #[test]
    fn duration_until_window_wake_targets_next_window_start_and_wraps() {
        let win = parse_utc_maintenance_window("03:00-04:00").expect("valid window");
        let before = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 6, 1, 2, 1, 30).unwrap();
        let sleep = duration_until_window_wake(win, before, 12 * 3600, 60);
        assert_eq!(sleep, Duration::from_secs(3510 + 60));

        // Overnight wrap window 23:00-02:00 wakes shortly after 23:00 when closer than interval.
        let wrap = parse_utc_maintenance_window("23:00-02:00").expect("wrap window");
        let evening = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 6, 1, 22, 30, 0).unwrap();
        let wrap_sleep = duration_until_window_wake(wrap, evening, 12 * 3600, 120);
        assert_eq!(wrap_sleep, Duration::from_secs(1800 + 120));

        // Already inside window: does not spin (waits regular interval instead of 0s).
        let inside = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 6, 1, 23, 1, 0).unwrap();
        let inside_sleep = duration_until_window_wake(wrap, inside, 12 * 3600, 45);
        assert_eq!(inside_sleep, Duration::from_secs(12 * 3600 + 45));

        // 1-minute window clamps jitter strictly below window duration (< 15s).
        let tiny = parse_utc_maintenance_window("03:00-03:01").expect("tiny window");
        let near = chrono::TimeZone::with_ymd_and_hms(&Utc, 2026, 6, 1, 2, 50, 0).unwrap();
        let tiny_sleep = duration_until_window_wake(tiny, near, 3600, 299);
        assert!(tiny_sleep >= Duration::from_secs(600));
        assert!(tiny_sleep < Duration::from_secs(615));
    }
}
