use std::fmt;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, SecondsFormat, Utc};
use mchub_models::{
    AdminAuditEntry, BackupFileInfo, BackupStatusResponse, S3BackupStatus, S3BackupUploadOutcome,
    UserSummary,
};
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::{
    config::{Config, S3BackupConfig},
    crypto::hmac_sha256,
    db::Db,
    error::{ApiError, ApiResult},
    state::{AppState, S3BackupStatusTracker},
};

const MAX_S3_BACKUP_UPLOAD_BYTES: u64 = 512 * 1024 * 1024;
const MAX_S3_ERROR_SUMMARY_CHARS: usize = 240;
const S3_BACKUP_CONTENT_TYPE: &str = "application/vnd.sqlite3";
const S3_SIGNED_HEADERS: &str = "content-type;host;x-amz-content-sha256;x-amz-date";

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

/// Builds a safe, secret-free S3 backup error summary, scrubbing any accidentally echoed
/// credentials, internal endpoint URLs, SigV4 auth headers, presigned query tokens, or control
/// characters.
pub fn sanitize_s3_error_summary(raw: &str, cfg: &S3BackupConfig) -> String {
    let mut cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let endpoint_trimmed = cfg.endpoint.trim();
    let endpoint_no_slash = endpoint_trimmed.trim_end_matches('/');
    for secret in [
        cfg.access_key_id.as_str(),
        cfg.secret_access_key.as_str(),
        endpoint_trimmed,
        endpoint_no_slash,
    ] {
        if !secret.is_empty() {
            cleaned = cleaned.replace(secret, "[REDACTED]");
        }
    }
    let lower = cleaned.to_ascii_lowercase();
    if let Some(earliest) = [
        "aws4-hmac-sha256",
        "authorization:",
        "x-amz-signature=",
        "x-amz-credential=",
        "x-amz-security-token=",
        "credential=",
        "signature=",
    ]
    .into_iter()
    .filter_map(|marker| lower.find(marker))
    .min()
    {
        cleaned.truncate(earliest);
        cleaned.push_str("[REDACTED]");
    }
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(MAX_S3_ERROR_SUMMARY_CHARS).collect();
    if collapsed.chars().count() > MAX_S3_ERROR_SUMMARY_CHARS {
        out.push_str("...");
    }
    if out.is_empty() {
        "Off-site S3 upload failed".to_string()
    } else {
        out
    }
}

/// Returns safe, secret-free S3 backup configuration metadata without querying last upload state.
pub fn s3_backup_status_from_config(config: &Config) -> S3BackupStatus {
    match config.backup_s3.as_ref() {
        Some(cfg) => S3BackupStatus {
            enabled: true,
            bucket: Some(cfg.bucket.clone()),
            prefix: (!cfg.prefix.is_empty()).then(|| cfg.prefix.clone()),
            last_outcome: None,
            last_upload_at: None,
            last_filename: None,
            last_error: None,
        },
        None => S3BackupStatus::default(),
    }
}

fn extract_audit_s3_error(entry: &AdminAuditEntry, cfg: &S3BackupConfig) -> String {
    if let Some(ref raw_meta) = entry.metadata_json {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_meta) {
            if let Some(err) = val.get("error").and_then(|v| v.as_str()) {
                return sanitize_s3_error_summary(err, cfg);
            }
        }
    }
    sanitize_s3_error_summary(&entry.summary, cfg)
}

/// Returns safe, secret-free S3 backup metadata enriched with the most recent upload outcome
/// from the in-memory tracker, falling back to the SQLite admin audit log after server restarts.
/// Must be called from a blocking context when `db` is `Some`.
pub fn s3_backup_status(
    config: &Config,
    tracker: &S3BackupStatusTracker,
    db: Option<&Db>,
) -> S3BackupStatus {
    let Some(cfg) = config.backup_s3.as_ref() else {
        return S3BackupStatus::default();
    };
    let mut status = s3_backup_status_from_config(config);
    let snap = tracker.snapshot();
    if snap.outcome.is_some() {
        status.last_outcome = snap.outcome;
        status.last_upload_at = snap.uploaded_at;
        status.last_filename = snap.filename;
        status.last_error = snap
            .error
            .as_deref()
            .map(|e| sanitize_s3_error_summary(e, cfg));
        return status;
    }

    if let Some(db) = db {
        if let Ok(entries) = db.list_audit_entries(100) {
            if let Some(entry) = entries
                .into_iter()
                .find(|e| e.action == "backup_s3_uploaded" || e.action == "backup_s3_failed")
            {
                let error = if entry.action == "backup_s3_failed" {
                    Some(extract_audit_s3_error(&entry, cfg))
                } else {
                    None
                };
                let is_uploaded = entry.action == "backup_s3_uploaded";
                let filename = (!entry.target_id.trim().is_empty()).then_some(entry.target_id);
                status.last_upload_at = Some(entry.created_at);
                status.last_filename = filename;
                if is_uploaded {
                    status.last_outcome = Some(S3BackupUploadOutcome::Uploaded);
                    status.last_error = None;
                } else {
                    status.last_outcome = Some(S3BackupUploadOutcome::Failed);
                    status.last_error = error;
                }
            }
        }
    }
    status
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
        s3: s3_backup_status_from_config(config),
    })
}

pub fn list_backups_with_status(
    config: &Config,
    tracker: &S3BackupStatusTracker,
    db: &Db,
) -> ApiResult<BackupStatusResponse> {
    let mut resp = list_backups(config)?;
    resp.s3 = s3_backup_status(config, tracker, Some(db));
    Ok(resp)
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

#[derive(Clone, PartialEq, Eq)]
pub struct SignedS3Put {
    pub url: String,
    pub host: String,
    pub amz_date: String,
    pub payload_sha256: String,
    pub authorization: String,
}

impl fmt::Debug for SignedS3Put {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedS3Put")
            .field("url", &self.url)
            .field("host", &self.host)
            .field("amz_date", &self.amz_date)
            .field("payload_sha256", &self.payload_sha256)
            .field("authorization", &"[REDACTED]")
            .finish()
    }
}

fn uri_encode_s3_path(path: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(path.len());
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~' | b'/') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

pub fn build_s3_object_target(
    cfg: &S3BackupConfig,
    object_key: &str,
) -> Result<(String, String, String), String> {
    let parsed = Url::parse(cfg.endpoint.trim())
        .map_err(|_| "Invalid S3 backup endpoint URL".to_string())?;
    let scheme = match parsed.scheme() {
        "http" => "http",
        "https" => "https",
        _ => return Err("S3 backup endpoint must use http or https scheme".to_string()),
    };
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("S3 backup endpoint must not contain embedded credentials".to_string());
    }
    if parsed.query().is_some() {
        return Err("S3 backup endpoint must not contain a query string".to_string());
    }
    if parsed.fragment().is_some() {
        return Err("S3 backup endpoint must not contain a fragment".to_string());
    }
    let host = parsed
        .host()
        .ok_or_else(|| "S3 backup endpoint must include a host".to_string())?;
    if cfg.bucket.is_empty() || cfg.bucket.contains('/') {
        return Err("S3 backup bucket name is invalid".to_string());
    }

    let non_default_port = parsed
        .port()
        .filter(|&port| !matches!((scheme, port), ("http", 80) | ("https", 443)));

    let raw_base = parsed.path().trim_end_matches('/');
    let base_path = if raw_base.is_empty() || raw_base.starts_with('/') {
        raw_base.to_string()
    } else {
        format!("/{raw_base}")
    };
    let encoded_key = uri_encode_s3_path(object_key);

    let (target_host, canonical_uri) = if cfg.path_style {
        let host_str = match host {
            Host::Domain(domain) => {
                if domain.is_empty() {
                    return Err("S3 backup endpoint must include a host".to_string());
                }
                domain.to_string()
            }
            Host::Ipv4(addr) => addr.to_string(),
            Host::Ipv6(addr) => format!("[{addr}]"),
        };
        let encoded_bucket = uri_encode_s3_path(&cfg.bucket);
        (
            host_str,
            format!("{base_path}/{encoded_bucket}/{encoded_key}"),
        )
    } else {
        let domain = match host {
            Host::Domain(domain) => {
                if domain.is_empty() {
                    return Err("S3 backup endpoint must include a host".to_string());
                }
                domain
            }
            Host::Ipv4(_) | Host::Ipv6(_) => {
                return Err(
                    "Virtual-hosted-style S3 endpoints do not support IP literal hosts; set MCHUB_BACKUP_S3_PATH_STYLE=true"
                        .to_string(),
                );
            }
        };
        if !cfg
            .bucket
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.'))
        {
            return Err(
                "S3 backup bucket contains invalid characters for virtual-hosted-style endpoint"
                    .to_string(),
            );
        }
        let host_str = format!("{}.{domain}", cfg.bucket.to_ascii_lowercase());
        (host_str, format!("{base_path}/{encoded_key}"))
    };

    let host_header = match non_default_port {
        Some(port) => format!("{target_host}:{port}"),
        None => target_host,
    };
    let full_url = format!("{scheme}://{host_header}{canonical_uri}");
    Ok((full_url, host_header, canonical_uri))
}

pub fn sign_s3_put(
    cfg: &S3BackupConfig,
    object_key: &str,
    payload_sha256_hex: &str,
    now: DateTime<Utc>,
) -> Result<SignedS3Put, String> {
    if cfg.region.is_empty()
        || cfg
            .region
            .bytes()
            .any(|b| b.is_ascii_control() || b == b' ' || b == b'/')
    {
        return Err("S3 backup region is invalid".to_string());
    }
    if cfg.access_key_id.is_empty()
        || cfg.secret_access_key.is_empty()
        || cfg
            .access_key_id
            .bytes()
            .any(|b| b.is_ascii_control() || b == b'/')
    {
        return Err("S3 backup credentials are invalid".to_string());
    }
    if payload_sha256_hex.bytes().any(|b| b.is_ascii_control()) {
        return Err("S3 backup payload digest is invalid".to_string());
    }

    let (url, host, canonical_uri) = build_s3_object_target(cfg, object_key)?;
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();

    let canonical_request = format!(
        "PUT\n{canonical_uri}\n\ncontent-type:{S3_BACKUP_CONTENT_TYPE}\nhost:{host}\nx-amz-content-sha256:{payload_sha256_hex}\nx-amz-date:{amz_date}\n\n{S3_SIGNED_HEADERS}\n{payload_sha256_hex}"
    );
    let credential_scope = format!("{date_stamp}/{}/s3/aws4_request", cfg.region);
    let canonical_request_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign =
        format!("AWS4-HMAC-SHA256\n{amz_date}\n{credential_scope}\n{canonical_request_hash}");

    let k_secret = Zeroizing::new(format!("AWS4{}", cfg.secret_access_key));
    let k_date = Zeroizing::new(hmac_sha256(k_secret.as_bytes(), date_stamp.as_bytes()));
    let k_region = Zeroizing::new(hmac_sha256(k_date.as_slice(), cfg.region.as_bytes()));
    let k_service = Zeroizing::new(hmac_sha256(k_region.as_slice(), b"s3"));
    let k_signing = Zeroizing::new(hmac_sha256(k_service.as_slice(), b"aws4_request"));
    let signature = hex::encode(hmac_sha256(k_signing.as_slice(), string_to_sign.as_bytes()));

    let authorization = format!(
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={S3_SIGNED_HEADERS}, Signature={signature}",
        cfg.access_key_id
    );

    Ok(SignedS3Put {
        url,
        host,
        amz_date,
        payload_sha256: payload_sha256_hex.to_string(),
        authorization,
    })
}

pub async fn upload_backup_to_s3(
    state: &AppState,
    cfg: &S3BackupConfig,
    filename: &str,
) -> Result<String, String> {
    let config = state.config.clone();
    let requested_name = filename.to_string();
    let (resolved_filename, std_file, content_len, payload_sha256) =
        tokio::task::spawn_blocking(move || {
            use std::io::Seek as _;

            let (path, info) =
                resolve_backup_for_download(&config, &requested_name).map_err(|e| e.to_string())?;
            let mut file =
                fs::File::open(&path).map_err(|e| format!("Failed to open backup file: {e}"))?;
            let meta = file
                .metadata()
                .map_err(|e| format!("Failed to inspect backup file metadata: {e}"))?;
            if !meta.is_file() {
                return Err("Backup target is not a regular file".to_string());
            }
            if meta.len() > MAX_S3_BACKUP_UPLOAD_BYTES {
                return Err(format!(
                    "Backup exceeds maximum S3 upload size of {MAX_S3_BACKUP_UPLOAD_BYTES} bytes"
                ));
            }
            let mut hasher = Sha256::new();
            let mut chunk = vec![0u8; 64 * 1024];
            let mut total_bytes: u64 = 0;
            loop {
                let n = match file.read(&mut chunk) {
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("Failed to read backup file: {e}")),
                };
                if n == 0 {
                    break;
                }
                total_bytes = total_bytes.saturating_add(n as u64);
                if total_bytes > MAX_S3_BACKUP_UPLOAD_BYTES {
                    return Err(format!(
                        "Backup exceeds maximum S3 upload size of {MAX_S3_BACKUP_UPLOAD_BYTES} bytes"
                    ));
                }
                hasher.update(&chunk[..n]);
            }
            file.rewind()
                .map_err(|e| format!("Failed to rewind backup file: {e}"))?;
            let payload_sha256 = hex::encode(hasher.finalize());
            Ok::<_, String>((info.filename, file, total_bytes, payload_sha256))
        })
        .await
        .map_err(|e| format!("Backup read task failed: {e}"))??;

    let object_key = format!("{}{}", cfg.prefix, resolved_filename);
    let signed = sign_s3_put(cfg, &object_key, &payload_sha256, Utc::now())?;
    let async_file = tokio::fs::File::from_std(std_file);

    let resp = state
        .s3_http
        .put(&signed.url)
        .header(reqwest::header::CONTENT_TYPE, S3_BACKUP_CONTENT_TYPE)
        .header(reqwest::header::CONTENT_LENGTH, content_len)
        .header(reqwest::header::HOST, &signed.host)
        .header("x-amz-content-sha256", &signed.payload_sha256)
        .header("x-amz-date", &signed.amz_date)
        .header(reqwest::header::AUTHORIZATION, &signed.authorization)
        .body(reqwest::Body::from(async_file))
        .send()
        .await
        .map_err(|e| format!("S3 backup upload request failed: {}", e.without_url()))?;

    if !resp.status().is_success() {
        return Err(format!(
            "S3 backup upload returned HTTP {}",
            resp.status().as_u16()
        ));
    }

    Ok(object_key)
}

pub async fn upload_backup_to_s3_if_configured(state: &AppState, filename: &str) {
    let Some(cfg) = state.config.backup_s3.clone() else {
        return;
    };
    match upload_backup_to_s3(state, &cfg, filename).await {
        Ok(object_key) => {
            let uploaded_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
            state
                .metrics
                .record_s3_backup_outcome(crate::metrics::S3_BACKUP_OUTCOME_UPLOADED);
            state
                .s3_backup_status
                .record_uploaded(filename.to_string(), uploaded_at);
            info!(
                bucket = %cfg.bucket,
                key = %object_key,
                "Uploaded SQLite backup to S3-compatible storage"
            );
            let summary = format!(
                "Uploaded SQLite backup {filename} to S3 bucket {} ({object_key})",
                cfg.bucket
            );
            let metadata = serde_json::json!({
                "bucket": cfg.bucket,
                "key": object_key,
            });
            record_backup_s3_audit(
                state.db.clone(),
                "backup_s3_uploaded",
                filename.to_string(),
                summary,
                metadata,
            )
            .await;
        }
        Err(err) => {
            let safe_err = sanitize_s3_error_summary(&err, &cfg);
            let failed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
            state
                .metrics
                .record_s3_backup_outcome(crate::metrics::S3_BACKUP_OUTCOME_FAILED);
            state
                .s3_backup_status
                .record_failed(filename.to_string(), failed_at, safe_err.clone());
            warn!(
                bucket = %cfg.bucket,
                filename = %filename,
                error = %safe_err,
                "Off-site S3 SQLite backup upload failed; local snapshot preserved"
            );
            let summary = format!(
                "Off-site S3 upload failed for SQLite backup {filename} (bucket {}): {safe_err}",
                cfg.bucket
            );
            let metadata = serde_json::json!({
                "bucket": cfg.bucket,
                "error": safe_err,
            });
            record_backup_s3_audit(
                state.db.clone(),
                "backup_s3_failed",
                filename.to_string(),
                summary,
                metadata,
            )
            .await;
        }
    }
}

async fn record_backup_s3_audit(
    db: crate::db::Db,
    action: &'static str,
    target_id: String,
    summary: String,
    metadata: serde_json::Value,
) {
    let result = tokio::task::spawn_blocking(move || {
        db.record_audit(
            None,
            action,
            "backup",
            &target_id,
            &summary,
            Some(&metadata),
        )
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!(action, error = %err, "Failed to record audit entry for S3 SQLite backup");
        }
        Err(err) => {
            warn!(action, error = %err, "Audit task failed for S3 SQLite backup");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use rusqlite::Connection;
    use std::collections::HashMap;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn sample_s3_config(endpoint: &str, path_style: bool) -> S3BackupConfig {
        S3BackupConfig {
            endpoint: endpoint.to_string(),
            bucket: "mchub-backups".to_string(),
            region: "us-east-1".to_string(),
            prefix: "mchub-backups/".to_string(),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".to_string(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".to_string(),
            path_style,
        }
    }

    struct CapturedHttpRequest {
        method: String,
        target: String,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    async fn spawn_mock_s3_server(
        status_line: &'static str,
        response_body: &'static [u8],
    ) -> (SocketAddr, tokio::task::JoinHandle<CapturedHttpRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral tcp listener");
        let addr = listener.local_addr().expect("listener local addr");
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept mock s3 connection");
            let mut raw = Vec::new();
            let mut chunk = [0u8; 4096];
            let header_end = loop {
                let n = stream.read(&mut chunk).await.expect("read request headers");
                assert!(n > 0, "unexpected EOF while reading HTTP request headers");
                raw.extend_from_slice(&chunk[..n]);
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    break pos + 4;
                }
            };

            let header_text =
                std::str::from_utf8(&raw[..header_end - 4]).expect("valid utf-8 request headers");
            let mut lines = header_text.split("\r\n");
            let request_line = lines.next().expect("request line");
            let mut parts = request_line.split_whitespace();
            let method = parts.next().expect("http method").to_string();
            let target = parts.next().expect("http target").to_string();

            let mut headers = HashMap::new();
            for line in lines {
                if let Some((name, value)) = line.split_once(':') {
                    headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
                }
            }

            let content_length: usize = headers
                .get("content-length")
                .expect("content-length header")
                .parse()
                .expect("numeric content-length");
            let mut body = raw[header_end..].to_vec();
            while body.len() < content_length {
                let n = stream.read(&mut chunk).await.expect("read request body");
                assert!(n > 0, "unexpected EOF while reading HTTP request body");
                body.extend_from_slice(&chunk[..n]);
            }
            body.truncate(content_length);

            let response_head = format!(
                "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                response_body.len()
            );
            stream
                .write_all(response_head.as_bytes())
                .await
                .expect("write response headers");
            stream
                .write_all(response_body)
                .await
                .expect("write response body");
            let _ = stream.shutdown().await;

            CapturedHttpRequest {
                method,
                target,
                headers,
                body,
            }
        });
        (addr, handle)
    }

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

    #[test]
    fn build_s3_object_target_handles_path_style_virtual_hosted_and_encoding() {
        let path_default_https = sample_s3_config("https://s3.example.com:443", true);
        let (url, host, uri) =
            build_s3_object_target(&path_default_https, "mchub-backups/snap.sqlite")
                .expect("path-style https default port");
        assert_eq!(host, "s3.example.com");
        assert_eq!(uri, "/mchub-backups/mchub-backups/snap.sqlite");
        assert_eq!(
            url,
            "https://s3.example.com/mchub-backups/mchub-backups/snap.sqlite"
        );

        let path_default_http = sample_s3_config("http://minio.local:80/", true);
        let (url, host, uri) =
            build_s3_object_target(&path_default_http, "snap.sqlite").expect("http default port");
        assert_eq!(host, "minio.local");
        assert_eq!(uri, "/mchub-backups/snap.sqlite");
        assert_eq!(url, "http://minio.local/mchub-backups/snap.sqlite");

        let path_custom_subpath = sample_s3_config("https://minio.example.com:9000/s3/base/", true);
        let (url, host, uri) =
            build_s3_object_target(&path_custom_subpath, "dir/café 100% + (test)/a~b_c-d.e")
                .expect("path-style custom port and subpath");
        assert_eq!(host, "minio.example.com:9000");
        assert_eq!(
            uri,
            "/s3/base/mchub-backups/dir/caf%C3%A9%20100%25%20%2B%20%28test%29/a~b_c-d.e"
        );
        assert_eq!(
            url,
            "https://minio.example.com:9000/s3/base/mchub-backups/dir/caf%C3%A9%20100%25%20%2B%20%28test%29/a~b_c-d.e"
        );

        let mut virtual_cfg = sample_s3_config("https://s3.eu-central-1.amazonaws.com:443", false);
        virtual_cfg.bucket = "mchub-prod".to_string();
        let (url, host, uri) =
            build_s3_object_target(&virtual_cfg, "mchub-backups/snap.sqlite").expect("vhost");
        assert_eq!(host, "mchub-prod.s3.eu-central-1.amazonaws.com");
        assert_eq!(uri, "/mchub-backups/snap.sqlite");
        assert_eq!(
            url,
            "https://mchub-prod.s3.eu-central-1.amazonaws.com/mchub-backups/snap.sqlite"
        );

        let virtual_custom_port = sample_s3_config("https://s3.example.com:8443/sub/", false);
        let (url, host, uri) =
            build_s3_object_target(&virtual_custom_port, "snap.sqlite").expect("vhost custom port");
        assert_eq!(host, "mchub-backups.s3.example.com:8443");
        assert_eq!(uri, "/sub/snap.sqlite");
        assert_eq!(
            url,
            "https://mchub-backups.s3.example.com:8443/sub/snap.sqlite"
        );

        let vhost_ipv4 = sample_s3_config("http://127.0.0.1:9000", false);
        let err_v4 = build_s3_object_target(&vhost_ipv4, "snap.sqlite").unwrap_err();
        assert!(err_v4.contains("MCHUB_BACKUP_S3_PATH_STYLE=true"));

        let vhost_ipv6 = sample_s3_config("http://[::1]:9000", false);
        let err_v6 = build_s3_object_target(&vhost_ipv6, "snap.sqlite").unwrap_err();
        assert!(err_v6.contains("MCHUB_BACKUP_S3_PATH_STYLE=true"));

        let path_ipv6 = sample_s3_config("http://[::1]:9000", true);
        let (url, host, uri) =
            build_s3_object_target(&path_ipv6, "snap.sqlite").expect("path-style ipv6");
        assert_eq!(host, "[::1]:9000");
        assert_eq!(uri, "/mchub-backups/snap.sqlite");
        assert_eq!(url, "http://[::1]:9000/mchub-backups/snap.sqlite");

        for invalid in [
            "ftp://s3.example.com",
            "https://user:pass@s3.example.com",
            "https://s3.example.com?foo=bar",
            "https://s3.example.com#frag",
            "not-a-url",
        ] {
            assert!(
                build_s3_object_target(&sample_s3_config(invalid, true), "snap.sqlite").is_err(),
                "expected endpoint '{invalid}' to be rejected"
            );
        }
    }

    #[test]
    fn sign_s3_put_matches_deterministic_sigv4_vectors() {
        let now = Utc
            .with_ymd_and_hms(2026, 4, 15, 12, 34, 56)
            .single()
            .expect("valid utc timestamp");
        let payload_sha256 = hex::encode(Sha256::digest(b"sqlite-test-payload"));
        assert_eq!(
            payload_sha256,
            "1ede4ab8116ade4fbeb1ee11ef0836c88fb67e500b27b1d9d1bc4edceea2e396"
        );

        let path_cfg = sample_s3_config("https://minio.example.com:9000/s3/", true);
        let signed_path = sign_s3_put(
            &path_cfg,
            "nightly/mchub backup+1~ok_2-3.sqlite",
            &payload_sha256,
            now,
        )
        .expect("sign path-style put");
        assert_eq!(
            signed_path.url,
            "https://minio.example.com:9000/s3/mchub-backups/nightly/mchub%20backup%2B1~ok_2-3.sqlite"
        );
        assert_eq!(signed_path.host, "minio.example.com:9000");
        assert_eq!(signed_path.amz_date, "20260415T123456Z");
        assert_eq!(signed_path.payload_sha256, payload_sha256);
        assert_eq!(
            signed_path.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260415/us-east-1/s3/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature=ab8e8dd99ad36964dc5ae055e387bea55298075ad1dce2a6f5f88a5442944751"
        );

        let mut vhost_cfg = sample_s3_config("https://s3.eu-central-1.amazonaws.com:443", false);
        vhost_cfg.bucket = "mchub-prod".to_string();
        vhost_cfg.region = "eu-central-1".to_string();
        let signed_vhost = sign_s3_put(
            &vhost_cfg,
            "mchub-backups/mchub-backup-20260415-123456-abc123.sqlite",
            &payload_sha256,
            now,
        )
        .expect("sign virtual-hosted put");
        assert_eq!(
            signed_vhost.url,
            "https://mchub-prod.s3.eu-central-1.amazonaws.com/mchub-backups/mchub-backup-20260415-123456-abc123.sqlite"
        );
        assert_eq!(
            signed_vhost.host,
            "mchub-prod.s3.eu-central-1.amazonaws.com"
        );
        assert_eq!(
            signed_vhost.authorization,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20260415/eu-central-1/s3/aws4_request, SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature=25a3e630237d4889cf8da36253c0704bc8d67983ee54572b6c6019e45567d249"
        );
    }

    #[tokio::test]
    async fn upload_backup_to_s3_streams_signed_put_and_preserves_local_file_on_error() {
        let temp = tempfile::tempdir().expect("tempdir");
        let cfg = Config::default_for_tests(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            temp.path().to_path_buf(),
            temp.path().join("dist"),
        );
        let state = AppState::new(cfg).expect("app state");
        let info = run_backup(&state, None).expect("create sqlite backup");
        let backup_path = state.config.backup_dir().join(&info.filename);
        let expected_bytes = fs::read(&backup_path).expect("read backup file");
        let expected_sha256 = hex::encode(Sha256::digest(&expected_bytes));
        assert!(!expected_bytes.is_empty());

        let (ok_addr, ok_server) = spawn_mock_s3_server("200 OK", b"").await;
        let mut s3_cfg = sample_s3_config(&format!("http://{ok_addr}"), true);
        s3_cfg.bucket = "test-bucket".to_string();

        let uploaded_key = upload_backup_to_s3(&state, &s3_cfg, &info.filename)
            .await
            .expect("upload succeeds");
        let expected_key = format!("mchub-backups/{}", info.filename);
        assert_eq!(uploaded_key, expected_key);

        let captured = ok_server.await.expect("mock s3 server join");
        assert_eq!(captured.method, "PUT");
        assert_eq!(captured.target, format!("/test-bucket/{expected_key}"));
        assert_eq!(
            captured.headers.get("content-type").map(String::as_str),
            Some("application/vnd.sqlite3")
        );
        assert_eq!(
            captured.headers.get("host").map(String::as_str),
            Some(ok_addr.to_string().as_str())
        );
        assert_eq!(
            captured
                .headers
                .get("x-amz-content-sha256")
                .map(String::as_str),
            Some(expected_sha256.as_str())
        );
        let amz_date = captured
            .headers
            .get("x-amz-date")
            .expect("x-amz-date header");
        let parsed_naive = chrono::NaiveDateTime::parse_from_str(amz_date, "%Y%m%dT%H%M%SZ")
            .expect("valid x-amz-date format");
        let expected_signed = sign_s3_put(
            &s3_cfg,
            &expected_key,
            &expected_sha256,
            parsed_naive.and_utc(),
        )
        .expect("re-sign with captured timestamp");
        let auth = captured
            .headers
            .get("authorization")
            .expect("authorization header");
        assert!(auth.starts_with("AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/"));
        assert!(auth.contains(
            "SignedHeaders=content-type;host;x-amz-content-sha256;x-amz-date, Signature="
        ));
        assert_eq!(auth, &expected_signed.authorization);
        assert_eq!(captured.body, expected_bytes);

        let (err_addr, err_server) =
            spawn_mock_s3_server("500 Internal Server Error", b"sensitive-backend-detail").await;
        s3_cfg.endpoint = format!("http://{err_addr}");
        let err = upload_backup_to_s3(&state, &s3_cfg, &info.filename)
            .await
            .expect_err("HTTP 500 must fail upload");
        let _ = err_server.await.expect("mock 500 server join");
        assert_eq!(err, "S3 backup upload returned HTTP 500");
        assert!(!err.contains("sensitive-backend-detail"));
        assert!(backup_path.exists(), "local backup must remain preserved");
        assert_eq!(
            fs::read(&backup_path).expect("re-read preserved backup"),
            expected_bytes
        );
    }

    #[test]
    fn sanitize_s3_error_summary_redacts_credentials_and_sigv4_headers() {
        let cfg = sample_s3_config("https://s3.example.com", true);
        let raw = format!(
            "Failed with key {} and secret {}\nAuthorization: AWS4-HMAC-SHA256 Credential=AKIA/sig",
            cfg.access_key_id, cfg.secret_access_key
        );
        let safe = sanitize_s3_error_summary(&raw, &cfg);
        assert!(!safe.contains(&cfg.access_key_id));
        assert!(!safe.contains(&cfg.secret_access_key));
        assert!(!safe.contains("AWS4-HMAC-SHA256"));
        assert!(!safe.contains('\n'));
        assert!(safe.contains("[REDACTED]"));

        let presigned =
            "Upload failed for https://s3.example.com/b/k?X-Amz-Signature=deadbeef&X-Amz-Credential=abc";
        let safe_presigned = sanitize_s3_error_summary(presigned, &cfg);
        assert!(!safe_presigned.contains("s3.example.com"));
        assert!(!safe_presigned.contains("deadbeef"));
        assert!(!safe_presigned.contains("X-Amz-Signature"));
        assert!(!safe_presigned.contains("X-Amz-Credential"));

        // Earliest marker must win regardless of marker array order.
        let cred_before_sig =
            "PUT https://s3.example.com/b/k?X-Amz-Credential=LEAKED_CRED&X-Amz-Signature=deadbeef";
        let safe_cred_before_sig = sanitize_s3_error_summary(cred_before_sig, &cfg);
        assert!(!safe_cred_before_sig.contains("s3.example.com"));
        assert!(!safe_cred_before_sig.contains("LEAKED_CRED"));
        assert!(!safe_cred_before_sig.contains("deadbeef"));
        assert!(!safe_cred_before_sig.contains("X-Amz-Credential"));

        let token_before_sig =
            "PUT https://s3.example.com/b/k?X-Amz-Security-Token=LEAKED_SESSION_TOK&X-Amz-Signature=deadbeef";
        let safe_token_before_sig = sanitize_s3_error_summary(token_before_sig, &cfg);
        assert!(!safe_token_before_sig.contains("LEAKED_SESSION_TOK"));
        assert!(!safe_token_before_sig.contains("deadbeef"));
        assert!(!safe_token_before_sig.contains("X-Amz-Security-Token"));

        let auth_before_sigv4 = "Authorization: Bearer LEAKED_BEARER aws4-hmac-sha256";
        let safe_auth_before_sigv4 = sanitize_s3_error_summary(auth_before_sigv4, &cfg);
        assert!(!safe_auth_before_sigv4.contains("LEAKED_BEARER"));
        assert!(!safe_auth_before_sigv4.contains("Authorization:"));
        assert!(!safe_auth_before_sigv4.contains("aws4-hmac-sha256"));
        assert_eq!(safe_auth_before_sigv4, "[REDACTED]");

        let endpoint_echo = "Connect failed to https://s3.example.com/internal";
        let safe_endpoint_echo = sanitize_s3_error_summary(endpoint_echo, &cfg);
        assert!(!safe_endpoint_echo.contains("https://s3.example.com"));
        assert!(safe_endpoint_echo.contains("[REDACTED]"));
    }

    #[tokio::test]
    async fn upload_backup_to_s3_if_configured_updates_metrics_status_and_audit_hydration() {
        let temp = tempfile::tempdir().expect("tempdir");
        let (ok_addr, ok_server) = spawn_mock_s3_server("200 OK", b"").await;
        let mut cfg = Config::default_for_tests(
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            temp.path().to_path_buf(),
            temp.path().join("dist"),
        );
        cfg.backup_s3 = Some(sample_s3_config(&format!("http://{ok_addr}"), true));
        let state = AppState::new(cfg).expect("app state");

        let info = run_backup(&state, None).expect("create sqlite backup");
        upload_backup_to_s3_if_configured(&state, &info.filename).await;
        let _ = ok_server.await.expect("ok mock server");

        let prom = state.metrics.render_prometheus(0, None, None);
        assert!(prom.contains("mchub_backup_s3_uploads_total{outcome=\"uploaded\"} 1\n"));
        assert!(prom.contains("mchub_backup_s3_uploads_total{outcome=\"failed\"} 0\n"));

        let status = s3_backup_status(&state.config, &state.s3_backup_status, Some(&state.db));
        assert!(status.enabled);
        assert_eq!(status.bucket.as_deref(), Some("mchub-backups"));
        assert_eq!(status.prefix.as_deref(), Some("mchub-backups/"));
        assert_eq!(status.last_outcome, Some(S3BackupUploadOutcome::Uploaded));
        assert_eq!(
            status.last_filename.as_deref(),
            Some(info.filename.as_str())
        );
        assert!(status.last_upload_at.is_some());
        assert!(status.last_error.is_none());

        // Fresh empty tracker hydrates last outcome cleanly from SQLite audit log (restart simulation).
        let fresh_tracker = S3BackupStatusTracker::new();
        let hydrated = s3_backup_status(&state.config, &fresh_tracker, Some(&state.db));
        assert_eq!(hydrated.last_outcome, Some(S3BackupUploadOutcome::Uploaded));
        assert_eq!(
            hydrated.last_filename.as_deref(),
            Some(info.filename.as_str())
        );
        let serialized = serde_json::to_string(&hydrated).expect("serialize s3 status");
        assert!(!serialized.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!serialized.contains("wJalrXUtnFEMI"));
        assert!(!serialized.contains("Authorization"));

        // Failure case: point at a mock 503 server, verify failed counter, status, and audit hydration.
        let (fail_addr, fail_server) =
            spawn_mock_s3_server("503 Service Unavailable", b"secret-internal-msg").await;
        let mut fail_cfg = state.config.clone();
        fail_cfg.backup_s3.as_mut().unwrap().endpoint = format!("http://{fail_addr}");
        let fail_state = AppState::new(fail_cfg).expect("fail app state");
        let fail_info = run_backup(&fail_state, None).expect("create backup for failure");
        upload_backup_to_s3_if_configured(&fail_state, &fail_info.filename).await;
        let _ = fail_server.await.expect("fail mock server");

        let fail_prom = fail_state.metrics.render_prometheus(0, None, None);
        assert!(fail_prom.contains("mchub_backup_s3_uploads_total{outcome=\"uploaded\"} 0\n"));
        assert!(fail_prom.contains("mchub_backup_s3_uploads_total{outcome=\"failed\"} 1\n"));

        let fail_status = s3_backup_status(
            &fail_state.config,
            &fail_state.s3_backup_status,
            Some(&fail_state.db),
        );
        assert_eq!(
            fail_status.last_outcome,
            Some(S3BackupUploadOutcome::Failed)
        );
        assert_eq!(
            fail_status.last_error.as_deref(),
            Some("S3 backup upload returned HTTP 503")
        );

        let hydrated_fail = s3_backup_status(
            &fail_state.config,
            &S3BackupStatusTracker::new(),
            Some(&fail_state.db),
        );
        assert_eq!(
            hydrated_fail.last_outcome,
            Some(S3BackupUploadOutcome::Failed)
        );
        assert_eq!(
            hydrated_fail.last_error.as_deref(),
            Some("S3 backup upload returned HTTP 503")
        );
    }
}
