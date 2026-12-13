//! S3 Off-Site Backups Phase 2 (listing, health probe, remote retention pruning, download).

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use axum::{
    body::Body,
    extract::{Path, Request, State},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use futures::StreamExt;
use mchub_models::{
    is_pre_migration_s3_backup_filename, is_regular_s3_backup_filename,
    is_valid_s3_backup_filename, S3BackupObject, S3BackupsListResponse, S3ProbeResponse,
    S3PruneResponse, UserSummary,
};
use serde_json::json;
use sha2::{Digest, Sha256};
use tracing::{info, warn};
use url::{Host, Url};
use zeroize::Zeroizing;

use crate::{
    auth::{self, AuthUser},
    backup::build_s3_object_target,
    config::S3BackupConfig,
    crypto::hmac_sha256,
    error::{ApiError, ApiResult},
    state::{AppState, LoginRateLimiter},
};

/// SHA-256 hex digest of an empty byte slice, required by AWS SigV4 for bodyless requests.
pub const EMPTY_PAYLOAD_SHA256: &str =
    "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

const S3_PROBE_CONTENT_TYPE: &str = "application/octet-stream";
const S3_DOWNLOAD_CONTENT_TYPE: &str = "application/vnd.sqlite3";
const S3_PROBE_PREFIX: &str = ".mchub-probe-";
const S3_LIST_MAX_KEYS: &str = "1000";
const MAX_S3_LIST_PAGES: usize = 20;
const MAX_S3_LIST_OBJECTS: usize = 10_000;
const MAX_S3_LIST_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_S3_PROBE_READ_BYTES: usize = 4096;
const MAX_XML_DEPTH: usize = 32;
const S3_PROBE_RATE_LIMIT_MAX: usize = 4;
const S3_PROBE_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const S3_PRUNE_RATE_LIMIT_MAX: usize = 4;
const S3_PRUNE_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const S3_DOWNLOAD_RATE_LIMIT_MAX: usize = 10;
const S3_DOWNLOAD_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

fn s3_probe_limiter() -> &'static LoginRateLimiter {
    static LIMITER: OnceLock<LoginRateLimiter> = OnceLock::new();
    LIMITER
        .get_or_init(|| LoginRateLimiter::new(S3_PROBE_RATE_LIMIT_MAX, S3_PROBE_RATE_LIMIT_WINDOW))
}

fn s3_prune_limiter() -> &'static LoginRateLimiter {
    static LIMITER: OnceLock<LoginRateLimiter> = OnceLock::new();
    LIMITER
        .get_or_init(|| LoginRateLimiter::new(S3_PRUNE_RATE_LIMIT_MAX, S3_PRUNE_RATE_LIMIT_WINDOW))
}

fn s3_download_limiter() -> &'static LoginRateLimiter {
    static LIMITER: OnceLock<LoginRateLimiter> = OnceLock::new();
    LIMITER.get_or_init(|| {
        LoginRateLimiter::new(S3_DOWNLOAD_RATE_LIMIT_MAX, S3_DOWNLOAD_RATE_LIMIT_WINDOW)
    })
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/", get(list_s3_backups))
        .route("/test", post(test_s3_connection))
        .route("/prune", post(prune_s3_backups))
        .route("/{name}/download", get(download_s3_backup))
        .layer(middleware::from_fn(no_store_middleware))
}

async fn no_store_middleware(req: Request, next: Next) -> Response {
    let mut resp = next.run(req).await;
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

#[derive(Clone, PartialEq, Eq)]
pub struct SignedS3Request {
    pub method: String,
    pub url: String,
    pub host: String,
    pub canonical_uri: String,
    pub canonical_query: String,
    pub amz_date: String,
    pub payload_sha256: String,
    pub content_type: Option<String>,
    pub signed_headers: String,
    pub authorization: String,
}

impl fmt::Debug for SignedS3Request {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SignedS3Request")
            .field("method", &self.method)
            .field("url", &self.url)
            .field("host", &self.host)
            .field("canonical_uri", &self.canonical_uri)
            .field("canonical_query", &self.canonical_query)
            .field("amz_date", &self.amz_date)
            .field("payload_sha256", &self.payload_sha256)
            .field("content_type", &self.content_type)
            .field("signed_headers", &self.signed_headers)
            .field("authorization", &"[REDACTED]")
            .finish()
    }
}

#[derive(Clone, Copy, Debug)]
enum S3Target<'a> {
    BucketRoot,
    ObjectKey(&'a str),
}

/// Strict RFC 3986 percent-encoding (encodes `/` as `%2F`) for SigV4 query keys/values and bucket path segments.
pub fn uri_encode_component(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
    }
    out
}

/// Encodes and sorts query parameters according to AWS SigV4 canonical query string rules.
pub fn canonical_query_string(params: &[(&str, &str)]) -> String {
    if params.is_empty() {
        return String::new();
    }
    let mut encoded: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (uri_encode_component(k), uri_encode_component(v)))
        .collect();
    encoded.sort();
    encoded
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

/// Builds `(base_url, host_header, canonical_uri)` for bucket-root operations (`ListObjectsV2`),
/// matching `backup::build_s3_object_target` for both `path_style == true` and virtual-hosted style.
pub fn build_s3_bucket_target(cfg: &S3BackupConfig) -> Result<(String, String, String), String> {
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
        let encoded_bucket = uri_encode_component(&cfg.bucket);
        (host_str, format!("{base_path}/{encoded_bucket}"))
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
        (host_str, format!("{base_path}/"))
    };

    let host_header = match non_default_port {
        Some(port) => format!("{target_host}:{port}"),
        None => target_host,
    };
    let full_url = format!("{scheme}://{host_header}{canonical_uri}");
    Ok((full_url, host_header, canonical_uri))
}

fn effective_prefix(cfg: &S3BackupConfig) -> Result<String, String> {
    let trimmed = cfg.prefix.trim_matches('/');
    if trimmed.bytes().any(|b| b.is_ascii_control())
        || trimmed.split('/').any(|seg| seg == "." || seg == "..")
    {
        return Err("S3 backup prefix is invalid".to_string());
    }
    if trimmed.is_empty() {
        Ok(String::new())
    } else {
        Ok(format!("{trimmed}/"))
    }
}

fn sign_s3_request(
    cfg: &S3BackupConfig,
    method: &str,
    target: S3Target<'_>,
    query: &[(&str, &str)],
    payload_sha256_hex: &str,
    content_type: Option<&str>,
    now: DateTime<Utc>,
) -> Result<SignedS3Request, String> {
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
    if payload_sha256_hex.len() != 64
        || !payload_sha256_hex
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err("S3 backup payload digest is invalid".to_string());
    }
    if let Some(ct) = content_type {
        if ct.is_empty() || ct.bytes().any(|b| b.is_ascii_control()) {
            return Err("S3 content-type header is invalid".to_string());
        }
    }

    let (base_url, host, canonical_uri) = match target {
        S3Target::BucketRoot => build_s3_bucket_target(cfg)?,
        S3Target::ObjectKey(object_key) => build_s3_object_target(cfg, object_key)?,
    };
    let canonical_query = canonical_query_string(query);
    let url = if canonical_query.is_empty() {
        base_url
    } else {
        format!("{base_url}?{canonical_query}")
    };

    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();

    let (canonical_headers, signed_headers) = match content_type {
        Some(ct) => (
            format!(
                "content-type:{ct}\nhost:{host}\nx-amz-content-sha256:{payload_sha256_hex}\nx-amz-date:{amz_date}\n"
            ),
            "content-type;host;x-amz-content-sha256;x-amz-date".to_string(),
        ),
        None => (
            format!("host:{host}\nx-amz-content-sha256:{payload_sha256_hex}\nx-amz-date:{amz_date}\n"),
            "host;x-amz-content-sha256;x-amz-date".to_string(),
        ),
    };

    let canonical_request = format!(
        "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_sha256_hex}"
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
        "AWS4-HMAC-SHA256 Credential={}/{credential_scope}, SignedHeaders={signed_headers}, Signature={signature}",
        cfg.access_key_id
    );

    Ok(SignedS3Request {
        method: method.to_string(),
        url,
        host,
        canonical_uri,
        canonical_query,
        amz_date,
        payload_sha256: payload_sha256_hex.to_string(),
        content_type: content_type.map(ToOwned::to_owned),
        signed_headers,
        authorization,
    })
}

pub fn sign_list_objects_v2(
    cfg: &S3BackupConfig,
    prefix: &str,
    continuation_token: Option<&str>,
    max_keys: &str,
    now: DateTime<Utc>,
) -> Result<SignedS3Request, String> {
    let mut query: Vec<(&str, &str)> = vec![("list-type", "2"), ("max-keys", max_keys)];
    if !prefix.is_empty() {
        query.push(("prefix", prefix));
    }
    if let Some(token) = continuation_token {
        query.push(("continuation-token", token));
    }
    sign_s3_request(
        cfg,
        "GET",
        S3Target::BucketRoot,
        &query,
        EMPTY_PAYLOAD_SHA256,
        None,
        now,
    )
}

pub fn sign_get_object(
    cfg: &S3BackupConfig,
    object_key: &str,
    now: DateTime<Utc>,
) -> Result<SignedS3Request, String> {
    sign_s3_request(
        cfg,
        "GET",
        S3Target::ObjectKey(object_key),
        &[],
        EMPTY_PAYLOAD_SHA256,
        None,
        now,
    )
}

pub fn sign_put_object(
    cfg: &S3BackupConfig,
    object_key: &str,
    payload_sha256_hex: &str,
    content_type: Option<&str>,
    now: DateTime<Utc>,
) -> Result<SignedS3Request, String> {
    sign_s3_request(
        cfg,
        "PUT",
        S3Target::ObjectKey(object_key),
        &[],
        payload_sha256_hex,
        content_type,
        now,
    )
}

pub fn sign_delete_object(
    cfg: &S3BackupConfig,
    object_key: &str,
    now: DateTime<Utc>,
) -> Result<SignedS3Request, String> {
    sign_s3_request(
        cfg,
        "DELETE",
        S3Target::ObjectKey(object_key),
        &[],
        EMPTY_PAYLOAD_SHA256,
        None,
        now,
    )
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3RawObject {
    pub key: String,
    pub bytes: u64,
    pub last_modified: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct S3ListPage {
    pub objects: Vec<S3RawObject>,
    pub is_truncated: bool,
    pub next_continuation_token: Option<String>,
}

fn xml_local_name(raw_name: &str) -> &str {
    raw_name.rsplit(':').next().unwrap_or(raw_name)
}

/// Single-pass XML entity unescaping (`&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;`, `&#...;`, `&#x...;`).
/// Never double-unescapes and rejects NUL or unknown entities.
pub fn unescape_xml_entities(input: &str) -> Result<String, String> {
    if !input.contains('&') {
        return Ok(input.to_string());
    }
    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            let search_end = (i + 16).min(bytes.len());
            let Some(rel_semi) = bytes[i + 1..search_end].iter().position(|&b| b == b';') else {
                return Err("Malformed XML entity in S3 response".to_string());
            };
            let entity = &input[i + 1..i + 1 + rel_semi];
            let decoded = match entity {
                "amp" => '&',
                "lt" => '<',
                "gt" => '>',
                "quot" => '"',
                "apos" => '\'',
                other if other.starts_with("#x") || other.starts_with("#X") => {
                    let hex_digits = &other[2..];
                    if hex_digits.is_empty() {
                        return Err("Malformed numeric XML entity in S3 response".to_string());
                    }
                    let cp = u32::from_str_radix(hex_digits, 16)
                        .map_err(|_| "Invalid hex XML entity in S3 response".to_string())?;
                    if cp == 0 {
                        return Err("NUL character entity forbidden in S3 XML response".to_string());
                    }
                    char::from_u32(cp)
                        .ok_or_else(|| "Invalid Unicode XML entity in S3 response".to_string())?
                }
                other if other.starts_with('#') => {
                    let dec_digits = &other[1..];
                    if dec_digits.is_empty() {
                        return Err("Malformed numeric XML entity in S3 response".to_string());
                    }
                    let cp = dec_digits
                        .parse::<u32>()
                        .map_err(|_| "Invalid decimal XML entity in S3 response".to_string())?;
                    if cp == 0 {
                        return Err("NUL character entity forbidden in S3 XML response".to_string());
                    }
                    char::from_u32(cp)
                        .ok_or_else(|| "Invalid Unicode XML entity in S3 response".to_string())?
                }
                _ => return Err("Unsupported XML entity in S3 response".to_string()),
            };
            out.push(decoded);
            i += rel_semi + 2;
        } else {
            let ch = input[i..]
                .chars()
                .next()
                .ok_or_else(|| "Invalid UTF-8 in S3 XML response".to_string())?;
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    Ok(out)
}

fn find_tag_end(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        match quote {
            Some(q) => {
                if b == q {
                    quote = None;
                }
            }
            None => match b {
                b'"' | b'\'' => quote = Some(b),
                b'>' => return Some(i),
                _ => {}
            },
        }
        i += 1;
    }
    None
}

#[derive(Default)]
struct RawObjBuilder {
    key: Option<String>,
    bytes: u64,
    last_modified: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    None,
    IsTruncated,
    NextContinuationToken,
    ObjectKey,
    ObjectSize,
    ObjectLastModified,
}

/// Safe zero-dependency XML parser for S3 `ListObjectsV2` (`ListBucketResult`) responses.
/// Rejects DTD/ENTITY declarations, enforces bounded element depth, and handles namespaces,
/// attributes, CDATA, comments, self-closing tags, and single-pass XML entity unescaping.
pub fn parse_list_objects_v2_xml(xml: &str) -> Result<S3ListPage, String> {
    let input = xml.strip_prefix('\u{feff}').unwrap_or(xml);
    let bytes = input.as_bytes();
    let mut i = 0;

    let mut stack: Vec<String> = Vec::new();
    let mut saw_root = false;
    let mut is_truncated = false;
    let mut next_continuation_token: Option<String> = None;
    let mut objects: Vec<S3RawObject> = Vec::new();
    let mut current_obj: Option<RawObjBuilder> = None;
    let mut active_field = ActiveField::None;
    let mut field_buf = String::new();

    while i < bytes.len() {
        if bytes[i] == b'<' {
            // Comments: <!-- ... -->
            if input[i..].starts_with("<!--") {
                let Some(rel_end) = input[i + 4..].find("-->") else {
                    return Err("Unterminated XML comment in S3 response".to_string());
                };
                i = i + 4 + rel_end + 3;
                continue;
            }
            // CDATA: <![CDATA[ ... ]]>
            if input[i..].starts_with("<![CDATA[") {
                let Some(rel_end) = input[i + 9..].find("]]>") else {
                    return Err("Unterminated CDATA section in S3 response".to_string());
                };
                if active_field != ActiveField::None {
                    field_buf.push_str(&input[i + 9..i + 9 + rel_end]);
                }
                i = i + 9 + rel_end + 3;
                continue;
            }
            // Processing instructions: <? ... ?>
            if input[i..].starts_with("<?") {
                let Some(rel_end) = input[i + 2..].find("?>") else {
                    return Err("Unterminated XML declaration in S3 response".to_string());
                };
                i = i + 2 + rel_end + 2;
                continue;
            }
            // Reject DTD / ENTITY declarations (XXE defense-in-depth).
            if input[i..].starts_with("<!") {
                return Err("XML declarations are not permitted in S3 response".to_string());
            }

            let Some(end) = find_tag_end(bytes, i + 1) else {
                return Err("Unterminated XML tag in S3 response".to_string());
            };
            let inside = input[i + 1..end].trim();
            i = end + 1;

            if inside.is_empty() {
                return Err("Empty XML tag in S3 response".to_string());
            }

            if let Some(close_raw) = inside.strip_prefix('/') {
                let close_name = xml_local_name(close_raw.trim());
                let Some(open_name) = stack.pop() else {
                    return Err("Unexpected closing XML tag in S3 response".to_string());
                };
                if open_name != close_name {
                    return Err("Mismatched XML closing tag in S3 response".to_string());
                }

                match active_field {
                    ActiveField::IsTruncated if stack.len() == 1 => {
                        let raw_flag = field_buf.trim();
                        if raw_flag.eq_ignore_ascii_case("true") {
                            is_truncated = true;
                        } else if raw_flag.eq_ignore_ascii_case("false") {
                            is_truncated = false;
                        } else {
                            return Err(
                                "Invalid IsTruncated boolean in S3 XML response".to_string()
                            );
                        }
                        field_buf.clear();
                        active_field = ActiveField::None;
                    }
                    ActiveField::NextContinuationToken if stack.len() == 1 => {
                        let tok = std::mem::take(&mut field_buf);
                        if !tok.is_empty() {
                            next_continuation_token = Some(tok);
                        }
                        active_field = ActiveField::None;
                    }
                    ActiveField::ObjectKey if stack.len() == 2 => {
                        if let Some(obj) = current_obj.as_mut() {
                            obj.key = Some(std::mem::take(&mut field_buf));
                        } else {
                            field_buf.clear();
                        }
                        active_field = ActiveField::None;
                    }
                    ActiveField::ObjectSize if stack.len() == 2 => {
                        let parsed = field_buf
                            .trim()
                            .parse::<u64>()
                            .map_err(|_| "Invalid object size in S3 XML response".to_string())?;
                        if let Some(obj) = current_obj.as_mut() {
                            obj.bytes = parsed;
                        }
                        field_buf.clear();
                        active_field = ActiveField::None;
                    }
                    ActiveField::ObjectLastModified if stack.len() == 2 => {
                        if let Some(obj) = current_obj.as_mut() {
                            obj.last_modified = field_buf.trim().to_string();
                        }
                        field_buf.clear();
                        active_field = ActiveField::None;
                    }
                    _ => {}
                }

                if stack.len() == 1 && close_name == "Contents" {
                    if let Some(obj) = current_obj.take() {
                        if let Some(key) = obj.key {
                            objects.push(S3RawObject {
                                key,
                                bytes: obj.bytes,
                                last_modified: obj.last_modified,
                            });
                        }
                    }
                }
            } else {
                let (tag_body, self_closing) = match inside.strip_suffix('/') {
                    Some(stripped) => (stripped.trim_end(), true),
                    None => (inside, false),
                };
                let raw_name = tag_body
                    .split(|c: char| c.is_ascii_whitespace())
                    .next()
                    .unwrap_or("");
                let local = xml_local_name(raw_name);
                if local.is_empty() {
                    return Err("Missing XML tag name in S3 response".to_string());
                }

                if stack.is_empty() {
                    if local != "ListBucketResult" {
                        return Err("Unexpected S3 XML root element".to_string());
                    }
                    saw_root = true;
                }

                if self_closing {
                    continue;
                }

                if stack.len() >= MAX_XML_DEPTH {
                    return Err("S3 XML nesting depth exceeded".to_string());
                }
                stack.push(local.to_string());

                if stack.len() == 2 && stack[0] == "ListBucketResult" {
                    match local {
                        "IsTruncated" => {
                            field_buf.clear();
                            active_field = ActiveField::IsTruncated;
                        }
                        "NextContinuationToken" => {
                            field_buf.clear();
                            active_field = ActiveField::NextContinuationToken;
                        }
                        "Contents" => {
                            current_obj = Some(RawObjBuilder::default());
                        }
                        _ => {}
                    }
                } else if stack.len() == 3
                    && stack[0] == "ListBucketResult"
                    && stack[1] == "Contents"
                {
                    match local {
                        "Key" => {
                            field_buf.clear();
                            active_field = ActiveField::ObjectKey;
                        }
                        "Size" => {
                            field_buf.clear();
                            active_field = ActiveField::ObjectSize;
                        }
                        "LastModified" => {
                            field_buf.clear();
                            active_field = ActiveField::ObjectLastModified;
                        }
                        _ => {}
                    }
                }
            }
        } else {
            let next_lt = bytes[i..]
                .iter()
                .position(|&b| b == b'<')
                .map(|rel| i + rel)
                .unwrap_or(bytes.len());
            if active_field != ActiveField::None {
                let decoded = unescape_xml_entities(&input[i..next_lt])?;
                field_buf.push_str(&decoded);
            }
            i = next_lt;
        }
    }

    if !saw_root || !stack.is_empty() {
        return Err("Incomplete S3 XML response".to_string());
    }

    Ok(S3ListPage {
        objects,
        is_truncated,
        next_continuation_token,
    })
}

async fn read_bounded_bytes(
    mut resp: reqwest::Response,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err("Upstream S3 response exceeded size limit".to_string());
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|_| "Failed reading upstream S3 response".to_string())?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err("Upstream S3 response exceeded size limit".to_string());
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

fn compare_s3_backups_newest_first(a: &S3BackupObject, b: &S3BackupObject) -> std::cmp::Ordering {
    let a_dt = DateTime::parse_from_rfc3339(&a.last_modified)
        .ok()
        .map(|dt| dt.with_timezone(&Utc));
    let b_dt = DateTime::parse_from_rfc3339(&b.last_modified)
        .ok()
        .map(|dt| dt.with_timezone(&Utc));
    match (a_dt, b_dt) {
        (Some(adt), Some(bdt)) => bdt.cmp(&adt),
        (Some(_), None) => std::cmp::Ordering::Less,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (None, None) => b.last_modified.cmp(&a.last_modified),
    }
    .then_with(|| b.filename.cmp(&a.filename))
}

/// Belt-and-suspenders guard ensuring retention pruning can NEVER delete anything except
/// regular `mchub-backup-*.sqlite` files directly under `prefix`.
fn prunable_filename_for_key<'a>(prefix: &str, key: &'a str) -> Option<&'a str> {
    let rel = key.strip_prefix(prefix)?;
    if rel.contains('/')
        || rel.contains('\\')
        || rel.contains('\0')
        || rel.contains("..")
        || rel.starts_with(S3_PROBE_PREFIX)
        || is_pre_migration_s3_backup_filename(rel)
    {
        return None;
    }
    if !is_regular_s3_backup_filename(rel) {
        return None;
    }
    Some(rel)
}

struct ListedS3Backups {
    prefix: String,
    backups: Vec<S3BackupObject>,
    pre_migration_backups: Vec<S3BackupObject>,
    truncated: bool,
}

async fn fetch_s3_backups_listing(
    state: &AppState,
    cfg: &S3BackupConfig,
) -> Result<ListedS3Backups, String> {
    let prefix = effective_prefix(cfg)?;
    let mut backups: Vec<S3BackupObject> = Vec::new();
    let mut pre_migration_backups: Vec<S3BackupObject> = Vec::new();
    let mut continuation: Option<String> = None;
    let mut seen_tokens: HashSet<String> = HashSet::new();
    let mut truncated = false;
    let mut total_collected = 0usize;

    for page_idx in 0..MAX_S3_LIST_PAGES {
        let signed = sign_list_objects_v2(
            cfg,
            &prefix,
            continuation.as_deref(),
            S3_LIST_MAX_KEYS,
            Utc::now(),
        )?;

        let resp = state
            .s3_http
            .get(&signed.url)
            .header(reqwest::header::HOST, &signed.host)
            .header("x-amz-content-sha256", &signed.payload_sha256)
            .header("x-amz-date", &signed.amz_date)
            .header(reqwest::header::AUTHORIZATION, &signed.authorization)
            .send()
            .await
            .map_err(|e| {
                warn!(
                    bucket = %cfg.bucket,
                    error = %e.without_url(),
                    "Failed to reach off-site S3 storage for ListObjectsV2"
                );
                "Could not reach off-site S3 storage.".to_string()
            })?;

        if !resp.status().is_success() {
            let code = resp.status().as_u16();
            warn!(
                bucket = %cfg.bucket,
                status = code,
                "Off-site S3 ListObjectsV2 returned error status"
            );
            return Err(format!(
                "Off-site S3 storage returned HTTP {code} while listing backups."
            ));
        }

        let raw_bytes = read_bounded_bytes(resp, MAX_S3_LIST_RESPONSE_BYTES).await?;
        let xml_text = std::str::from_utf8(&raw_bytes)
            .map_err(|_| "Off-site S3 returned non-UTF-8 XML response.".to_string())?;
        let page = parse_list_objects_v2_xml(xml_text)?;

        for obj in page.objects {
            let Some(rel) = obj.key.strip_prefix(&prefix) else {
                continue;
            };
            if rel.contains('/') || rel.contains('\\') || rel.contains('\0') || rel.contains("..") {
                continue;
            }
            let is_regular = is_regular_s3_backup_filename(rel);
            let is_pre_mig = !is_regular && is_pre_migration_s3_backup_filename(rel);
            if !is_regular && !is_pre_mig {
                continue;
            }
            if total_collected >= MAX_S3_LIST_OBJECTS {
                truncated = true;
                break;
            }
            total_collected += 1;
            let entry = S3BackupObject {
                filename: rel.to_string(),
                key: obj.key,
                bytes: obj.bytes,
                last_modified: obj.last_modified,
                is_pre_migration: is_pre_mig,
            };
            if is_pre_mig {
                pre_migration_backups.push(entry);
            } else {
                backups.push(entry);
            }
        }

        if truncated {
            break;
        }
        if !page.is_truncated {
            break;
        }
        if page_idx + 1 >= MAX_S3_LIST_PAGES {
            truncated = true;
            break;
        }
        let Some(next_tok) = page.next_continuation_token else {
            truncated = true;
            break;
        };
        if !seen_tokens.insert(next_tok.clone()) {
            truncated = true;
            break;
        }
        continuation = Some(next_tok);
    }

    backups.sort_by(compare_s3_backups_newest_first);
    pre_migration_backups.sort_by(compare_s3_backups_newest_first);

    Ok(ListedS3Backups {
        prefix,
        backups,
        pre_migration_backups,
        truncated,
    })
}

async fn send_s3_delete(
    state: &AppState,
    cfg: &S3BackupConfig,
    object_key: &str,
) -> Result<(), String> {
    let signed = sign_delete_object(cfg, object_key, Utc::now())?;
    let resp = state
        .s3_http
        .delete(&signed.url)
        .header(reqwest::header::HOST, &signed.host)
        .header("x-amz-content-sha256", &signed.payload_sha256)
        .header("x-amz-date", &signed.amz_date)
        .header(reqwest::header::AUTHORIZATION, &signed.authorization)
        .send()
        .await
        .map_err(|e| {
            warn!(
                bucket = %cfg.bucket,
                error = %e.without_url(),
                "Failed to reach off-site S3 storage for DeleteObject"
            );
            "network error".to_string()
        })?;

    if !resp.status().is_success() {
        let code = resp.status().as_u16();
        warn!(
            bucket = %cfg.bucket,
            status = code,
            "Off-site S3 DeleteObject returned error status"
        );
        return Err(format!("HTTP {code}"));
    }
    Ok(())
}

async fn record_s3_ops_audit(
    db: crate::db::Db,
    actor: Option<UserSummary>,
    action: &'static str,
    target_id: String,
    summary: String,
    metadata: serde_json::Value,
) {
    let result = tokio::task::spawn_blocking(move || {
        db.record_audit(
            actor.as_ref(),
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
            warn!(action, error = %err, "Failed to record audit entry for S3 backup operation");
        }
        Err(err) => {
            warn!(action, error = %err, "Audit task failed for S3 backup operation");
        }
    }
}

async fn prune_s3_backups_with_cfg(
    state: &AppState,
    cfg: &S3BackupConfig,
    actor: Option<UserSummary>,
    always_audit: bool,
) -> Result<S3PruneResponse, String> {
    let retain_count = state.config.backup_s3_retain_count.max(1);
    let listed = fetch_s3_backups_listing(state, cfg).await?;

    if listed.truncated {
        return Err(
            "Refusing to prune off-site backups because the remote listing was truncated."
                .to_string(),
        );
    }

    // Re-filter strictly to prunable regular backups under `listed.prefix`,
    // deduplicating keys and refusing to prune if any timestamp is unparseable.
    let mut seen_keys = HashSet::new();
    let mut regular: Vec<S3BackupObject> = listed
        .backups
        .into_iter()
        .filter(|obj| {
            !obj.is_pre_migration
                && prunable_filename_for_key(&listed.prefix, &obj.key)
                    == Some(obj.filename.as_str())
                && seen_keys.insert(obj.key.clone())
        })
        .collect();
    if regular
        .iter()
        .any(|obj| DateTime::parse_from_rfc3339(&obj.last_modified).is_err())
    {
        return Err(
            "Refusing to prune off-site backups: remote listing contained an invalid LastModified timestamp."
                .to_string(),
        );
    }
    regular.sort_by(compare_s3_backups_newest_first);

    let total_regular = regular.len();
    let mut deleted = Vec::new();
    let mut failed_count = 0usize;

    for candidate in regular.into_iter().skip(retain_count) {
        // Second defense-in-depth invariant check right before issuing DELETE.
        let Some(verified_name) = prunable_filename_for_key(&listed.prefix, &candidate.key) else {
            continue;
        };
        if verified_name != candidate.filename {
            continue;
        }
        match send_s3_delete(state, cfg, &candidate.key).await {
            Ok(()) => {
                deleted.push(candidate.filename);
            }
            Err(err) => {
                failed_count += 1;
                warn!(
                    bucket = %cfg.bucket,
                    filename = %candidate.filename,
                    reason = %err,
                    "Failed to delete expired off-site S3 backup"
                );
            }
        }
    }

    let kept_count = total_regular.saturating_sub(deleted.len());
    let ok = failed_count == 0;

    if always_audit || !deleted.is_empty() || failed_count > 0 {
        let summary = if failed_count > 0 {
            format!(
                "Pruned {} off-site S3 backup(s) from bucket {} (kept {}, retain {}, {} failed)",
                deleted.len(),
                cfg.bucket,
                kept_count,
                retain_count,
                failed_count
            )
        } else {
            format!(
                "Pruned {} off-site S3 backup(s) from bucket {} (kept {}, retain {})",
                deleted.len(),
                cfg.bucket,
                kept_count,
                retain_count
            )
        };
        let metadata = json!({
            "bucket": cfg.bucket,
            "retain_count": retain_count,
            "deleted_count": deleted.len(),
            "kept_count": kept_count,
            "failed_count": failed_count,
        });
        record_s3_ops_audit(
            state.db.clone(),
            actor,
            "backup_s3_pruned",
            cfg.bucket.clone(),
            summary,
            metadata,
        )
        .await;
    }

    Ok(S3PruneResponse {
        ok,
        retain_count,
        deleted,
        kept_count,
        failed_count,
    })
}

/// Automatically enforces `MCHUB_BACKUP_S3_RETAIN_COUNT` after scheduled/manual S3 uploads.
/// Only prunes regular `mchub-backup-*.sqlite` files directly under `cfg.prefix`; never touches
/// `pre-migration-*.sqlite`, `.mchub-probe-*`, nested paths, or keys outside `cfg.prefix`.
pub async fn prune_s3_backups_if_configured(state: &AppState) {
    let Some(cfg) = state.config.backup_s3.clone() else {
        return;
    };
    match prune_s3_backups_with_cfg(state, &cfg, None, false).await {
        Ok(res) => {
            if !res.deleted.is_empty() || res.failed_count > 0 {
                info!(
                    bucket = %cfg.bucket,
                    deleted = res.deleted.len(),
                    kept = res.kept_count,
                    failed = res.failed_count,
                    retain_count = res.retain_count,
                    "Completed off-site S3 backup retention pass"
                );
            }
        }
        Err(err) => {
            warn!(
                bucket = %cfg.bucket,
                error = %err,
                "Off-site S3 backup retention pass failed"
            );
        }
    }
}

async fn list_s3_backups(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
) -> ApiResult<Json<S3BackupsListResponse>> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;

    let retain_count = state.config.backup_s3_retain_count.max(1);
    let Some(cfg) = state.config.backup_s3.clone() else {
        return Ok(Json(S3BackupsListResponse {
            configured: false,
            bucket: None,
            prefix: None,
            region: None,
            retain_count,
            backups: Vec::new(),
            pre_migration_backups: Vec::new(),
            truncated: None,
        }));
    };

    let listed = fetch_s3_backups_listing(&state, &cfg)
        .await
        .map_err(ApiError::BadGateway)?;

    Ok(Json(S3BackupsListResponse {
        configured: true,
        bucket: Some(cfg.bucket),
        prefix: Some(listed.prefix),
        region: Some(cfg.region),
        retain_count,
        backups: listed.backups,
        pre_migration_backups: listed.pre_migration_backups,
        truncated: listed.truncated.then_some(true),
    }))
}

async fn test_s3_connection(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
) -> ApiResult<Json<S3ProbeResponse>> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let rate_key = format!(
        "{}\0{}",
        state.config.data_dir.display(),
        auth.session.user.id
    );
    if let Err(retry_after) = s3_probe_limiter().check_and_record(&rate_key) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many S3 connection tests. Try again in {retry_after}s."
        )));
    }

    let Some(cfg) = state.config.backup_s3.clone() else {
        return Err(ApiError::BadRequest(
            "Off-site S3 backups are not configured.".into(),
        ));
    };

    let prefix = effective_prefix(&cfg).map_err(ApiError::BadRequest)?;
    let started = Instant::now();
    let probe_id = uuid::Uuid::new_v4();
    let probe_key = format!("{prefix}{S3_PROBE_PREFIX}{probe_id}");
    let sentinel_payload = format!("mchub-s3-probe:{probe_id}");
    let payload_bytes = sentinel_payload.as_bytes();
    let payload_sha256 = hex::encode(Sha256::digest(payload_bytes));

    // Step 1: PUT probe sentinel.
    let put_signed = sign_put_object(
        &cfg,
        &probe_key,
        &payload_sha256,
        Some(S3_PROBE_CONTENT_TYPE),
        Utc::now(),
    )
    .map_err(ApiError::BadRequest)?;

    let put_outcome = state
        .s3_http
        .put(&put_signed.url)
        .header(reqwest::header::CONTENT_TYPE, S3_PROBE_CONTENT_TYPE)
        .header(reqwest::header::CONTENT_LENGTH, payload_bytes.len())
        .header(reqwest::header::HOST, &put_signed.host)
        .header("x-amz-content-sha256", &put_signed.payload_sha256)
        .header("x-amz-date", &put_signed.amz_date)
        .header(reqwest::header::AUTHORIZATION, &put_signed.authorization)
        .body(payload_bytes.to_vec())
        .send()
        .await;

    let put_failure = match put_outcome {
        Ok(resp) if resp.status().is_success() => None,
        Ok(resp) => {
            let code = resp.status().as_u16();
            warn!(
                bucket = %cfg.bucket,
                status = code,
                "Off-site S3 probe PutObject failed"
            );
            Some(format!(
                "S3 write probe failed (HTTP {code}). Check bucket name, region, credentials, and PutObject permission."
            ))
        }
        Err(err) => {
            warn!(
                bucket = %cfg.bucket,
                error = %err.without_url(),
                "Off-site S3 probe PutObject transport error"
            );
            Some("Could not reach the configured S3 endpoint. Verify endpoint URL and network connectivity.".to_string())
        }
    };

    if let Some(message) = put_failure {
        let latency_ms = started.elapsed().as_millis() as u64;
        let summary = format!(
            "S3 connection test failed for bucket {}: {message}",
            cfg.bucket
        );
        record_s3_ops_audit(
            state.db.clone(),
            Some(auth.session.user),
            "backup_s3_tested",
            cfg.bucket.clone(),
            summary,
            json!({
                "bucket": cfg.bucket,
                "ok": false,
                "latency_ms": latency_ms,
                "stage": "put",
            }),
        )
        .await;
        return Ok(Json(S3ProbeResponse {
            ok: false,
            latency_ms,
            message,
        }));
    }

    // Step 2: GET probe sentinel and verify payload matches exactly.
    let get_failure: Option<String> = match sign_get_object(&cfg, &probe_key, Utc::now()) {
        Ok(get_signed) => match state
            .s3_http
            .get(&get_signed.url)
            .header(reqwest::header::HOST, &get_signed.host)
            .header("x-amz-content-sha256", &get_signed.payload_sha256)
            .header("x-amz-date", &get_signed.amz_date)
            .header(reqwest::header::AUTHORIZATION, &get_signed.authorization)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                match read_bounded_bytes(resp, MAX_S3_PROBE_READ_BYTES).await {
                    Ok(body) if body == payload_bytes => None,
                    Ok(_) => Some("read-back payload mismatch".to_string()),
                    Err(_) => Some("failed reading probe response".to_string()),
                }
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                warn!(
                    bucket = %cfg.bucket,
                    status = code,
                    "Off-site S3 probe GetObject failed"
                );
                Some(format!("HTTP {code}"))
            }
            Err(err) => {
                warn!(
                    bucket = %cfg.bucket,
                    error = %err.without_url(),
                    "Off-site S3 probe GetObject transport error"
                );
                Some("network error".to_string())
            }
        },
        Err(_) => Some("request signing failed".to_string()),
    };

    // Step 3: ALWAYS attempt DELETE cleanup of the sentinel object, even if GET failed.
    let delete_result = send_s3_delete(&state, &cfg, &probe_key).await;
    let latency_ms = started.elapsed().as_millis() as u64;

    let (ok, message, stage) = match (get_failure, delete_result) {
        (None, Ok(())) => (
            true,
            "S3 connection verified (write, read, and cleanup succeeded).".to_string(),
            "ok",
        ),
        (Some(get_err), Ok(())) => (
            false,
            format!("S3 read-back probe failed ({get_err}); probe object cleaned up."),
            "get",
        ),
        (Some(get_err), Err(del_err)) => (
            false,
            format!("S3 read-back probe failed ({get_err}); cleanup delete also failed ({del_err})."),
            "get_and_delete",
        ),
        (None, Err(del_err)) => (
            false,
            format!("S3 write and read succeeded, but cleanup delete failed ({del_err}). Check DeleteObject permission."),
            "delete",
        ),
    };

    let summary = if ok {
        format!(
            "S3 connection test succeeded for bucket {} ({latency_ms} ms)",
            cfg.bucket
        )
    } else {
        format!(
            "S3 connection test failed for bucket {} ({latency_ms} ms): {message}",
            cfg.bucket
        )
    };
    record_s3_ops_audit(
        state.db.clone(),
        Some(auth.session.user),
        "backup_s3_tested",
        cfg.bucket.clone(),
        summary,
        json!({
            "bucket": cfg.bucket,
            "ok": ok,
            "latency_ms": latency_ms,
            "stage": stage,
        }),
    )
    .await;

    Ok(Json(S3ProbeResponse {
        ok,
        latency_ms,
        message,
    }))
}

async fn prune_s3_backups(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    headers: HeaderMap,
    remote: auth::OptionalConnectInfo,
) -> ApiResult<Json<S3PruneResponse>> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;
    auth::verify_csrf_origin_for_peer(&state.config, &headers, remote.0)?;

    let rate_key = format!(
        "{}\0{}",
        state.config.data_dir.display(),
        auth.session.user.id
    );
    if let Err(retry_after) = s3_prune_limiter().check_and_record(&rate_key) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many off-site backup prune requests. Try again in {retry_after}s."
        )));
    }

    let Some(cfg) = state.config.backup_s3.clone() else {
        return Err(ApiError::BadRequest(
            "Off-site S3 backups are not configured.".into(),
        ));
    };

    let result = prune_s3_backups_with_cfg(&state, &cfg, Some(auth.session.user), true)
        .await
        .map_err(ApiError::BadGateway)?;

    Ok(Json(result))
}

async fn download_s3_backup(
    State(state): State<Arc<AppState>>,
    mut auth: AuthUser,
    Path(name): Path<String>,
) -> ApiResult<Response> {
    crate::admin::require_admin_revalidated(&state, &mut auth).await?;

    let rate_key = format!(
        "{}\0{}",
        state.config.data_dir.display(),
        auth.session.user.id
    );
    if let Err(retry_after) = s3_download_limiter().check_and_record(&rate_key) {
        return Err(ApiError::TooManyRequests(format!(
            "Too many off-site backup download requests. Try again in {retry_after}s."
        )));
    }

    if !is_valid_s3_backup_filename(&name) {
        return Err(ApiError::BadRequest("Invalid backup filename".into()));
    }

    let Some(cfg) = state.config.backup_s3.clone() else {
        return Err(ApiError::BadRequest(
            "Off-site S3 backups are not configured.".into(),
        ));
    };

    let prefix = effective_prefix(&cfg).map_err(ApiError::BadRequest)?;
    let object_key = format!("{prefix}{name}");
    let signed = sign_get_object(&cfg, &object_key, Utc::now()).map_err(ApiError::BadRequest)?;

    let upstream = state
        .s3_http
        .get(&signed.url)
        .header(reqwest::header::HOST, &signed.host)
        .header("x-amz-content-sha256", &signed.payload_sha256)
        .header("x-amz-date", &signed.amz_date)
        .header(reqwest::header::AUTHORIZATION, &signed.authorization)
        .send()
        .await
        .map_err(|e| {
            warn!(
                bucket = %cfg.bucket,
                filename = %name,
                error = %e.without_url(),
                "Failed to reach off-site S3 storage for GetObject download"
            );
            ApiError::BadGateway("Could not reach off-site S3 storage.".into())
        })?;

    if upstream.status() == StatusCode::NOT_FOUND {
        return Err(ApiError::NotFound("Off-site backup not found".into()));
    }
    if !upstream.status().is_success() {
        let code = upstream.status().as_u16();
        warn!(
            bucket = %cfg.bucket,
            filename = %name,
            status = code,
            "Off-site S3 GetObject download returned error status"
        );
        return Err(ApiError::BadGateway(format!(
            "Failed to download off-site backup (upstream returned HTTP {code})."
        )));
    }

    let content_length = if upstream
        .headers()
        .get(reqwest::header::CONTENT_ENCODING)
        .is_none()
    {
        upstream.content_length()
    } else {
        None
    };

    let summary = format!(
        "Downloaded off-site S3 backup {name} from bucket {}",
        cfg.bucket
    );
    record_s3_ops_audit(
        state.db.clone(),
        Some(auth.session.user),
        "backup_s3_downloaded",
        name.clone(),
        summary,
        json!({
            "bucket": cfg.bucket,
            "key": object_key,
        }),
    )
    .await;

    let stream = upstream
        .bytes_stream()
        .map(|chunk| chunk.map_err(|_| std::io::Error::other("Upstream S3 stream error")));

    let disposition = format!("attachment; filename=\"{name}\"");
    let mut resp = (StatusCode::OK, Body::from_stream(stream)).into_response();
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(S3_DOWNLOAD_CONTENT_TYPE),
    );
    resp.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_str(&disposition)
            .map_err(|e| ApiError::Internal(format!("Invalid Content-Disposition header: {e}")))?,
    );
    if let Some(len) = content_length {
        if let Ok(len_val) = HeaderValue::from_str(&len.to_string()) {
            resp.headers_mut().insert(header::CONTENT_LENGTH, len_val);
        }
    }
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::sign_s3_put;
    use chrono::TimeZone;

    fn sample_cfg(endpoint: &str, path_style: bool) -> S3BackupConfig {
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

    #[test]
    fn sign_put_object_matches_backup_sign_s3_put_byte_for_byte() {
        let now = Utc
            .with_ymd_and_hms(2026, 4, 15, 12, 34, 56)
            .single()
            .expect("valid timestamp");
        let payload_sha256 = hex::encode(Sha256::digest(b"sqlite-test-payload"));

        let path_cfg = sample_cfg("https://minio.example.com:9000/s3/", true);
        let key = "nightly/mchub backup+1~ok_2-3.sqlite";
        let expected = sign_s3_put(&path_cfg, key, &payload_sha256, now).expect("backup sign");
        let actual = sign_put_object(
            &path_cfg,
            key,
            &payload_sha256,
            Some("application/vnd.sqlite3"),
            now,
        )
        .expect("s3_ops sign");
        assert_eq!(actual.url, expected.url);
        assert_eq!(actual.host, expected.host);
        assert_eq!(actual.amz_date, expected.amz_date);
        assert_eq!(actual.authorization, expected.authorization);

        let mut vhost_cfg = sample_cfg("https://s3.eu-central-1.amazonaws.com:443", false);
        vhost_cfg.bucket = "mchub-prod".to_string();
        vhost_cfg.region = "eu-central-1".to_string();
        let vhost_key = "mchub-backups/mchub-backup-20260415-123456-abc123.sqlite";
        let expected_v =
            sign_s3_put(&vhost_cfg, vhost_key, &payload_sha256, now).expect("vhost backup sign");
        let actual_v = sign_put_object(
            &vhost_cfg,
            vhost_key,
            &payload_sha256,
            Some("application/vnd.sqlite3"),
            now,
        )
        .expect("vhost s3_ops sign");
        assert_eq!(actual_v.url, expected_v.url);
        assert_eq!(actual_v.authorization, expected_v.authorization);
    }

    #[test]
    fn signed_request_debug_redacts_authorization_and_secrets() {
        let now = Utc
            .with_ymd_and_hms(2026, 4, 15, 12, 34, 56)
            .single()
            .expect("valid timestamp");
        let cfg = sample_cfg("https://minio.example.com:9000", true);
        let signed =
            sign_list_objects_v2(&cfg, "mchub-backups/", None, "1000", now).expect("sign list");
        let dbg = format!("{signed:?}");
        assert!(!dbg.contains("AKIAIOSFODNN7EXAMPLE"));
        assert!(!dbg.contains("wJalrXUtnFEMI"));
        assert!(!dbg.contains("Signature="));
        assert!(dbg.contains("[REDACTED]"));
    }

    #[test]
    fn xml_parser_handles_entities_namespaces_cdata_and_rejects_dtd() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- comment -->
<s3:ListBucketResult xmlns:s3="http://s3.amazonaws.com/doc/2006-03-01/">
  <s3:Name>mchub-backups</s3:Name>
  <s3:Prefix/>
  <s3:IsTruncated>true</s3:IsTruncated>
  <s3:NextContinuationToken>tok/1+2=3&amp;4</s3:NextContinuationToken>
  <s3:Contents>
    <s3:Key>mchub-backups/mchub-backup-20260415-120000-a1b2c3.sqlite</s3:Key>
    <s3:LastModified>2026-04-15T12:00:00.000Z</s3:LastModified>
    <s3:Size>2048</s3:Size>
  </s3:Contents>
  <s3:Contents>
    <s3:Key><![CDATA[mchub-backups/a&b]]>&amp;lt;&#x2D;1</s3:Key>
    <s3:LastModified>2026-04-14T12:00:00.000Z</s3:LastModified>
    <s3:Size>512</s3:Size>
  </s3:Contents>
</s3:ListBucketResult>"#;

        let page = parse_list_objects_v2_xml(xml).expect("parse list xml");
        assert!(page.is_truncated);
        assert_eq!(page.next_continuation_token.as_deref(), Some("tok/1+2=3&4"));
        assert_eq!(page.objects.len(), 2);
        assert_eq!(
            page.objects[0].key,
            "mchub-backups/mchub-backup-20260415-120000-a1b2c3.sqlite"
        );
        assert_eq!(page.objects[0].bytes, 2048);
        assert_eq!(page.objects[0].last_modified, "2026-04-15T12:00:00.000Z");
        // Verifies single-pass unescaping: `&amp;lt;` becomes `&lt;` (NOT `<`) and `&#x2D;` becomes `-`.
        assert_eq!(page.objects[1].key, "mchub-backups/a&b&lt;-1");

        let xxe = r#"<?xml version="1.0"?><!DOCTYPE foo [<!ENTITY xxe SYSTEM "file:///etc/passwd">]><ListBucketResult/>"#;
        assert!(parse_list_objects_v2_xml(xxe).is_err());

        let err_xml =
            r#"<Error><Code>AccessDenied</Code><Message>Sensitive detail</Message></Error>"#;
        let err = parse_list_objects_v2_xml(err_xml).unwrap_err();
        assert!(!err.contains("Sensitive detail"));
    }

    #[test]
    fn prunable_key_guard_protects_pre_migration_probes_nested_and_foreign_prefixes() {
        let prefix = "mchub-backups/";
        assert_eq!(
            prunable_filename_for_key(
                prefix,
                "mchub-backups/mchub-backup-20260415-120000-abc123.sqlite"
            ),
            Some("mchub-backup-20260415-120000-abc123.sqlite")
        );
        for protected in [
            "mchub-backups/pre-migration-v11-to-v12-20260415-120000-abc123.sqlite",
            "mchub-backups/.mchub-probe-550e8400-e29b-41d4-a716-446655440000",
            "mchub-backups/nested/mchub-backup-20260415-120000-abc123.sqlite",
            "other-prefix/mchub-backup-20260415-120000-abc123.sqlite",
            "mchub-backup-20260415-120000-abc123.sqlite",
            "mchub-backups/mchub-backup-../escape.sqlite",
            "mchub-backups/notes.txt",
        ] {
            assert_eq!(
                prunable_filename_for_key(prefix, protected),
                None,
                "key '{protected}' must NEVER be prunable"
            );
        }
    }
}
