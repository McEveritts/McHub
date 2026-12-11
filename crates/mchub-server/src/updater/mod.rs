pub mod archive;
pub mod github;
pub mod manager;
pub mod version;

use std::collections::HashMap;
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
use chrono::{DateTime, SecondsFormat, Utc};
use mchub_models::{
    ApplyUpdateRequest, RollbackUpdateRequest, SetUpdateChannelRequest, UpdateCapabilities,
    UpdateChannel, UpdateCheckSummary, UpdateDisabledReason, UpdateMode, UpdateOperationAccepted,
    UpdateOperationAction, UpdateOperationState, UpdateOperationSummary, UpdateReleaseInfo,
    UpdateSchemaChange, UpdateSkippedRelease, UpdateStatusResponse,
};
use tokio::sync::{watch, Mutex, RwLock};
use tracing::{info, warn};

use crate::auth::{self, AuthUser, OptionalConnectInfo};
use crate::config::Config;
use crate::error::{ApiError, ApiResult};
use crate::jellyfin;
use crate::state::AppState;

use self::github::{FetchReleasesResult, GitHubClient, GitHubClientConfig, GitHubError};
use self::manager::{
    check_layout_ok, detect_current_slot, is_manager_lock_held, is_recovery_required,
    is_valid_operation_id, read_operation_log_tail, read_pending_request_as_operation,
    read_previous_slot_info, read_receipt, read_recent_receipts, read_recovery_journal,
    UpdateRequestFile, MAX_LOG_TAIL_BYTES,
};
use self::version::{
    build_download_url, classify_schema_change, current_build_info, docker_pull_command,
    parse_release_tag, parse_sha256sums, parse_version_lenient, sanitize_github_html_url,
    sanitize_release_notes, select_release_for_channel, GitHubRelease, ReleaseManifest,
    UPDATER_PROTOCOL_VERSION,
};

const UPDATE_CHANNEL_SETTING_KEY: &str = "update_channel";
const SUCCESS_CACHE_TTL: Duration = Duration::from_secs(5 * 60);
const ERROR_CACHE_TTL: Duration = Duration::from_secs(60);
const MANUAL_CHECK_MIN_INTERVAL: Duration = Duration::from_secs(60);
const RECENT_RECEIPTS_LIMIT: usize = 10;
const ORPHAN_CUTOVER_ERROR: &str =
    "Previous update manager exited unexpectedly during cutover. Run rollback to recover.";
const ORPHAN_PRE_SWAP_ERROR: &str =
    "Previous update manager exited unexpectedly before switching release slots.";

#[derive(Clone, Debug)]
struct CachedManifest {
    manifest: Option<ReleaseManifest>,
    asset_sha256: Option<String>,
    fetched_at: Instant,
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

        // Best-effort metadata hydration (`sha256sums.txt` + `release-manifest.json`) for the top candidate.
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
                let already_cached =
                    self.cache
                        .read()
                        .await
                        .manifests
                        .get(&tag)
                        .is_some_and(|entry| {
                            (entry.manifest.is_some() && entry.asset_sha256.is_some())
                                || Instant::now().duration_since(entry.fetched_at) < ERROR_CACHE_TTL
                        });
                if !already_cached {
                    let meta = hydrate_candidate_metadata(
                        client,
                        &tag,
                        &selected.asset_name,
                        selected.has_manifest,
                    )
                    .await;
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
            )
        })
        .await
        .map_err(|e| ApiError::Internal(format!("Updater status task failed: {e}")))?;

        let mut current = current_build_info(current_slot);
        current.db_schema_version = live_schema;
        current.db_min_reader_version = live_min_reader;

        let layout_ok = mode == UpdateMode::Systemd && layout_check.is_ok();
        let mut recovery_required = is_recovery_required(journal.as_ref());

        let (mut active_operation, from_pending) = match pending_req {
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
                            })
                    });
                (op, false)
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

        let has_previous = previous.is_some()
            || journal
                .as_ref()
                .and_then(|j| j.previous_slot.as_deref())
                .is_some();

        let (capabilities, disabled_reason) = compute_capabilities(
            mode,
            &layout_check,
            has_previous,
            recovery_required,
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

        if matches!(mode, UpdateMode::Demo | UpdateMode::Off) {
            return Ok(UpdateStatusResponse {
                mode,
                repo: state.config.update_repo.clone(),
                capabilities,
                disabled_reason,
                pull_command: None,
                layout_ok: false,
                recovery_required: false,
                allow_ui_downgrade: false,
                require_password: false,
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
                layout_ok,
                recovery_required,
                allow_ui_downgrade: state.config.update_allow_ui_downgrade,
                require_password: state.config.update_require_password,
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
            layout_ok,
            recovery_required,
            allow_ui_downgrade: state.config.update_allow_ui_downgrade,
            require_password: state.config.update_require_password,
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
    tag: &str,
    asset_name: &str,
    has_manifest: bool,
) -> CachedManifest {
    let sums_text = client.fetch_text_asset(tag, "sha256sums.txt").await.ok();
    let asset_sha256 = sums_text
        .as_deref()
        .and_then(|txt| parse_sha256sums(txt, asset_name).ok());

    let manifest = if has_manifest {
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
    let alerts_to_send = tokio::task::spawn_blocking(move || {
        let receipts = read_recent_receipts(&state_dir, 5);
        let mut alerts = Vec::new();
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
        tokio::select! {
            _ = state
                .updater
                .refresh_channel_cache(&state.config, channel, false, false) => {}
            _ = shutdown_rx.changed() => break,
        }

        let step_jitter = uuid::Uuid::new_v4().as_bytes()[0] as u64 % 300;
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(interval_secs + step_jitter)) => {}
            _ = shutdown_rx.changed() => break,
        }
    }
}

pub fn api_router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(get_update_status))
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
    if detect_update_mode(&state.config) == UpdateMode::Systemd {
        reconcile_receipts_on_startup(Arc::clone(&state)).await;
    }
    let status = state.updater.build_status(&state).await?;
    Ok(no_store_json(StatusCode::OK, status))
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
    let data_dir = state.config.data_dir.clone();
    let op_id = id.clone();
    let found = tokio::task::spawn_blocking(move || {
        let mut lock_held = is_manager_lock_held(&state_dir);
        if let Some(mut receipt) = read_receipt(&state_dir, &op_id) {
            if !lock_held && receipt.state.is_active() {
                lock_held = is_manager_lock_held(&state_dir);
            }
            reconcile_orphaned_operation(&mut receipt, lock_held);
            Some(receipt)
        } else {
            read_pending_request_as_operation(&data_dir).filter(|pending| pending.id == op_id)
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
