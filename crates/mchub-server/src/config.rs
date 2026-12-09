use anyhow::{bail, Context};
use mchub_models::PublicConfig;
use std::env;
use std::net::SocketAddr;
use std::path::PathBuf;
use url::Url;

#[derive(Clone, Debug)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub public_url: String,
    pub public_origin: Option<String>,
    pub data_dir: PathBuf,
    pub dist_dir: PathBuf,
    pub session_secret: Option<String>,
    pub session_ttl_hours: i64,
    pub trust_proxy: bool,
    pub jellyfin_url: Option<String>,
    pub jellyfin_public_url: Option<String>,
    pub jellyfin_api_key: Option<String>,
    pub jellyseerr_url: Option<String>,
    pub jellyseerr_public_url: Option<String>,
    pub seerr_webhook_secret: Option<String>,
    pub sonarr_url: Option<String>,
    pub sonarr_api_key: Option<String>,
    pub radarr_url: Option<String>,
    pub radarr_api_key: Option<String>,
    pub alert_discord_webhook_url: Option<String>,
    pub alert_ntfy_url: Option<String>,
    pub alert_ntfy_token: Option<String>,
    pub alert_pushover_token: Option<String>,
    pub alert_pushover_user: Option<String>,
    pub alert_pushover_api_url: Option<String>,
    pub alert_gotify_url: Option<String>,
    pub alert_gotify_token: Option<String>,
    pub alert_telegram_bot_token: Option<String>,
    pub alert_telegram_chat_id: Option<String>,
    pub alert_telegram_api_base: Option<String>,
    pub alert_vote_threshold: i64,
    pub ingest_webhook_secret: Option<String>,
    pub ingest_debounce_secs: u64,
    pub chat_rate_limit_max: usize,
    pub chat_rate_limit_window_secs: u64,
    pub issue_rate_limit_max: usize,
    pub issue_rate_limit_window_secs: u64,
    pub backup_enabled: bool,
    pub backup_interval_hours: u64,
    pub backup_retain_count: usize,
    pub demo_mode: bool,
}

impl Config {
    pub fn backup_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    pub fn issue_uploads_dir(&self) -> PathBuf {
        self.data_dir.join("uploads").join("issues")
    }

    pub fn configured_alert_channels(&self) -> Vec<String> {
        let mut channels = Vec::new();
        if self.alert_discord_webhook_url.is_some() {
            channels.push("discord".to_string());
        }
        if self.alert_ntfy_url.is_some() {
            channels.push("ntfy".to_string());
        }
        if self.alert_pushover_token.is_some() && self.alert_pushover_user.is_some() {
            channels.push("pushover".to_string());
        }
        if self.alert_gotify_url.is_some() && self.alert_gotify_token.is_some() {
            channels.push("gotify".to_string());
        }
        if self.alert_telegram_bot_token.is_some() && self.alert_telegram_chat_id.is_some() {
            channels.push("telegram".to_string());
        }
        channels
    }

    pub fn default_for_tests(bind_addr: SocketAddr, data_dir: PathBuf, dist_dir: PathBuf) -> Self {
        Self {
            bind_addr,
            public_url: format!("http://{bind_addr}"),
            public_origin: None,
            data_dir,
            dist_dir,
            session_secret: Some("integration-test-session-secret".to_string()),
            session_ttl_hours: 24,
            trust_proxy: false,
            jellyfin_url: None,
            jellyfin_public_url: None,
            jellyfin_api_key: None,
            jellyseerr_url: None,
            jellyseerr_public_url: None,
            seerr_webhook_secret: None,
            sonarr_url: None,
            sonarr_api_key: None,
            radarr_url: None,
            radarr_api_key: None,
            alert_discord_webhook_url: None,
            alert_ntfy_url: None,
            alert_ntfy_token: None,
            alert_pushover_token: None,
            alert_pushover_user: None,
            alert_pushover_api_url: None,
            alert_gotify_url: None,
            alert_gotify_token: None,
            alert_telegram_bot_token: None,
            alert_telegram_chat_id: None,
            alert_telegram_api_base: None,
            alert_vote_threshold: 3,
            ingest_webhook_secret: None,
            ingest_debounce_secs: 12,
            chat_rate_limit_max: 8,
            chat_rate_limit_window_secs: 15,
            issue_rate_limit_max: 10,
            issue_rate_limit_window_secs: 600,
            backup_enabled: false,
            backup_interval_hours: 6,
            backup_retain_count: 14,
            demo_mode: true,
        }
    }
}

fn parse_i64_env(name: &str, default: i64) -> i64 {
    env_non_empty(name)
        .and_then(|v| v.parse::<i64>().ok())
        .unwrap_or(default)
}

fn parse_u64_env(name: &str, default: u64) -> u64 {
    env_non_empty(name)
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(default)
}

fn parse_usize_env(name: &str, default: usize) -> usize {
    env_non_empty(name)
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(default)
}

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        let bind_raw = env_non_empty("MCHUB_BIND").unwrap_or_else(|| "0.0.0.0:8080".to_string());
        let bind_addr: SocketAddr = bind_raw
            .parse()
            .with_context(|| format!("Invalid MCHUB_BIND address: {bind_raw}"))?;

        let public_raw =
            env_non_empty("MCHUB_PUBLIC_URL").unwrap_or_else(|| "https://hub.x.x".to_string());
        let public_url = validate_http_url("MCHUB_PUBLIC_URL", &public_raw)?;
        let public_origin = extract_origin(&public_url);

        let data_dir =
            PathBuf::from(env_non_empty("MCHUB_DATA_DIR").unwrap_or_else(|| "./data".to_string()));
        let dist_dir =
            PathBuf::from(env_non_empty("MCHUB_DIST_DIR").unwrap_or_else(|| "./dist".to_string()));

        let session_secret = env_non_empty("MCHUB_SESSION_SECRET");

        let session_ttl_hours = match env_non_empty("MCHUB_SESSION_TTL_HOURS") {
            Some(raw) => raw
                .parse::<i64>()
                .with_context(|| format!("Invalid MCHUB_SESSION_TTL_HOURS: {raw}"))?
                .clamp(1, 720),
            None => 168,
        };

        let trust_proxy = parse_bool_env("MCHUB_TRUST_PROXY", false);
        let demo_mode = parse_bool_env("MCHUB_DEMO_MODE", false);

        let jellyfin_url = match env_non_empty("JELLYFIN_URL") {
            Some(raw) => Some(validate_http_url("JELLYFIN_URL", &raw)?),
            None => None,
        };
        let jellyfin_public_url = match env_non_empty("JELLYFIN_PUBLIC_URL") {
            Some(raw) => Some(validate_http_url("JELLYFIN_PUBLIC_URL", &raw)?),
            None => None,
        };
        let jellyseerr_url = match env_non_empty("JELLYSEERR_URL") {
            Some(raw) => Some(validate_http_url("JELLYSEERR_URL", &raw)?),
            None => None,
        };
        let jellyseerr_public_url = match env_non_empty("JELLYSEERR_PUBLIC_URL") {
            Some(raw) => Some(validate_http_url("JELLYSEERR_PUBLIC_URL", &raw)?),
            None => None,
        };
        let seerr_webhook_secret = env_non_empty("MCHUB_SEERR_WEBHOOK_SECRET");
        let sonarr_url = match env_non_empty("SONARR_URL") {
            Some(raw) => Some(validate_http_url("SONARR_URL", &raw)?),
            None => None,
        };
        let sonarr_api_key = env_non_empty("SONARR_API_KEY");
        let radarr_url = match env_non_empty("RADARR_URL") {
            Some(raw) => Some(validate_http_url("RADARR_URL", &raw)?),
            None => None,
        };
        let radarr_api_key = env_non_empty("RADARR_API_KEY");

        let jellyfin_api_key = env_non_empty("JELLYFIN_API_KEY");
        let alert_discord_webhook_url = match env_non_empty("MCHUB_ALERT_DISCORD_WEBHOOK_URL") {
            Some(raw) => Some(validate_http_url("MCHUB_ALERT_DISCORD_WEBHOOK_URL", &raw)?),
            None => None,
        };
        let alert_ntfy_url = match env_non_empty("MCHUB_ALERT_NTFY_URL") {
            Some(raw) => Some(validate_http_url("MCHUB_ALERT_NTFY_URL", &raw)?),
            None => None,
        };
        let alert_ntfy_token = env_non_empty("MCHUB_ALERT_NTFY_TOKEN");
        let alert_pushover_token = env_non_empty("MCHUB_ALERT_PUSHOVER_TOKEN");
        let alert_pushover_user = env_non_empty("MCHUB_ALERT_PUSHOVER_USER");
        let alert_pushover_api_url = match env_non_empty("MCHUB_PUSHOVER_API_URL") {
            Some(raw) => Some(validate_http_url("MCHUB_PUSHOVER_API_URL", &raw)?),
            None => None,
        };
        let alert_gotify_url = match env_non_empty("MCHUB_ALERT_GOTIFY_URL") {
            Some(raw) => Some(validate_http_url("MCHUB_ALERT_GOTIFY_URL", &raw)?),
            None => None,
        };
        let alert_gotify_token = env_non_empty("MCHUB_ALERT_GOTIFY_TOKEN");
        let alert_telegram_bot_token = env_non_empty("MCHUB_ALERT_TELEGRAM_BOT_TOKEN");
        let alert_telegram_chat_id = env_non_empty("MCHUB_ALERT_TELEGRAM_CHAT_ID");
        let alert_telegram_api_base = match env_non_empty("MCHUB_TELEGRAM_API_BASE") {
            Some(raw) => Some(validate_http_url("MCHUB_TELEGRAM_API_BASE", &raw)?),
            None => None,
        };
        let alert_vote_threshold = parse_i64_env("MCHUB_ALERT_VOTE_THRESHOLD", 3).clamp(2, 100);
        let ingest_webhook_secret = env_non_empty("MCHUB_INGEST_WEBHOOK_SECRET");
        let ingest_debounce_secs = parse_u64_env("MCHUB_INGEST_DEBOUNCE_SECS", 12).clamp(1, 300);
        let chat_rate_limit_max = parse_usize_env("MCHUB_CHAT_RATE_LIMIT_MAX", 8).clamp(1, 120);
        let chat_rate_limit_window_secs =
            parse_u64_env("MCHUB_CHAT_RATE_LIMIT_WINDOW_SECS", 15).clamp(1, 3600);
        let issue_rate_limit_max = parse_usize_env("MCHUB_ISSUE_RATE_LIMIT_MAX", 10).clamp(1, 100);
        let issue_rate_limit_window_secs =
            parse_u64_env("MCHUB_ISSUE_RATE_LIMIT_WINDOW_SECS", 600).clamp(10, 86_400);
        let backup_enabled = parse_bool_env("MCHUB_BACKUP_ENABLED", true);
        let backup_interval_hours = parse_u64_env("MCHUB_BACKUP_INTERVAL_HOURS", 6).clamp(1, 168);
        let backup_retain_count = parse_usize_env("MCHUB_BACKUP_RETAIN_COUNT", 14).clamp(1, 365);

        Ok(Self {
            bind_addr,
            public_url,
            public_origin,
            data_dir,
            dist_dir,
            session_secret,
            session_ttl_hours,
            trust_proxy,
            jellyfin_url,
            jellyfin_public_url,
            jellyfin_api_key,
            jellyseerr_url,
            jellyseerr_public_url,
            seerr_webhook_secret,
            sonarr_url,
            sonarr_api_key,
            radarr_url,
            radarr_api_key,
            alert_discord_webhook_url,
            alert_ntfy_url,
            alert_ntfy_token,
            alert_pushover_token,
            alert_pushover_user,
            alert_pushover_api_url,
            alert_gotify_url,
            alert_gotify_token,
            alert_telegram_bot_token,
            alert_telegram_chat_id,
            alert_telegram_api_base,
            alert_vote_threshold,
            ingest_webhook_secret,
            ingest_debounce_secs,
            chat_rate_limit_max,
            chat_rate_limit_window_secs,
            issue_rate_limit_max,
            issue_rate_limit_window_secs,
            backup_enabled,
            backup_interval_hours,
            backup_retain_count,
            demo_mode,
        })
    }

    pub fn effective_jellyfin_public_url(&self) -> Option<&str> {
        self.jellyfin_public_url
            .as_deref()
            .or(self.jellyfin_url.as_deref())
    }

    pub fn cookie_secure_default(&self) -> bool {
        self.public_url.starts_with("https://")
    }

    pub fn public_config(&self) -> PublicConfig {
        PublicConfig {
            app_name: "McHub".to_string(),
            public_url: self.public_url.clone(),
            demo_mode: self.demo_mode,
            jellyfin_configured: self.jellyfin_url.is_some(),
            jellyfin_public_url: self.jellyfin_public_url.clone(),
            seerr_configured: self.jellyseerr_url.is_some(),
        }
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    env::var(key)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

fn parse_bool_env(key: &str, default: bool) -> bool {
    match env_non_empty(key) {
        Some(v) => matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
        None => default,
    }
}

pub fn validate_http_url(name: &str, raw: &str) -> anyhow::Result<String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let parsed = Url::parse(trimmed).with_context(|| format!("Invalid URL for {name}: {raw}"))?;

    match parsed.scheme() {
        "http" | "https" => {}
        other => bail!("{name} must use http or https scheme, got '{other}'"),
    }

    if parsed.host_str().is_none() {
        bail!("{name} must include a host");
    }

    Ok(trimmed.to_string())
}

pub fn extract_origin(raw: &str) -> Option<String> {
    let parsed = Url::parse(raw.trim()).ok()?;
    let scheme = match parsed.scheme() {
        "http" => "http",
        "https" => "https",
        _ => return None,
    };
    let host = parsed.host_str()?.to_ascii_lowercase();
    match parsed.port() {
        Some(port) => Some(format!("{scheme}://{host}:{port}")),
        None => Some(format!("{scheme}://{host}")),
    }
}
