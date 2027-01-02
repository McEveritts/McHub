use anyhow::{bail, Context};
use mchub_models::PublicConfig;
use std::env;
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::str::FromStr;
use url::Url;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IpCidr {
    V4 { network: u32, prefix: u8 },
    V6 { network: u128, prefix: u8 },
}

impl IpCidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (*self, ip) {
            (IpCidr::V4 { network, prefix }, IpAddr::V4(v4)) => {
                let mask = ipv4_mask(prefix);
                (u32::from(v4) & mask) == network
            }
            (IpCidr::V4 { network, prefix }, IpAddr::V6(v6)) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    let mask = ipv4_mask(prefix);
                    (u32::from(v4) & mask) == network
                } else {
                    false
                }
            }
            (IpCidr::V6 { network, prefix }, IpAddr::V6(v6)) => {
                let mask = ipv6_mask(prefix);
                (u128::from(v6) & mask) == network
            }
            (IpCidr::V6 { .. }, IpAddr::V4(_)) => false,
        }
    }
}

fn ipv4_mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else if prefix >= 32 {
        u32::MAX
    } else {
        !0u32 << (32 - prefix)
    }
}

fn ipv6_mask(prefix: u8) -> u128 {
    if prefix == 0 {
        0
    } else if prefix >= 128 {
        u128::MAX
    } else {
        !0u128 << (128 - prefix)
    }
}

impl FromStr for IpCidr {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            bail!("Empty CIDR entry");
        }
        let (addr_part, prefix_part) = match trimmed.split_once('/') {
            Some((a, p)) => (a.trim(), Some(p.trim())),
            None => (trimmed, None),
        };
        let ip: IpAddr = addr_part
            .parse()
            .with_context(|| format!("Invalid IP address in CIDR '{trimmed}'"))?;
        match ip {
            IpAddr::V4(v4) => {
                let prefix = match prefix_part {
                    Some(p) => {
                        let parsed: u8 = p
                            .parse()
                            .with_context(|| format!("Invalid IPv4 prefix in CIDR '{trimmed}'"))?;
                        if parsed > 32 {
                            bail!("IPv4 prefix length out of range in CIDR '{trimmed}'");
                        }
                        parsed
                    }
                    None => 32,
                };
                let mask = ipv4_mask(prefix);
                Ok(IpCidr::V4 {
                    network: u32::from(v4) & mask,
                    prefix,
                })
            }
            IpAddr::V6(v6) => {
                let prefix = match prefix_part {
                    Some(p) => {
                        let parsed: u8 = p
                            .parse()
                            .with_context(|| format!("Invalid IPv6 prefix in CIDR '{trimmed}'"))?;
                        if parsed > 128 {
                            bail!("IPv6 prefix length out of range in CIDR '{trimmed}'");
                        }
                        parsed
                    }
                    None => 128,
                };
                let mask = ipv6_mask(prefix);
                Ok(IpCidr::V6 {
                    network: u128::from(v6) & mask,
                    prefix,
                })
            }
        }
    }
}

pub fn default_trusted_proxies() -> Vec<IpCidr> {
    vec![
        IpCidr::V4 {
            network: u32::from(Ipv4Addr::new(127, 0, 0, 0)),
            prefix: 8,
        },
        IpCidr::V6 {
            network: u128::from(Ipv6Addr::LOCALHOST),
            prefix: 128,
        },
    ]
}

pub fn parse_trusted_proxies_list(raw: &str) -> anyhow::Result<Vec<IpCidr>> {
    let mut cidrs = Vec::new();
    for entry in raw.split(',') {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            continue;
        }
        cidrs.push(IpCidr::from_str(trimmed)?);
    }
    if cidrs.is_empty() {
        bail!("MCHUB_TRUSTED_PROXIES must contain at least one valid IP or CIDR");
    }
    Ok(cidrs)
}

#[derive(Clone)]
pub struct S3BackupConfig {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
}

impl fmt::Debug for S3BackupConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3BackupConfig")
            .field("endpoint", &self.endpoint)
            .field("bucket", &self.bucket)
            .field("region", &self.region)
            .field("prefix", &self.prefix)
            .field("access_key_id", &"[REDACTED]")
            .field("secret_access_key", &"[REDACTED]")
            .field("path_style", &self.path_style)
            .finish()
    }
}

#[derive(Clone, Debug)]
pub struct TubeConfig {
    pub enabled: bool,
    pub max_height: u16,
    pub egress_family: String,
    pub clients: Vec<String>,
    pub clients_override_file: Option<PathBuf>,
    pub jsc_mode: String,
    pub pot_provider_url: Option<String>,
    /// Run the PO-token helper shipped with McHub. Off as soon as `TUBE_POT_PROVIDER_URL` is
    /// set, even to an empty value.
    pub pot_helper: bool,
    pub pot_allow_remote: bool,
    pub sponsorblock_api_url: String,
    pub dearrow_api_url: String,
    pub innertube_rps: f64,
    pub background_rps: f64,
    pub feed_poll_minutes: u64,
    pub max_streams_per_session: usize,
    pub max_streams_per_user: usize,
    pub max_streams_global: usize,
    pub range_chunk_bytes: u64,
    /// Memory for media shared between viewers, rewinds and read-ahead (`0` = keep nothing).
    pub media_cache_mb: u64,
    pub hl: String,
    pub gl: String,
    pub archive_dir: Option<PathBuf>,
    pub archive_hook_cmd: Option<String>,
    /// Optional Unix socket path for an external YouTube cookie keeper service.
    pub account_keeper_socket: Option<PathBuf>,
}

impl Default for TubeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            max_height: 0,
            egress_family: "ipv4".to_string(),
            clients: mchub_youtube::clients::ACCOUNT_PLAYER_CHAIN
                .map(String::from)
                .to_vec(),
            clients_override_file: None,
            jsc_mode: "subprocess".to_string(),
            pot_provider_url: None,
            pot_helper: true,
            pot_allow_remote: false,
            sponsorblock_api_url: "https://sponsor.ajay.app".to_string(),
            dearrow_api_url: "https://sponsor.ajay.app".to_string(),
            innertube_rps: 2.0,
            background_rps: 0.2,
            feed_poll_minutes: 60,
            max_streams_per_session: 6,
            max_streams_per_user: 12,
            max_streams_global: 48,
            range_chunk_bytes: 10 * 1024 * 1024,
            media_cache_mb: 192,
            hl: "en".to_string(),
            gl: "US".to_string(),
            archive_dir: None,
            archive_hook_cmd: None,
            account_keeper_socket: None,
        }
    }
}

impl TubeConfig {
    pub fn from_env() -> anyhow::Result<Self> {
        let defaults = Self::default();
        let enabled = parse_bool_env("TUBE_ENABLED", defaults.enabled);
        let max_height =
            parse_u64_env("TUBE_MAX_HEIGHT", u64::from(defaults.max_height)).min(4320) as u16;
        let egress_family = env_non_empty("TUBE_EGRESS_FAMILY")
            .map(|v| v.to_ascii_lowercase())
            .filter(|v| matches!(v.as_str(), "ipv4" | "ipv6" | "any"))
            .unwrap_or(defaults.egress_family);
        let clients = env_non_empty("TUBE_CLIENTS")
            .map(|raw| {
                raw.split(',')
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .filter(|v| !v.is_empty())
            .unwrap_or(defaults.clients);
        let clients_override_file = env_non_empty("TUBE_CLIENTS_OVERRIDE_FILE").map(PathBuf::from);
        let jsc_mode = env_non_empty("TUBE_JSC")
            .map(|v| v.to_ascii_lowercase())
            .filter(|v| matches!(v.as_str(), "subprocess" | "inprocess" | "off"))
            .unwrap_or(defaults.jsc_mode);
        let pot_allow_remote = parse_bool_env("TUBE_POT_ALLOW_REMOTE", defaults.pot_allow_remote);
        let pot_helper = std::env::var_os("TUBE_POT_PROVIDER_URL").is_none();
        let pot_provider_url = match env_non_empty("TUBE_POT_PROVIDER_URL") {
            Some(raw_pot) => {
                let pot_url = validate_http_url("TUBE_POT_PROVIDER_URL", &raw_pot)?;
                let parsed = Url::parse(&pot_url)?;
                let is_loopback = parsed
                    .host_str()
                    .is_some_and(|h| matches!(h, "127.0.0.1" | "localhost" | "::1" | "[::1]"));
                if !is_loopback && !pot_allow_remote {
                    bail!(
                        "TUBE_POT_PROVIDER_URL must point to loopback (127.0.0.1 / ::1) unless TUBE_POT_ALLOW_REMOTE=1"
                    );
                }
                Some(pot_url)
            }
            None => None,
        };
        let sponsorblock_api_url = match env_non_empty("SPONSORBLOCK_API_URL") {
            Some(sb) => validate_http_url("SPONSORBLOCK_API_URL", &sb)?,
            None => defaults.sponsorblock_api_url,
        };
        let dearrow_api_url = match env_non_empty("DEARROW_API_URL") {
            Some(da) => validate_http_url("DEARROW_API_URL", &da)?,
            None => defaults.dearrow_api_url,
        };
        let innertube_rps = env_non_empty("TUBE_INNERTUBE_RPS")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.clamp(0.1, 20.0))
            .unwrap_or(defaults.innertube_rps);
        let background_rps = env_non_empty("TUBE_BACKGROUND_RPS")
            .and_then(|v| v.parse::<f64>().ok())
            .filter(|v| v.is_finite() && *v > 0.0)
            .map(|v| v.clamp(0.05, 5.0))
            .unwrap_or(defaults.background_rps);
        let feed_poll_minutes =
            parse_u64_env("TUBE_FEED_POLL_MINUTES", defaults.feed_poll_minutes).clamp(15, 720);
        let max_streams_per_session =
            parse_usize_env("TUBE_STREAMS_PER_SESSION", defaults.max_streams_per_session)
                .clamp(1, 32);
        let max_streams_per_user =
            parse_usize_env("TUBE_STREAMS_PER_USER", defaults.max_streams_per_user).clamp(2, 64);
        let max_streams_global =
            parse_usize_env("TUBE_STREAMS_GLOBAL", defaults.max_streams_global).clamp(4, 256);
        let range_chunk_bytes = parse_u64_env("TUBE_RANGE_CHUNK_BYTES", defaults.range_chunk_bytes)
            .clamp(256 * 1024, 16 * 1024 * 1024);
        let media_cache_mb =
            parse_u64_env("TUBE_MEDIA_CACHE_MB", defaults.media_cache_mb).min(16 * 1024);
        let hl = env_non_empty("TUBE_HL").unwrap_or(defaults.hl);
        let gl = env_non_empty("TUBE_GL").unwrap_or(defaults.gl);
        let archive_dir = env_non_empty("TUBE_ARCHIVE_DIR").map(PathBuf::from);
        let archive_hook_cmd = env_non_empty("TUBE_ARCHIVE_HOOK_CMD");
        let account_keeper_socket = env_non_empty("TUBE_ACCOUNT_KEEPER_SOCKET").map(PathBuf::from);
        Ok(Self {
            enabled,
            max_height,
            egress_family,
            clients,
            clients_override_file,
            jsc_mode,
            pot_provider_url,
            pot_helper,
            pot_allow_remote,
            sponsorblock_api_url,
            dearrow_api_url,
            innertube_rps,
            background_rps,
            feed_poll_minutes,
            max_streams_per_session,
            max_streams_per_user,
            max_streams_global,
            range_chunk_bytes,
            media_cache_mb,
            hl,
            gl,
            archive_dir,
            archive_hook_cmd,
            account_keeper_socket,
        })
    }
}

#[derive(Clone, Debug)]
pub struct MusicConfig {
    pub enabled: bool,
    pub song_cache: bool,
    pub song_cache_max_mb: u64,
    pub song_cache_dir: Option<PathBuf>,
}

impl Default for MusicConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            song_cache: false,
            song_cache_max_mb: 5_120,
            song_cache_dir: None,
        }
    }
}

impl MusicConfig {
    pub fn from_env() -> Self {
        let defaults = Self::default();
        let enabled = parse_bool_env("MUSIC_ENABLED", defaults.enabled);
        let song_cache = parse_bool_env("MUSIC_SONG_CACHE", defaults.song_cache);
        let song_cache_max_mb =
            parse_u64_env("MUSIC_SONG_CACHE_MAX_MB", defaults.song_cache_max_mb).clamp(64, 102_400);
        let song_cache_dir = env_non_empty("MUSIC_SONG_CACHE_DIR").map(PathBuf::from);
        Self {
            enabled,
            song_cache,
            song_cache_max_mb,
            song_cache_dir,
        }
    }

    /// The cache deletes audio files it does not know, so it never works in the configured folder
    /// itself: that may be someone's music collection.
    pub fn song_cache_dir(&self, data_dir: &std::path::Path) -> PathBuf {
        match &self.song_cache_dir {
            Some(dir) => dir.join("mchub-music-cache"),
            None => data_dir.join("music-cache"),
        }
    }
}

#[derive(Clone)]
pub struct Config {
    pub bind_addr: SocketAddr,
    pub public_url: String,
    pub public_origin: Option<String>,
    pub data_dir: PathBuf,
    pub dist_dir: PathBuf,
    pub session_secret: Option<String>,
    pub session_ttl_hours: i64,
    pub trust_proxy: bool,
    pub trusted_proxies: Vec<IpCidr>,
    pub jellyfin_url: Option<String>,
    pub jellyfin_public_url: Option<String>,
    pub jellyfin_api_key: Option<String>,
    pub jellyseerr_url: Option<String>,
    pub jellyseerr_public_url: Option<String>,
    pub requests_image_via_seerr: bool,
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
    pub backup_s3_retain_count: usize,
    pub retention_notif_read_days: i64,
    pub retention_notif_unread_days: i64,
    pub retention_audit_days: i64,
    pub retention_draft_days: i64,
    pub retention_device_days: i64,
    pub demo_mode: bool,
    pub demo_allow_public: bool,
    pub update_mode_override: Option<mchub_models::UpdateMode>,
    pub update_repo: String,
    pub update_allowed_authors: Vec<String>,
    pub update_github_token: Option<String>,
    pub update_check_interval_hours: u64,
    pub update_root_dir: PathBuf,
    pub update_state_dir: PathBuf,
    pub update_service_name: String,
    pub update_allow_ui_downgrade: bool,
    pub update_require_provenance: bool,
    pub update_require_password: bool,
    pub update_signature_policy: mchub_models::UpdateSignaturePolicy,
    pub update_trusted_keys: Vec<String>,
    pub update_container_hook: Option<crate::updater::container_hook::ContainerHookConfig>,
    pub update_api_base: String,
    pub update_download_base: String,
    pub update_allow_insecure_loopback: bool,
    pub update_auto_window: Option<crate::updater::UtcMaintenanceWindow>,
    pub update_webhook_secret: Option<String>,
    pub metrics_enabled: bool,
    pub metrics_token: Option<String>,
    pub backup_s3: Option<S3BackupConfig>,
    pub web_push_enabled: bool,
    pub web_push_vapid_public_key: Option<String>,
    pub web_push_vapid_private_key: Option<String>,
    pub web_push_vapid_subject: Option<String>,
    pub web_push_allow_insecure_loopback: bool,
    pub tube: TubeConfig,
    pub music: MusicConfig,
}

fn redacted_opt<T>(opt: &Option<T>) -> Option<&'static str> {
    opt.as_ref().map(|_| "[REDACTED]")
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("bind_addr", &self.bind_addr)
            .field("public_url", &self.public_url)
            .field("public_origin", &self.public_origin)
            .field("data_dir", &self.data_dir)
            .field("dist_dir", &self.dist_dir)
            .field("session_secret", &redacted_opt(&self.session_secret))
            .field("session_ttl_hours", &self.session_ttl_hours)
            .field("trust_proxy", &self.trust_proxy)
            .field("trusted_proxies", &self.trusted_proxies)
            .field("jellyfin_url", &self.jellyfin_url)
            .field("jellyfin_public_url", &self.jellyfin_public_url)
            .field("jellyfin_api_key", &redacted_opt(&self.jellyfin_api_key))
            .field("jellyseerr_url", &self.jellyseerr_url)
            .field("jellyseerr_public_url", &self.jellyseerr_public_url)
            .field("requests_image_via_seerr", &self.requests_image_via_seerr)
            .field(
                "seerr_webhook_secret",
                &redacted_opt(&self.seerr_webhook_secret),
            )
            .field("sonarr_url", &self.sonarr_url)
            .field("sonarr_api_key", &redacted_opt(&self.sonarr_api_key))
            .field("radarr_url", &self.radarr_url)
            .field("radarr_api_key", &redacted_opt(&self.radarr_api_key))
            .field(
                "alert_discord_webhook_url",
                &redacted_opt(&self.alert_discord_webhook_url),
            )
            .field("alert_ntfy_url", &redacted_opt(&self.alert_ntfy_url))
            .field("alert_ntfy_token", &redacted_opt(&self.alert_ntfy_token))
            .field(
                "alert_pushover_token",
                &redacted_opt(&self.alert_pushover_token),
            )
            .field(
                "alert_pushover_user",
                &redacted_opt(&self.alert_pushover_user),
            )
            .field("alert_pushover_api_url", &self.alert_pushover_api_url)
            .field("alert_gotify_url", &self.alert_gotify_url)
            .field(
                "alert_gotify_token",
                &redacted_opt(&self.alert_gotify_token),
            )
            .field(
                "alert_telegram_bot_token",
                &redacted_opt(&self.alert_telegram_bot_token),
            )
            .field("alert_telegram_chat_id", &self.alert_telegram_chat_id)
            .field("alert_telegram_api_base", &self.alert_telegram_api_base)
            .field("alert_vote_threshold", &self.alert_vote_threshold)
            .field(
                "ingest_webhook_secret",
                &redacted_opt(&self.ingest_webhook_secret),
            )
            .field("ingest_debounce_secs", &self.ingest_debounce_secs)
            .field("chat_rate_limit_max", &self.chat_rate_limit_max)
            .field(
                "chat_rate_limit_window_secs",
                &self.chat_rate_limit_window_secs,
            )
            .field("issue_rate_limit_max", &self.issue_rate_limit_max)
            .field(
                "issue_rate_limit_window_secs",
                &self.issue_rate_limit_window_secs,
            )
            .field("backup_enabled", &self.backup_enabled)
            .field("backup_interval_hours", &self.backup_interval_hours)
            .field("backup_retain_count", &self.backup_retain_count)
            .field("backup_s3_retain_count", &self.backup_s3_retain_count)
            .field("retention_notif_read_days", &self.retention_notif_read_days)
            .field(
                "retention_notif_unread_days",
                &self.retention_notif_unread_days,
            )
            .field("retention_audit_days", &self.retention_audit_days)
            .field("retention_draft_days", &self.retention_draft_days)
            .field("retention_device_days", &self.retention_device_days)
            .field("demo_mode", &self.demo_mode)
            .field("demo_allow_public", &self.demo_allow_public)
            .field("update_mode_override", &self.update_mode_override)
            .field("update_repo", &self.update_repo)
            .field("update_allowed_authors", &self.update_allowed_authors)
            .field(
                "update_github_token",
                &redacted_opt(&self.update_github_token),
            )
            .field(
                "update_check_interval_hours",
                &self.update_check_interval_hours,
            )
            .field("update_root_dir", &self.update_root_dir)
            .field("update_state_dir", &self.update_state_dir)
            .field("update_service_name", &self.update_service_name)
            .field("update_allow_ui_downgrade", &self.update_allow_ui_downgrade)
            .field("update_require_provenance", &self.update_require_provenance)
            .field("update_require_password", &self.update_require_password)
            .field("update_signature_policy", &self.update_signature_policy)
            .field("update_trusted_keys_count", &self.update_trusted_keys.len())
            .field("update_container_hook", &self.update_container_hook)
            .field("update_api_base", &self.update_api_base)
            .field("update_download_base", &self.update_download_base)
            .field(
                "update_allow_insecure_loopback",
                &self.update_allow_insecure_loopback,
            )
            .field("update_auto_window", &self.update_auto_window)
            .field(
                "update_webhook_secret",
                &redacted_opt(&self.update_webhook_secret),
            )
            .field("metrics_enabled", &self.metrics_enabled)
            .field("metrics_token", &redacted_opt(&self.metrics_token))
            .field("backup_s3", &self.backup_s3)
            .field("web_push_enabled", &self.web_push_enabled)
            .field("web_push_vapid_public_key", &self.web_push_vapid_public_key)
            .field(
                "web_push_vapid_private_key",
                &redacted_opt(&self.web_push_vapid_private_key),
            )
            .field("web_push_vapid_subject", &self.web_push_vapid_subject)
            .field(
                "web_push_allow_insecure_loopback",
                &self.web_push_allow_insecure_loopback,
            )
            .field("tube", &self.tube)
            .field("music", &self.music)
            .finish()
    }
}

impl Config {
    pub fn backup_dir(&self) -> PathBuf {
        self.data_dir.join("backups")
    }

    pub fn issue_uploads_dir(&self) -> PathBuf {
        self.data_dir.join("uploads").join("issues")
    }

    pub fn updater_dir(&self) -> PathBuf {
        self.data_dir.join("updater")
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
            session_secret: Some("integration-test-session-secret-01".to_string()),
            session_ttl_hours: 24,
            trust_proxy: false,
            trusted_proxies: default_trusted_proxies(),
            jellyfin_url: None,
            jellyfin_public_url: None,
            jellyfin_api_key: None,
            jellyseerr_url: None,
            jellyseerr_public_url: None,
            requests_image_via_seerr: false,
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
            backup_s3_retain_count: 14,
            retention_notif_read_days: 90,
            retention_notif_unread_days: 180,
            retention_audit_days: 365,
            retention_draft_days: 30,
            retention_device_days: 90,
            demo_mode: true,
            demo_allow_public: false,
            update_mode_override: Some(mchub_models::UpdateMode::Off),
            update_repo: crate::updater::version::DEFAULT_UPDATE_REPO.to_string(),
            update_allowed_authors: crate::updater::version::DEFAULT_ALLOWED_AUTHORS
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
            update_github_token: None,
            update_check_interval_hours: 12,
            update_root_dir: PathBuf::from("/opt/mchub"),
            update_state_dir: PathBuf::from("/var/lib/mchub-updater"),
            update_service_name: "mchub".to_string(),
            update_allow_ui_downgrade: false,
            update_require_provenance: false,
            update_require_password: false,
            update_signature_policy: mchub_models::UpdateSignaturePolicy::Auto,
            update_trusted_keys: Vec::new(),
            update_container_hook: None,
            update_api_base: "https://api.github.com".to_string(),
            update_download_base: "https://github.com".to_string(),
            update_allow_insecure_loopback: false,
            update_auto_window: None,
            update_webhook_secret: None,
            metrics_enabled: false,
            metrics_token: None,
            backup_s3: None,
            web_push_enabled: false,
            web_push_vapid_public_key: None,
            web_push_vapid_private_key: None,
            web_push_vapid_subject: None,
            web_push_allow_insecure_loopback: false,
            tube: TubeConfig::default(),
            music: MusicConfig::default(),
        }
    }

    pub fn is_trusted_proxy_ip(&self, ip: IpAddr) -> bool {
        self.trusted_proxies.iter().any(|cidr| cidr.contains(ip))
    }

    pub fn is_trusted_proxy(&self, peer: Option<SocketAddr>) -> bool {
        self.trust_proxy && peer.is_some_and(|addr| self.is_trusted_proxy_ip(addr.ip()))
    }

    pub fn validate_demo_guard(&self) -> anyhow::Result<()> {
        if self.demo_mode && !self.bind_addr.ip().is_loopback() {
            if !self.demo_allow_public {
                bail!(
                    "Refusing to start with MCHUB_DEMO_MODE=true on non-loopback bind address {} \
                     because demo mode enables well-known credentials (admin/admin, alex/demo, sam/demo). \
                     Bind to 127.0.0.1/::1 or explicitly set MCHUB_DEMO_ALLOW_PUBLIC=true if you intend to expose a public demo.",
                    self.bind_addr
                );
            }
            tracing::warn!(
                bind = %self.bind_addr,
                "MCHUB_DEMO_MODE=true is enabled on a non-loopback bind address because MCHUB_DEMO_ALLOW_PUBLIC=true is set"
            );
        }
        Ok(())
    }
}

pub fn default_public_url_for_bind(bind_addr: SocketAddr) -> String {
    if bind_addr.ip().is_unspecified() {
        format!("http://localhost:{}", bind_addr.port())
    } else if bind_addr.is_ipv6() {
        format!("http://[{}]:{}", bind_addr.ip(), bind_addr.port())
    } else {
        format!("http://{bind_addr}")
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
        let bind_raw = env_non_empty("MCHUB_BIND").unwrap_or_else(|| "127.0.0.1:8080".to_string());
        let bind_addr: SocketAddr = bind_raw
            .parse()
            .with_context(|| format!("Invalid MCHUB_BIND address: {bind_raw}"))?;

        let public_raw = match env_non_empty("MCHUB_PUBLIC_URL") {
            Some(raw) => raw,
            None => {
                let derived = default_public_url_for_bind(bind_addr);
                tracing::warn!(
                    derived_public_url = %derived,
                    "MCHUB_PUBLIC_URL is unset; defaulting to bind-derived HTTP URL so LAN HTTP cookies work. Set MCHUB_PUBLIC_URL when deploying behind HTTPS."
                );
                derived
            }
        };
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
        let trusted_proxies = match env_non_empty("MCHUB_TRUSTED_PROXIES") {
            Some(raw) => parse_trusted_proxies_list(&raw)?,
            None => default_trusted_proxies(),
        };
        let demo_mode = parse_bool_env("MCHUB_DEMO_MODE", false);
        let demo_allow_public = parse_bool_env("MCHUB_DEMO_ALLOW_PUBLIC", false);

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
        let requests_image_via_seerr = env_non_empty("MCHUB_REQUESTS_IMAGE_UPSTREAM")
            .is_some_and(|v| v.eq_ignore_ascii_case("seerr"));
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
        let backup_s3_retain_count =
            parse_usize_env("MCHUB_BACKUP_S3_RETAIN_COUNT", backup_retain_count).clamp(1, 365);
        let retention_notif_read_days =
            parse_i64_env("MCHUB_RETENTION_NOTIF_READ_DAYS", 90).clamp(1, 3650);
        let retention_notif_unread_days =
            parse_i64_env("MCHUB_RETENTION_NOTIF_UNREAD_DAYS", 180).clamp(1, 3650);
        let retention_audit_days = parse_i64_env("MCHUB_RETENTION_AUDIT_DAYS", 365).clamp(7, 3650);
        let retention_draft_days = parse_i64_env("MCHUB_RETENTION_DRAFT_DAYS", 30).clamp(1, 365);
        let retention_device_days = parse_i64_env("MCHUB_RETENTION_DEVICE_DAYS", 90).clamp(1, 3650);
        let update_mode_override = match env_non_empty("MCHUB_UPDATE_MODE") {
            Some(raw) => {
                let parsed = mchub_models::UpdateMode::parse(&raw).ok_or_else(|| {
                    anyhow::anyhow!(
                        "MCHUB_UPDATE_MODE must be one of: off, notify, container, managed, systemd (got '{raw}')"
                    )
                })?;
                if parsed == mchub_models::UpdateMode::Demo {
                    anyhow::bail!(
                        "MCHUB_UPDATE_MODE=demo cannot be set directly; use MCHUB_DEMO_MODE=true"
                    );
                }
                Some(parsed)
            }
            None => None,
        };
        let update_repo = env_non_empty("MCHUB_UPDATE_REPO")
            .unwrap_or_else(|| crate::updater::version::DEFAULT_UPDATE_REPO.to_string());
        if !crate::updater::version::is_valid_repo_slug(&update_repo) {
            anyhow::bail!(
                "MCHUB_UPDATE_REPO must be a valid GitHub 'owner/repo' slug (got '{update_repo}')"
            );
        }
        let update_allowed_authors: Vec<String> =
            match env_non_empty("MCHUB_UPDATE_ALLOWED_AUTHORS") {
                Some(raw) => {
                    let list: Vec<String> = raw
                        .split(',')
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect();
                    if list.is_empty() {
                        anyhow::bail!(
                            "MCHUB_UPDATE_ALLOWED_AUTHORS must contain at least one author login"
                        );
                    }
                    list
                }
                None => crate::updater::version::DEFAULT_ALLOWED_AUTHORS
                    .iter()
                    .map(|s| (*s).to_string())
                    .collect(),
            };
        let update_github_token = env_non_empty("MCHUB_UPDATE_GITHUB_TOKEN");
        let update_check_interval_hours = match env_non_empty("MCHUB_UPDATE_CHECK_INTERVAL_HOURS") {
            Some(raw) => raw
                .parse::<u64>()
                .with_context(|| {
                    format!("MCHUB_UPDATE_CHECK_INTERVAL_HOURS must be an integer (got '{raw}')")
                })?
                .clamp(1, 168),
            None => 12,
        };
        let update_root_dir = env_non_empty("MCHUB_UPDATE_ROOT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/opt/mchub"));
        let update_state_dir = env_non_empty("MCHUB_UPDATE_STATE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/var/lib/mchub-updater"));
        let update_service_name =
            env_non_empty("MCHUB_UPDATE_SERVICE_NAME").unwrap_or_else(|| "mchub".to_string());
        if !crate::updater::version::is_valid_service_name(&update_service_name) {
            anyhow::bail!(
                "MCHUB_UPDATE_SERVICE_NAME contains invalid characters (got '{update_service_name}')"
            );
        }
        let update_allow_ui_downgrade = parse_bool_env("MCHUB_UPDATE_ALLOW_UI_DOWNGRADE", false);
        let update_require_provenance = parse_bool_env("MCHUB_UPDATE_REQUIRE_PROVENANCE", false);
        let update_require_password = parse_bool_env("MCHUB_UPDATE_REQUIRE_PASSWORD", false);
        let update_signature_policy = match env_non_empty("MCHUB_UPDATE_SIGNATURE") {
            Some(raw) => mchub_models::UpdateSignaturePolicy::parse(&raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "MCHUB_UPDATE_SIGNATURE must be one of: auto, required, off (got '{raw}')"
                )
            })?,
            None => mchub_models::UpdateSignaturePolicy::Auto,
        };
        let update_trusted_keys = match env_non_empty("MCHUB_UPDATE_TRUSTED_KEYS") {
            Some(raw) => {
                crate::updater::signing::parse_trusted_keys_env(&raw).map_err(anyhow::Error::msg)?
            }
            None => Vec::new(),
        };
        if update_signature_policy == mchub_models::UpdateSignaturePolicy::Required {
            let resolved =
                crate::updater::signing::resolve_trusted_keys(&update_repo, &update_trusted_keys)
                    .map_err(anyhow::Error::msg)?;
            if resolved.is_empty() {
                anyhow::bail!(
                    "MCHUB_UPDATE_SIGNATURE=required requires MCHUB_UPDATE_TRUSTED_KEYS for custom repository '{update_repo}'"
                );
            }
        }
        let update_container_hook_kind = match env_non_empty("MCHUB_UPDATE_CONTAINER_HOOK_KIND") {
            Some(raw) => mchub_models::UpdateContainerHookKind::parse(&raw).ok_or_else(|| {
                anyhow::anyhow!(
                    "MCHUB_UPDATE_CONTAINER_HOOK_KIND must be one of: watchtower, portainer, generic (got '{raw}')"
                )
            })?,
            None => mchub_models::UpdateContainerHookKind::Generic,
        };
        let update_container_hook_token = env_non_empty("MCHUB_UPDATE_CONTAINER_HOOK_TOKEN");
        let update_container_hook = match env_non_empty("MCHUB_UPDATE_CONTAINER_HOOK_URL") {
            Some(raw_url) => Some(
                crate::updater::container_hook::ContainerHookConfig::parse_and_validate(
                    &raw_url,
                    update_container_hook_token,
                    update_container_hook_kind,
                )
                .map_err(anyhow::Error::msg)?,
            ),
            None => None,
        };
        let update_api_base = match env_non_empty("MCHUB_UPDATE_API_BASE") {
            Some(raw) => crate::updater::github::validate_github_base_url(
                "MCHUB_UPDATE_API_BASE",
                &raw,
                false,
            )
            .map_err(anyhow::Error::msg)?,
            None => "https://api.github.com".to_string(),
        };
        let update_download_base = match env_non_empty("MCHUB_UPDATE_DOWNLOAD_BASE") {
            Some(raw) => crate::updater::github::validate_github_base_url(
                "MCHUB_UPDATE_DOWNLOAD_BASE",
                &raw,
                false,
            )
            .map_err(anyhow::Error::msg)?,
            None => "https://github.com".to_string(),
        };
        let update_auto_window = match env_non_empty("MCHUB_UPDATE_AUTO_WINDOW") {
            Some(raw) => Some(
                crate::updater::parse_utc_maintenance_window(&raw)
                    .map_err(|msg| anyhow::anyhow!("Invalid MCHUB_UPDATE_AUTO_WINDOW: {msg}"))?,
            ),
            None => None,
        };
        let update_webhook_secret = env_non_empty("MCHUB_UPDATE_WEBHOOK_SECRET");
        let metrics_enabled = parse_bool_env("MCHUB_METRICS_ENABLED", false);
        let metrics_token = match env_non_empty("MCHUB_METRICS_TOKEN") {
            Some(tok) if tok.len() < 32 => {
                anyhow::bail!("MCHUB_METRICS_TOKEN must be at least 32 characters long");
            }
            other => other,
        };
        let backup_s3 = parse_s3_backup_config_from_env()?;
        let web_push_enabled = parse_bool_env("MCHUB_WEB_PUSH_ENABLED", false);
        let web_push_vapid_public_key = env_non_empty("MCHUB_VAPID_PUBLIC_KEY");
        let web_push_vapid_private_key = env_non_empty("MCHUB_VAPID_PRIVATE_KEY");
        if web_push_vapid_public_key.is_some() != web_push_vapid_private_key.is_some() {
            bail!(
                "MCHUB_VAPID_PUBLIC_KEY and MCHUB_VAPID_PRIVATE_KEY must either both be set or both be omitted"
            );
        }
        let web_push_vapid_subject = match env_non_empty("MCHUB_VAPID_SUBJECT") {
            Some(raw) => {
                if raw.bytes().any(|b| b.is_ascii_control() || b == b' ')
                    || (!raw.starts_with("mailto:") && !raw.starts_with("https://"))
                {
                    bail!("MCHUB_VAPID_SUBJECT must start with 'mailto:' or 'https://' without spaces");
                }
                Some(raw)
            }
            None => None,
        };

        let cfg = Self {
            bind_addr,
            public_url,
            public_origin,
            data_dir,
            dist_dir,
            session_secret,
            session_ttl_hours,
            trust_proxy,
            trusted_proxies,
            jellyfin_url,
            jellyfin_public_url,
            jellyfin_api_key,
            jellyseerr_url,
            jellyseerr_public_url,
            requests_image_via_seerr,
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
            backup_s3_retain_count,
            retention_notif_read_days,
            retention_notif_unread_days,
            retention_audit_days,
            retention_draft_days,
            retention_device_days,
            demo_mode,
            demo_allow_public,
            update_mode_override,
            update_repo,
            update_allowed_authors,
            update_github_token,
            update_check_interval_hours,
            update_root_dir,
            update_state_dir,
            update_service_name,
            update_allow_ui_downgrade,
            update_require_provenance,
            update_require_password,
            update_signature_policy,
            update_trusted_keys,
            update_container_hook,
            update_api_base,
            update_download_base,
            update_allow_insecure_loopback: false,
            update_auto_window,
            update_webhook_secret,
            metrics_enabled,
            metrics_token,
            backup_s3,
            web_push_enabled,
            web_push_vapid_public_key,
            web_push_vapid_private_key,
            web_push_vapid_subject,
            web_push_allow_insecure_loopback: false,
            tube: TubeConfig::from_env()?,
            music: MusicConfig::from_env(),
        };
        cfg.validate_demo_guard()?;
        Ok(cfg)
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
        let build = crate::updater::version::current_build_info(None);
        PublicConfig {
            app_name: "McHub".to_string(),
            public_url: self.public_url.clone(),
            demo_mode: self.demo_mode,
            jellyfin_configured: self.jellyfin_url.is_some(),
            jellyfin_public_url: self.jellyfin_public_url.clone(),
            seerr_configured: self.jellyseerr_url.is_some(),
            tube_enabled: self.tube.enabled,
            music_enabled: self.music.enabled && self.tube.enabled,
            version: Some(build.version),
            build_id: Some(build.build_id),
            build_channel: Some(build.build_channel),
        }
    }
}

fn parse_s3_backup_config_from_env() -> anyhow::Result<Option<S3BackupConfig>> {
    let endpoint_raw = env_non_empty("MCHUB_BACKUP_S3_ENDPOINT");
    let bucket_raw = env_non_empty("MCHUB_BACKUP_S3_BUCKET");
    let access_key = env_non_empty("MCHUB_BACKUP_S3_ACCESS_KEY_ID");
    let secret_key = env_non_empty("MCHUB_BACKUP_S3_SECRET_ACCESS_KEY");
    let any_set = endpoint_raw.is_some()
        || bucket_raw.is_some()
        || access_key.is_some()
        || secret_key.is_some();
    if !any_set {
        return Ok(None);
    }
    let endpoint = validate_http_url(
        "MCHUB_BACKUP_S3_ENDPOINT",
        endpoint_raw.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "MCHUB_BACKUP_S3_ENDPOINT is required when S3 backup settings are configured"
            )
        })?,
    )?;
    let parsed = Url::parse(&endpoint)
        .map_err(|_| anyhow::anyhow!("MCHUB_BACKUP_S3_ENDPOINT is not a valid URL"))?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        bail!("MCHUB_BACKUP_S3_ENDPOINT must not contain embedded credentials");
    }
    if parsed.query().is_some() {
        bail!("MCHUB_BACKUP_S3_ENDPOINT must not contain a query string");
    }
    if parsed.fragment().is_some() {
        bail!("MCHUB_BACKUP_S3_ENDPOINT must not contain a fragment");
    }
    if parsed.scheme() == "http" {
        let is_lo = parsed.host_str().is_some_and(|h| {
            h.eq_ignore_ascii_case("localhost")
                || h.trim_matches(|c| c == '[' || c == ']')
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip.to_canonical().is_loopback())
        });
        if !is_lo {
            tracing::warn!(
                "MCHUB_BACKUP_S3_ENDPOINT uses plaintext http:// for a non-loopback host; prefer https://"
            );
        }
    }
    let bucket = bucket_raw.ok_or_else(|| {
        anyhow::anyhow!("MCHUB_BACKUP_S3_BUCKET is required when S3 backup settings are configured")
    })?;
    let valid_bucket = (3..=63).contains(&bucket.len())
        && bucket
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
        && bucket
            .bytes()
            .next()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && bucket
            .bytes()
            .last()
            .is_some_and(|b| b.is_ascii_alphanumeric())
        && !bucket.contains("..");
    if !valid_bucket {
        bail!(
            "MCHUB_BACKUP_S3_BUCKET must be 3..=63 lowercase alphanumeric, '-', or '.' characters"
        );
    }
    let region = env_non_empty("MCHUB_BACKUP_S3_REGION").unwrap_or_else(|| "us-east-1".to_string());
    if region.len() > 64
        || !region
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        bail!("MCHUB_BACKUP_S3_REGION must contain only lowercase ASCII letters, digits, or '-'");
    }
    let raw_prefix =
        env_non_empty("MCHUB_BACKUP_S3_PREFIX").unwrap_or_else(|| "mchub-backups/".to_string());
    let trimmed_prefix = raw_prefix.trim_matches('/');
    if trimmed_prefix
        .split('/')
        .any(|seg| seg == "." || seg == "..")
        || trimmed_prefix.bytes().any(|b| b.is_ascii_control())
    {
        bail!("MCHUB_BACKUP_S3_PREFIX contains an invalid path segment");
    }
    let prefix = if trimmed_prefix.is_empty() {
        String::new()
    } else {
        format!("{trimmed_prefix}/")
    };
    let access_key_id = access_key.ok_or_else(|| {
        anyhow::anyhow!(
            "MCHUB_BACKUP_S3_ACCESS_KEY_ID is required when S3 backup settings are configured"
        )
    })?;
    let secret_access_key = secret_key.ok_or_else(|| {
        anyhow::anyhow!(
            "MCHUB_BACKUP_S3_SECRET_ACCESS_KEY is required when S3 backup settings are configured"
        )
    })?;
    let path_style = parse_bool_env("MCHUB_BACKUP_S3_PATH_STYLE", true);
    Ok(Some(S3BackupConfig {
        endpoint,
        bucket,
        region,
        prefix,
        access_key_id,
        secret_access_key,
        path_style,
    }))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_cidr_matches_ipv4_ipv6_and_mapped() {
        let lo_v4: IpCidr = "127.0.0.0/8".parse().expect("parse v4 cidr");
        assert!(lo_v4.contains("127.0.0.1".parse().unwrap()));
        assert!(lo_v4.contains("127.255.0.42".parse().unwrap()));
        assert!(lo_v4.contains("::ffff:127.0.0.1".parse().unwrap()));
        assert!(!lo_v4.contains("10.0.0.1".parse().unwrap()));

        let lan: IpCidr = "10.20.0.0/16".parse().expect("parse lan cidr");
        assert!(lan.contains("10.20.99.5".parse().unwrap()));
        assert!(!lan.contains("10.21.0.1".parse().unwrap()));

        let lo_v6: IpCidr = "::1".parse().expect("parse v6 host");
        assert!(lo_v6.contains("::1".parse().unwrap()));
        assert!(!lo_v6.contains("::2".parse().unwrap()));

        let all_v4: IpCidr = "0.0.0.0/0".parse().expect("parse 0/0");
        assert!(all_v4.contains("203.0.113.5".parse().unwrap()));

        assert!("127.0.0.1/33".parse::<IpCidr>().is_err());
        assert!("::1/129".parse::<IpCidr>().is_err());
    }

    #[test]
    fn default_public_url_maps_unspecified_bind_to_localhost() {
        assert_eq!(
            default_public_url_for_bind("0.0.0.0:8080".parse().unwrap()),
            "http://localhost:8080"
        );
        assert_eq!(
            default_public_url_for_bind("[::]:9000".parse().unwrap()),
            "http://localhost:9000"
        );
        assert_eq!(
            default_public_url_for_bind("127.0.0.1:8080".parse().unwrap()),
            "http://127.0.0.1:8080"
        );
        assert_eq!(
            default_public_url_for_bind("[::1]:8080".parse().unwrap()),
            "http://[::1]:8080"
        );
    }

    #[test]
    fn demo_guard_blocks_non_loopback_unless_overridden() {
        let mut cfg = Config::default_for_tests(
            "0.0.0.0:8080".parse().unwrap(),
            PathBuf::from("/tmp/data"),
            PathBuf::from("/tmp/dist"),
        );
        cfg.demo_mode = true;
        cfg.demo_allow_public = false;
        assert!(cfg.validate_demo_guard().is_err());

        cfg.demo_allow_public = true;
        assert!(cfg.validate_demo_guard().is_ok());

        cfg.demo_allow_public = false;
        cfg.bind_addr = "127.0.0.1:8080".parse().unwrap();
        assert!(cfg.validate_demo_guard().is_ok());
    }

    #[test]
    fn debug_impl_redacts_secrets() {
        let mut cfg = Config::default_for_tests(
            "127.0.0.1:8080".parse().unwrap(),
            PathBuf::from("/tmp/data"),
            PathBuf::from("/tmp/dist"),
        );
        cfg.session_secret = Some("super-secret-session-key-1234567890".to_string());
        cfg.jellyfin_api_key = Some("jf-secret-api-key".to_string());
        cfg.alert_telegram_bot_token = Some("123456:telegram-bot-secret".to_string());
        cfg.alert_discord_webhook_url =
            Some("https://discord.com/api/webhooks/1/secret-token".to_string());
        cfg.ingest_webhook_secret = Some("ingest-secret-xyz".to_string());
        cfg.update_webhook_secret = Some("gh-release-webhook-secret".to_string());
        cfg.update_container_hook = Some(
            crate::updater::container_hook::ContainerHookConfig::parse_and_validate(
                "http://watchtower:8080/v1/update?tok=hook-url-secret",
                Some("container-hook-bearer-secret".to_string()),
                mchub_models::UpdateContainerHookKind::Watchtower,
            )
            .expect("valid hook config"),
        );
        cfg.metrics_token = Some("prom-metrics-bearer-token".to_string());
        cfg.backup_s3 = Some(S3BackupConfig {
            endpoint: "https://s3.example.com".to_string(),
            bucket: "mchub-bucket".to_string(),
            region: "us-east-1".to_string(),
            prefix: "mchub/".to_string(),
            access_key_id: "AKIAEXAMPLEACCESSKEY".to_string(),
            secret_access_key: "super-secret-s3-key-value".to_string(),
            path_style: true,
        });
        cfg.web_push_vapid_private_key = Some("vapid-private-secret-scalar".to_string());

        let dbg = format!("{cfg:?}");
        assert!(!dbg.contains("super-secret-session-key"));
        assert!(!dbg.contains("jf-secret-api-key"));
        assert!(!dbg.contains("telegram-bot-secret"));
        assert!(!dbg.contains("secret-token"));
        assert!(!dbg.contains("ingest-secret-xyz"));
        assert!(!dbg.contains("gh-release-webhook-secret"));
        assert!(!dbg.contains("hook-url-secret"));
        assert!(!dbg.contains("container-hook-bearer-secret"));
        assert!(!dbg.contains("prom-metrics-bearer-token"));
        assert!(!dbg.contains("AKIAEXAMPLEACCESSKEY"));
        assert!(!dbg.contains("super-secret-s3-key-value"));
        assert!(!dbg.contains("vapid-private-secret-scalar"));
        assert!(dbg.contains("[REDACTED]"));
    }
}
