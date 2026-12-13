use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::UpdateChannel;
use reqwest::header::{
    HeaderMap, HeaderName, HeaderValue, ACCEPT, AUTHORIZATION, ETAG, IF_NONE_MATCH, LOCATION,
    RETRY_AFTER,
};
use reqwest::StatusCode;
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::Path;
use std::time::Duration as StdDuration;
use tokio::io::AsyncWriteExt;
use url::{Origin, Url};

use super::version::{
    build_download_url, is_valid_repo_slug, is_valid_sha256_hex, parse_release_tag,
    verify_sha256_hex, GitHubRelease,
};

pub const MAX_RELEASES_JSON_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_TEXT_ASSET_BYTES: usize = 64 * 1024;
pub const MAX_TARBALL_BYTES: u64 = 128 * 1024 * 1024;
pub const MAX_REDIRECTS: usize = 5;
pub const ALLOWED_GITHUB_HOSTS: &[&str] = &[
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

const GITHUB_API_ACCEPT: &str = "application/vnd.github+json";
const GITHUB_API_VERSION_HEADER: &str = "x-github-api-version";
const GITHUB_API_VERSION_VALUE: &str = "2022-11-28";
const OCTET_STREAM_ACCEPT: &str = "application/octet-stream";
const MAX_ASSET_NAME_LEN: usize = 128;
const MAX_ETAG_LEN: usize = 256;
const MAX_PREALLOC_BYTES: usize = 64 * 1024;
const MIN_RETRY_AFTER_SECS: i64 = 60;
const MAX_RETRY_AFTER_SECS: i64 = 24 * 60 * 60;

fn is_loopback_host(host_lower: &str) -> bool {
    matches!(host_lower, "127.0.0.1" | "localhost" | "[::1]")
}

fn is_valid_asset_name(raw: &str) -> bool {
    !raw.is_empty()
        && raw.len() <= MAX_ASSET_NAME_LEN
        && raw != "."
        && !raw.contains("..")
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn validate_url_policy(
    name: &str,
    url: &Url,
    allow_insecure_loopback: bool,
    allow_query: bool,
) -> Result<(), String> {
    if !url.username().is_empty() || url.password().is_some() {
        return Err(format!("{name} must not contain embedded credentials"));
    }
    if !allow_query && url.query().is_some() {
        return Err(format!("{name} must not contain a query string"));
    }
    if url.fragment().is_some() {
        return Err(format!("{name} must not contain a URL fragment"));
    }
    let Some(host) = url.host_str() else {
        return Err(format!("{name} must contain a host"));
    };
    let host_lower = host.to_ascii_lowercase();
    if allow_insecure_loopback && url.scheme() == "http" && is_loopback_host(&host_lower) {
        return Ok(());
    }
    if url.scheme() != "https" {
        return Err(format!("{name} must use the https scheme"));
    }
    if !ALLOWED_GITHUB_HOSTS.contains(&host_lower.as_str()) {
        return Err(format!(
            "{name} host '{host_lower}' is not in the allowed GitHub host list"
        ));
    }
    if url.port().is_some() {
        return Err(format!("{name} must use the default HTTPS port"));
    }
    Ok(())
}

/// Validates a configured GitHub API or download base URL and returns its
/// normalized form without a trailing slash.
pub fn validate_github_base_url(
    name: &str,
    raw: &str,
    allow_insecure_loopback: bool,
) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{name} must not be empty"));
    }
    let parsed = Url::parse(trimmed).map_err(|err| format!("{name} is not a valid URL: {err}"))?;
    validate_url_policy(name, &parsed, allow_insecure_loopback, false)?;
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

#[derive(Clone)]
pub struct GitHubClientConfig {
    pub repo: String,
    pub api_base: String,
    pub download_base: String,
    pub token: Option<String>,
    pub allow_insecure_loopback: bool,
}

impl fmt::Debug for GitHubClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubClientConfig")
            .field("repo", &self.repo)
            .field("api_base", &self.api_base)
            .field("download_base", &self.download_base)
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("allow_insecure_loopback", &self.allow_insecure_loopback)
            .finish()
    }
}

#[derive(Debug)]
pub enum GitHubError {
    RateLimited {
        retry_at: Option<String>,
        message: String,
    },
    HttpStatus {
        status: u16,
        message: String,
    },
    TooLarge {
        limit: u64,
    },
    Policy(String),
    Transport(String),
    Parse(String),
}

impl fmt::Display for GitHubError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RateLimited { message, .. } => f.write_str(message),
            Self::HttpStatus { message, .. } => f.write_str(message),
            Self::TooLarge { limit } => {
                write!(f, "GitHub response exceeded maximum size of {limit} bytes")
            }
            Self::Policy(msg) => f.write_str(msg),
            Self::Transport(msg) => f.write_str(msg),
            Self::Parse(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for GitHubError {}

#[derive(Clone, Debug)]
pub enum FetchReleasesResult {
    NotModified {
        etag: Option<String>,
    },
    Fetched {
        releases: Vec<GitHubRelease>,
        etag: Option<String>,
    },
}

#[derive(Clone)]
pub struct GitHubClient {
    cfg: GitHubClientConfig,
    api_origin: Origin,
    auth_header: Option<HeaderValue>,
    http: reqwest::Client,
}

impl fmt::Debug for GitHubClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GitHubClient")
            .field("cfg", &self.cfg)
            .finish()
    }
}

const METADATA_REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(15);
const DOWNLOAD_REQUEST_TIMEOUT: StdDuration = StdDuration::from_secs(300);

impl GitHubClient {
    pub fn new(mut cfg: GitHubClientConfig) -> Result<Self, GitHubError> {
        if !is_valid_repo_slug(&cfg.repo) {
            return Err(GitHubError::Policy(format!(
                "Invalid GitHub repository slug '{}'",
                cfg.repo
            )));
        }
        cfg.api_base =
            validate_github_base_url("api_base", &cfg.api_base, cfg.allow_insecure_loopback)
                .map_err(GitHubError::Policy)?;
        cfg.download_base = validate_github_base_url(
            "download_base",
            &cfg.download_base,
            cfg.allow_insecure_loopback,
        )
        .map_err(GitHubError::Policy)?;
        let api_origin = Url::parse(&cfg.api_base)
            .map_err(|_| GitHubError::Policy("Invalid normalized api_base URL".to_string()))?
            .origin();

        cfg.token = cfg
            .token
            .map(|value| value.trim().to_string())
            .filter(|value| !value.is_empty());
        let auth_header = match &cfg.token {
            Some(token) => {
                let mut value =
                    HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
                        GitHubError::Policy(
                            "GitHub token contains invalid HTTP header characters".to_string(),
                        )
                    })?;
                value.set_sensitive(true);
                Some(value)
            }
            None => None,
        };

        let mut builder = reqwest::Client::builder()
            .connect_timeout(StdDuration::from_secs(10))
            .timeout(StdDuration::from_secs(300))
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(format!("McHub/{}", env!("MCHUB_EFFECTIVE_VERSION")));
        if cfg.allow_insecure_loopback {
            builder = builder.no_proxy();
        }
        let http = builder.build().map_err(|err| {
            GitHubError::Transport(format!(
                "Failed to construct GitHub HTTP client: {}",
                sanitize_transport_error(err, cfg.token.as_deref())
            ))
        })?;

        Ok(Self {
            cfg,
            api_origin,
            auth_header,
            http,
        })
    }

    fn matches_api_origin(&self, url: &Url) -> bool {
        matches!(self.api_origin, Origin::Tuple(..)) && url.origin() == self.api_origin
    }

    async fn send_with_safe_redirects(
        &self,
        initial_url: &str,
        is_api_request: bool,
        accept: &'static str,
        if_none_match: Option<&str>,
        request_timeout: StdDuration,
    ) -> Result<reqwest::Response, GitHubError> {
        let mut current_url = Url::parse(initial_url)
            .map_err(|_| GitHubError::Policy("Invalid GitHub request URL".to_string()))?;
        validate_url_policy(
            "request_url",
            &current_url,
            self.cfg.allow_insecure_loopback,
            true,
        )
        .map_err(GitHubError::Policy)?;

        let mut allow_auth = self.matches_api_origin(&current_url);
        let mut send_api_headers = is_api_request && allow_auth;

        for hop in 0..=MAX_REDIRECTS {
            let mut request = self
                .http
                .get(current_url.clone())
                .timeout(request_timeout)
                .header(ACCEPT, accept);
            if send_api_headers {
                request = request.header(
                    HeaderName::from_static(GITHUB_API_VERSION_HEADER),
                    HeaderValue::from_static(GITHUB_API_VERSION_VALUE),
                );
            }
            if hop == 0 {
                if let Some(etag) = if_none_match.map(str::trim).filter(|s| !s.is_empty()) {
                    if let Ok(value) = HeaderValue::from_str(etag) {
                        request = request.header(IF_NONE_MATCH, value);
                    }
                }
            }
            if allow_auth {
                if let Some(auth) = &self.auth_header {
                    request = request.header(AUTHORIZATION, auth.clone());
                }
            }

            let resp = request.send().await.map_err(|err| {
                GitHubError::Transport(sanitize_transport_error(err, self.cfg.token.as_deref()))
            })?;

            if is_redirect_status(resp.status()) {
                if hop == MAX_REDIRECTS {
                    return Err(GitHubError::Policy(format!(
                        "GitHub request exceeded maximum redirect limit ({MAX_REDIRECTS})"
                    )));
                }
                let location = resp
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .map(str::trim)
                    .filter(|value| !value.is_empty())
                    .ok_or_else(|| {
                        GitHubError::Policy(
                            "GitHub redirect response was missing a valid Location header"
                                .to_string(),
                        )
                    })?;
                let next_url = current_url.join(location).map_err(|_| {
                    GitHubError::Policy(
                        "GitHub redirect Location header was not a valid URL".to_string(),
                    )
                })?;
                if current_url.scheme() == "https" && next_url.scheme() != "https" {
                    return Err(GitHubError::Policy(
                        "Refused redirect downgrade from https to insecure scheme".to_string(),
                    ));
                }
                validate_url_policy(
                    "redirect_url",
                    &next_url,
                    self.cfg.allow_insecure_loopback,
                    true,
                )
                .map_err(GitHubError::Policy)?;
                let same_api_origin = self.matches_api_origin(&next_url);
                allow_auth = allow_auth && same_api_origin;
                send_api_headers = send_api_headers && same_api_origin;
                current_url = next_url;
                continue;
            }

            return Ok(resp);
        }

        Err(GitHubError::Policy(format!(
            "GitHub request exceeded maximum redirect limit ({MAX_REDIRECTS})"
        )))
    }

    pub async fn fetch_releases_for_channel(
        &self,
        channel: UpdateChannel,
        etag: Option<&str>,
    ) -> Result<FetchReleasesResult, GitHubError> {
        match channel {
            UpdateChannel::Stable => {
                let url = format!(
                    "{}/repos/{}/releases/latest",
                    self.cfg.api_base, self.cfg.repo
                );
                let resp = self
                    .send_with_safe_redirects(
                        &url,
                        true,
                        GITHUB_API_ACCEPT,
                        etag,
                        METADATA_REQUEST_TIMEOUT,
                    )
                    .await?;
                match resp.status() {
                    StatusCode::NOT_MODIFIED => Ok(FetchReleasesResult::NotModified {
                        etag: extract_etag(resp.headers())
                            .or_else(|| etag.map(ToString::to_string)),
                    }),
                    StatusCode::NOT_FOUND => Ok(FetchReleasesResult::Fetched {
                        releases: Vec::new(),
                        etag: None,
                    }),
                    StatusCode::OK => {
                        let resp_etag = extract_etag(resp.headers());
                        let body = read_response_bounded(
                            resp,
                            MAX_RELEASES_JSON_BYTES,
                            self.cfg.token.as_deref(),
                        )
                        .await?;
                        let release: GitHubRelease =
                            serde_json::from_slice(&body).map_err(|err| {
                                GitHubError::Parse(format!(
                                    "Failed to parse GitHub latest release JSON: {err}"
                                ))
                            })?;
                        Ok(FetchReleasesResult::Fetched {
                            releases: vec![release],
                            etag: resp_etag,
                        })
                    }
                    _ => Err(error_for_status(&resp)),
                }
            }
            UpdateChannel::Nightly => {
                let url = format!(
                    "{}/repos/{}/releases?per_page=30",
                    self.cfg.api_base, self.cfg.repo
                );
                let resp = self
                    .send_with_safe_redirects(
                        &url,
                        true,
                        GITHUB_API_ACCEPT,
                        etag,
                        METADATA_REQUEST_TIMEOUT,
                    )
                    .await?;
                match resp.status() {
                    StatusCode::NOT_MODIFIED => Ok(FetchReleasesResult::NotModified {
                        etag: extract_etag(resp.headers())
                            .or_else(|| etag.map(ToString::to_string)),
                    }),
                    StatusCode::OK => {
                        let resp_etag = extract_etag(resp.headers());
                        let body = read_response_bounded(
                            resp,
                            MAX_RELEASES_JSON_BYTES,
                            self.cfg.token.as_deref(),
                        )
                        .await?;
                        let mut releases: Vec<GitHubRelease> = serde_json::from_slice(&body)
                            .map_err(|err| {
                                GitHubError::Parse(format!(
                                    "Failed to parse GitHub releases JSON: {err}"
                                ))
                            })?;
                        self.append_latest_stable_best_effort(&mut releases).await?;
                        Ok(FetchReleasesResult::Fetched {
                            releases,
                            etag: resp_etag,
                        })
                    }
                    _ => Err(error_for_status(&resp)),
                }
            }
        }
    }

    async fn append_latest_stable_best_effort(
        &self,
        releases: &mut Vec<GitHubRelease>,
    ) -> Result<(), GitHubError> {
        let latest_url = format!(
            "{}/repos/{}/releases/latest",
            self.cfg.api_base, self.cfg.repo
        );
        let resp = match self
            .send_with_safe_redirects(
                &latest_url,
                true,
                GITHUB_API_ACCEPT,
                None,
                METADATA_REQUEST_TIMEOUT,
            )
            .await
        {
            Ok(resp) => resp,
            Err(err) => {
                tracing::debug!(
                    error = %err,
                    "Ignoring transient error fetching latest release alongside nightly list"
                );
                return Ok(());
            }
        };
        match resp.status() {
            StatusCode::OK => {
                let body = match read_response_bounded(
                    resp,
                    MAX_RELEASES_JSON_BYTES,
                    self.cfg.token.as_deref(),
                )
                .await
                {
                    Ok(body) => body,
                    Err(err) => {
                        tracing::debug!(
                            error = %err,
                            "Ignoring error reading latest release body alongside nightly list"
                        );
                        return Ok(());
                    }
                };
                match serde_json::from_slice::<GitHubRelease>(&body) {
                    Ok(latest) => {
                        if !releases.iter().any(|rel| rel.tag_name == latest.tag_name) {
                            releases.push(latest);
                        }
                    }
                    Err(err) => {
                        tracing::debug!(
                            error = %err,
                            "Ignoring parse error for latest release alongside nightly list"
                        );
                    }
                }
                Ok(())
            }
            StatusCode::NOT_FOUND => Ok(()),
            _ => {
                let err = error_for_status(&resp);
                if matches!(err, GitHubError::RateLimited { .. }) {
                    return Err(err);
                }
                tracing::debug!(
                    error = %err,
                    "Ignoring non-rate-limit status fetching latest release alongside nightly list"
                );
                Ok(())
            }
        }
    }

    pub async fn fetch_release_by_tag_or_list(
        &self,
        tag: &str,
    ) -> Result<Vec<GitHubRelease>, GitHubError> {
        if parse_release_tag(tag).is_none() {
            return Err(GitHubError::Policy(format!("Invalid release tag '{tag}'")));
        }
        let url = format!(
            "{}/repos/{}/releases/tags/{tag}",
            self.cfg.api_base, self.cfg.repo
        );
        let resp = self
            .send_with_safe_redirects(
                &url,
                true,
                GITHUB_API_ACCEPT,
                None,
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        match resp.status() {
            StatusCode::OK => {
                let body =
                    read_response_bounded(resp, MAX_RELEASES_JSON_BYTES, self.cfg.token.as_deref())
                        .await?;
                let release: GitHubRelease = serde_json::from_slice(&body).map_err(|err| {
                    GitHubError::Parse(format!("Failed to parse GitHub release JSON: {err}"))
                })?;
                Ok(vec![release])
            }
            StatusCode::NOT_FOUND => Ok(Vec::new()),
            _ => Err(error_for_status(&resp)),
        }
    }

    pub async fn fetch_bytes_asset_bounded(
        &self,
        tag: &str,
        asset_name: &str,
        max_bytes: usize,
    ) -> Result<Vec<u8>, GitHubError> {
        if parse_release_tag(tag).is_none() {
            return Err(GitHubError::Policy(format!("Invalid release tag '{tag}'")));
        }
        if !is_valid_asset_name(asset_name) {
            return Err(GitHubError::Policy(format!(
                "Invalid release asset name '{asset_name}'"
            )));
        }
        let url = build_download_url(&self.cfg.download_base, &self.cfg.repo, tag, asset_name);
        let resp = self
            .send_with_safe_redirects(
                &url,
                false,
                OCTET_STREAM_ACCEPT,
                None,
                METADATA_REQUEST_TIMEOUT,
            )
            .await?;
        if resp.status() != StatusCode::OK {
            return Err(error_for_status(&resp));
        }
        read_response_bounded(resp, max_bytes, self.cfg.token.as_deref()).await
    }

    pub async fn fetch_text_asset(
        &self,
        tag: &str,
        asset_name: &str,
    ) -> Result<String, GitHubError> {
        let bytes = self
            .fetch_bytes_asset_bounded(tag, asset_name, MAX_TEXT_ASSET_BYTES)
            .await?;
        String::from_utf8(bytes).map_err(|err| {
            GitHubError::Parse(format!(
                "Release asset '{asset_name}' is not valid UTF-8: {err}"
            ))
        })
    }

    pub async fn download_file_verified(
        &self,
        tag: &str,
        asset_name: &str,
        dest_path: &Path,
        expected_sha256: &str,
    ) -> Result<u64, GitHubError> {
        if parse_release_tag(tag).is_none() {
            return Err(GitHubError::Policy(format!("Invalid release tag '{tag}'")));
        }
        if !is_valid_asset_name(asset_name) {
            return Err(GitHubError::Policy(format!(
                "Invalid release asset name '{asset_name}'"
            )));
        }
        if !is_valid_sha256_hex(expected_sha256) {
            return Err(GitHubError::Policy(
                "Expected SHA-256 digest must be 64 hexadecimal characters".to_string(),
            ));
        }

        let url = build_download_url(&self.cfg.download_base, &self.cfg.repo, tag, asset_name);
        let mut resp = self
            .send_with_safe_redirects(
                &url,
                false,
                OCTET_STREAM_ACCEPT,
                None,
                DOWNLOAD_REQUEST_TIMEOUT,
            )
            .await?;
        if resp.status() != StatusCode::OK {
            return Err(error_for_status(&resp));
        }
        if let Some(content_len) = resp.content_length() {
            if content_len > MAX_TARBALL_BYTES {
                return Err(GitHubError::TooLarge {
                    limit: MAX_TARBALL_BYTES,
                });
            }
        }

        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600)
                .custom_flags(crate::updater::archive::open_nofollow_flag());
        }
        let std_file = opts.open(dest_path).map_err(|err| {
            GitHubError::Transport(format!("Failed to create download destination file: {err}"))
        })?;
        let mut file = tokio::fs::File::from_std(std_file);

        let result: Result<u64, GitHubError> = async {
            let mut hasher = Sha256::new();
            let mut written: u64 = 0;
            while let Some(chunk) = resp.chunk().await.map_err(|err| {
                GitHubError::Transport(sanitize_transport_error(err, self.cfg.token.as_deref()))
            })? {
                let next_total = written.saturating_add(chunk.len() as u64);
                if next_total > MAX_TARBALL_BYTES {
                    return Err(GitHubError::TooLarge {
                        limit: MAX_TARBALL_BYTES,
                    });
                }
                file.write_all(&chunk).await.map_err(|err| {
                    GitHubError::Transport(format!("Failed to write downloaded asset: {err}"))
                })?;
                hasher.update(&chunk);
                written = next_total;
            }
            file.flush().await.map_err(|err| {
                GitHubError::Transport(format!("Failed to flush downloaded asset: {err}"))
            })?;
            file.sync_all().await.map_err(|err| {
                GitHubError::Transport(format!("Failed to sync downloaded asset: {err}"))
            })?;
            let digest = hasher.finalize();
            let actual_hex = hex::encode(digest.as_slice());
            if !verify_sha256_hex(&actual_hex, expected_sha256) {
                return Err(GitHubError::Policy(format!(
                    "SHA-256 verification failed for downloaded asset '{asset_name}'"
                )));
            }
            Ok(written)
        }
        .await;

        drop(file);
        match result {
            Ok(bytes) => Ok(bytes),
            Err(err) => {
                let _ = tokio::fs::remove_file(dest_path).await;
                Err(err)
            }
        }
    }
}

fn is_redirect_status(status: StatusCode) -> bool {
    matches!(
        status,
        StatusCode::MOVED_PERMANENTLY
            | StatusCode::FOUND
            | StatusCode::SEE_OTHER
            | StatusCode::TEMPORARY_REDIRECT
            | StatusCode::PERMANENT_REDIRECT
    )
}

fn sanitize_transport_error(err: reqwest::Error, token: Option<&str>) -> String {
    let mut message = err.without_url().to_string();
    if let Some(secret) = token {
        if !secret.is_empty() {
            message = message.replace(secret, "[REDACTED]");
        }
    }
    message
}

fn extract_etag(headers: &HeaderMap) -> Option<String> {
    headers
        .get(ETAG)
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|value| !value.is_empty() && value.len() <= MAX_ETAG_LEN)
        .map(ToString::to_string)
}

async fn read_response_bounded(
    mut resp: reqwest::Response,
    max_bytes: usize,
    token: Option<&str>,
) -> Result<Vec<u8>, GitHubError> {
    if let Some(content_len) = resp.content_length() {
        if content_len > max_bytes as u64 {
            return Err(GitHubError::TooLarge {
                limit: max_bytes as u64,
            });
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|len| usize::try_from(len).ok())
        .map(|len| len.min(max_bytes).min(MAX_PREALLOC_BYTES))
        .unwrap_or(0);
    let mut buf = Vec::with_capacity(initial_cap);
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|err| GitHubError::Transport(sanitize_transport_error(err, token)))?
    {
        if buf.len().saturating_add(chunk.len()) > max_bytes {
            return Err(GitHubError::TooLarge {
                limit: max_bytes as u64,
            });
        }
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

fn error_for_status(resp: &reqwest::Response) -> GitHubError {
    let status = resp.status();
    let headers = resp.headers();
    let remaining_zero = headers
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .map(|value| value.trim() == "0")
        .unwrap_or(false);
    let has_retry_after = headers.contains_key(RETRY_AFTER);
    if status == StatusCode::TOO_MANY_REQUESTS
        || (status == StatusCode::FORBIDDEN && (remaining_zero || has_retry_after))
    {
        let retry_at = parse_rate_limit_retry_at(headers, Utc::now());
        let message = match &retry_at {
            Some(ts) => format!(
                "GitHub API rate limit exceeded (HTTP {}); retry after {ts}",
                status.as_u16()
            ),
            None => format!("GitHub API rate limit exceeded (HTTP {})", status.as_u16()),
        };
        return GitHubError::RateLimited { retry_at, message };
    }
    let reason = status.canonical_reason().unwrap_or("HTTP error");
    GitHubError::HttpStatus {
        status: status.as_u16(),
        message: format!(
            "GitHub request failed with HTTP {} ({reason})",
            status.as_u16()
        ),
    }
}

/// Parses `Retry-After` (delta seconds, RFC 2822, or RFC 3339) and
/// `X-RateLimit-Reset` (Unix epoch seconds), picks the latest candidate,
/// clamps it into `[now + 60s, now + 24h]`, and formats as UTC RFC 3339 with
/// millisecond precision.
pub fn parse_rate_limit_retry_at(headers: &HeaderMap, now: DateTime<Utc>) -> Option<String> {
    let mut latest: Option<DateTime<Utc>> = None;
    let mut consider = |candidate: DateTime<Utc>| match latest {
        Some(current) if current >= candidate => {}
        _ => latest = Some(candidate),
    };

    for raw in headers.get_all(RETRY_AFTER) {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(secs) = trimmed.parse::<u64>() {
            let bounded = secs.min(MAX_RETRY_AFTER_SECS as u64) as i64;
            consider(now + ChronoDuration::seconds(bounded));
        } else if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
            consider(dt.with_timezone(&Utc));
        } else if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
            consider(dt.with_timezone(&Utc));
        }
    }

    for raw in headers.get_all("x-ratelimit-reset") {
        let Ok(text) = raw.to_str() else {
            continue;
        };
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(unix_secs) = trimmed.parse::<i64>() {
            if let Some(dt) = DateTime::<Utc>::from_timestamp(unix_secs, 0) {
                consider(dt);
            }
        }
    }

    let min_at = now + ChronoDuration::seconds(MIN_RETRY_AFTER_SECS);
    let max_at = now + ChronoDuration::seconds(MAX_RETRY_AFTER_SECS);
    latest.map(|dt| {
        dt.clamp(min_at, max_at)
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;

    async fn spawn_one_shot_server(
        status_line: &'static str,
        extra_headers: Vec<(String, String)>,
        body: Vec<u8>,
    ) -> (String, Arc<Mutex<Option<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let captured = Arc::new(Mutex::new(None));
        let captured_clone = Arc::clone(&captured);
        tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 1024];
            loop {
                let n = socket.read(&mut tmp).await.unwrap();
                if n == 0 {
                    break;
                }
                req_buf.extend_from_slice(&tmp[..n]);
                if req_buf.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            *captured_clone.lock().unwrap() = Some(String::from_utf8_lossy(&req_buf).into_owned());
            let mut header_block = format!(
                "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n",
                body.len()
            );
            for (k, v) in extra_headers {
                header_block.push_str(&format!("{k}: {v}\r\n"));
            }
            header_block.push_str("\r\n");
            socket.write_all(header_block.as_bytes()).await.unwrap();
            socket.write_all(&body).await.unwrap();
            let _ = socket.shutdown().await;
        });
        (format!("http://{addr}"), captured)
    }

    #[test]
    fn validates_github_base_urls() {
        assert_eq!(
            validate_github_base_url("api_base", "https://API.GITHUB.COM/", false).unwrap(),
            "https://api.github.com"
        );
        assert_eq!(
            validate_github_base_url("api_base", "https://github.com:443///", false).unwrap(),
            "https://github.com"
        );
        assert_eq!(
            validate_github_base_url("api_base", "http://127.0.0.1:8080/", true).unwrap(),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            validate_github_base_url("api_base", "http://localhost:9000", true).unwrap(),
            "http://localhost:9000"
        );
        assert_eq!(
            validate_github_base_url("api_base", "http://[::1]:9000/", true).unwrap(),
            "http://[::1]:9000"
        );

        for (raw, loopback) in [
            ("", false),
            ("http://api.github.com", false),
            ("http://api.github.com", true),
            ("http://127.0.0.1:8080", false),
            ("http://localhost:8080", false),
            ("http://[::1]:8080", false),
            ("http://127.0.0.2:8080", true),
            ("https://evil.example", false),
            ("https://github.com.evil.example", false),
            ("https://user@api.github.com", false),
            ("https://:pass@api.github.com", false),
            ("https://api.github.com?foo=1", false),
            ("https://api.github.com#frag", false),
            ("https://api.github.com:8443", false),
        ] {
            assert!(
                validate_github_base_url("api_base", raw, loopback).is_err(),
                "expected '{raw}' (loopback={loopback}) to be rejected"
            );
        }
    }

    #[test]
    fn redacts_token_in_debug_output() {
        let cfg = GitHubClientConfig {
            repo: "McEveritts/McHub".to_string(),
            api_base: "https://api.github.com".to_string(),
            download_base: "https://github.com".to_string(),
            token: Some("ghp_super_secret_token".to_string()),
            allow_insecure_loopback: false,
        };
        let rendered = format!("{cfg:?}");
        assert!(!rendered.contains("ghp_super_secret_token"));
        assert!(rendered.contains("[REDACTED]"));
    }

    #[test]
    fn parses_and_clamps_rate_limit_headers() {
        let now = DateTime::parse_from_rfc3339("2026-06-01T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let empty = HeaderMap::new();
        assert_eq!(parse_rate_limit_retry_at(&empty, now), None);

        let mut short = HeaderMap::new();
        short.insert(RETRY_AFTER, HeaderValue::from_static("5"));
        assert_eq!(
            parse_rate_limit_retry_at(&short, now).as_deref(),
            Some("2026-06-01T12:01:00.000Z")
        );

        let mut overflow = HeaderMap::new();
        overflow.insert(
            RETRY_AFTER,
            HeaderValue::from_str(&u64::MAX.to_string()).unwrap(),
        );
        assert_eq!(
            parse_rate_limit_retry_at(&overflow, now).as_deref(),
            Some("2026-06-02T12:00:00.000Z")
        );

        let mut rfc2822 = HeaderMap::new();
        rfc2822.insert(
            RETRY_AFTER,
            HeaderValue::from_static("Mon, 01 Jun 2026 12:15:00 GMT"),
        );
        assert_eq!(
            parse_rate_limit_retry_at(&rfc2822, now).as_deref(),
            Some("2026-06-01T12:15:00.000Z")
        );

        let mut combined = HeaderMap::new();
        combined.insert(
            RETRY_AFTER,
            HeaderValue::from_static("2026-06-01T12:10:00Z"),
        );
        let reset = (now + ChronoDuration::minutes(30)).timestamp();
        combined.insert(
            "x-ratelimit-reset",
            HeaderValue::from_str(&reset.to_string()).unwrap(),
        );
        assert_eq!(
            parse_rate_limit_retry_at(&combined, now).as_deref(),
            Some("2026-06-01T12:30:00.000Z")
        );
    }

    #[test]
    fn validates_asset_names() {
        assert!(is_valid_asset_name("mchub-v0.1.8-linux-x86_64.tar.gz"));
        assert!(is_valid_asset_name("sha256sums.txt"));
        for bad in ["", ".", "..", "a..b", "a/b", "a\\b", "a b", "a?b=1"] {
            assert!(!is_valid_asset_name(bad), "expected '{bad}' invalid");
        }
    }

    #[tokio::test]
    async fn strips_authorization_on_cross_origin_redirect() {
        let (target_base, target_req) =
            spawn_one_shot_server("200 OK", vec![], br#"{"tag_name":"v0.1.8"}"#.to_vec()).await;
        let (api_base, api_req) = spawn_one_shot_server(
            "302 Found",
            vec![("Location".to_string(), format!("{target_base}/final"))],
            Vec::new(),
        )
        .await;

        let client = GitHubClient::new(GitHubClientConfig {
            repo: "McEveritts/McHub".to_string(),
            api_base: api_base.clone(),
            download_base: api_base,
            token: Some("secret-token-123".to_string()),
            allow_insecure_loopback: true,
        })
        .unwrap();

        let fetched = client
            .fetch_releases_for_channel(UpdateChannel::Stable, None)
            .await
            .unwrap();
        match fetched {
            FetchReleasesResult::Fetched { releases, .. } => {
                assert_eq!(releases.len(), 1);
                assert_eq!(releases[0].tag_name, "v0.1.8");
            }
            FetchReleasesResult::NotModified { .. } => panic!("expected Fetched"),
        }

        let first = api_req
            .lock()
            .unwrap()
            .clone()
            .unwrap()
            .to_ascii_lowercase();
        let second = target_req
            .lock()
            .unwrap()
            .clone()
            .unwrap()
            .to_ascii_lowercase();
        assert!(first.contains("authorization: bearer secret-token-123"));
        assert!(!second.contains("authorization:"));
        assert!(!second.contains("secret-token-123"));
    }

    #[tokio::test]
    async fn rejects_redirect_to_disallowed_host() {
        let (api_base, _) = spawn_one_shot_server(
            "302 Found",
            vec![(
                "Location".to_string(),
                "https://evil.example/payload.tar.gz".to_string(),
            )],
            Vec::new(),
        )
        .await;
        let client = GitHubClient::new(GitHubClientConfig {
            repo: "McEveritts/McHub".to_string(),
            api_base: api_base.clone(),
            download_base: api_base,
            token: None,
            allow_insecure_loopback: true,
        })
        .unwrap();

        let err = client
            .fetch_text_asset("v0.1.8", "sha256sums.txt")
            .await
            .unwrap_err();
        assert!(matches!(err, GitHubError::Policy(_)));
    }

    #[tokio::test]
    async fn enforces_text_asset_size_limit_and_rate_limit_detection() {
        let (dl_base, _) =
            spawn_one_shot_server("200 OK", vec![], vec![b'x'; MAX_TEXT_ASSET_BYTES + 1]).await;
        let (api_base, _) = spawn_one_shot_server(
            "403 Forbidden",
            vec![
                ("x-ratelimit-remaining".to_string(), "0".to_string()),
                ("retry-after".to_string(), "120".to_string()),
            ],
            Vec::new(),
        )
        .await;

        let client = GitHubClient::new(GitHubClientConfig {
            repo: "McEveritts/McHub".to_string(),
            api_base,
            download_base: dl_base,
            token: None,
            allow_insecure_loopback: true,
        })
        .unwrap();

        let too_big = client
            .fetch_text_asset("v0.1.8", "sha256sums.txt")
            .await
            .unwrap_err();
        assert!(matches!(too_big, GitHubError::TooLarge { .. }));

        let rate_limited = client
            .fetch_releases_for_channel(UpdateChannel::Stable, None)
            .await
            .unwrap_err();
        assert!(matches!(
            rate_limited,
            GitHubError::RateLimited {
                retry_at: Some(_),
                ..
            }
        ));
    }

    #[tokio::test]
    async fn download_file_verified_succeeds_and_cleans_up_on_mismatch() {
        let payload = b"verified-archive-bytes".to_vec();
        let expected = hex::encode(Sha256::digest(&payload).as_slice());

        let (ok_base, _) = spawn_one_shot_server("200 OK", vec![], payload.clone()).await;
        let ok_client = GitHubClient::new(GitHubClientConfig {
            repo: "McEveritts/McHub".to_string(),
            api_base: ok_base.clone(),
            download_base: ok_base,
            token: None,
            allow_insecure_loopback: true,
        })
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ok_path = dir.path().join("ok.tar.gz");
        let written = ok_client
            .download_file_verified(
                "v0.1.8",
                "mchub-v0.1.8-linux-x86_64.tar.gz",
                &ok_path,
                &expected,
            )
            .await
            .unwrap();
        assert_eq!(written, payload.len() as u64);
        assert_eq!(std::fs::read(&ok_path).unwrap(), payload);

        let (bad_base, _) = spawn_one_shot_server("200 OK", vec![], b"tampered".to_vec()).await;
        let bad_client = GitHubClient::new(GitHubClientConfig {
            repo: "McEveritts/McHub".to_string(),
            api_base: bad_base.clone(),
            download_base: bad_base,
            token: None,
            allow_insecure_loopback: true,
        })
        .unwrap();
        let bad_path = dir.path().join("bad.tar.gz");
        let err = bad_client
            .download_file_verified(
                "v0.1.8",
                "mchub-v0.1.8-linux-x86_64.tar.gz",
                &bad_path,
                &expected,
            )
            .await
            .unwrap_err();
        assert!(matches!(err, GitHubError::Policy(_)));
        assert!(!bad_path.exists());
    }
}
