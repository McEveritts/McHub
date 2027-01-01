//! Data-driven InnerTube client profile registry.
//!
//! The built-in registry is embedded from `clients.json`. Operators can hot-load
//! corrections without a rebuild through `TUBE_CLIENTS_OVERRIDE_FILE`: the
//! override file uses the same schema, and every profile it lists replaces the
//! built-in profile with the same `key` (or is appended when the key is new).

use crate::error::YouTubeError;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;
use std::path::Path;

/// Embedded default registry.
pub const BUILTIN_CLIENTS_JSON: &str = include_str!("clients.json");

/// Default player fallback chain with the instance's YouTube account (`TUBE_CLIENTS`).
pub const ACCOUNT_PLAYER_CHAIN: [&str; 3] = ["tv_downgraded", "web_account", "tv_samsung"];
/// Default player fallback chain without an account.
pub const ANONYMOUS_PLAYER_CHAIN: [&str; 4] =
    ["visionos", "ios_producer", "tv_samsung", "tv_downgraded"];

/// Profile key of the metadata client used for `next` / `browse` / `search` / comments.
pub const METADATA_CLIENT_KEY: &str = "web";
/// Profile key of the YouTube Music web client (`WEB_REMIX`, metadata only).
pub const WEB_REMIX_CLIENT_KEY: &str = "web_remix";
/// Profile key of the YouTube Music Android client (`ANDROID_MUSIC`, metadata only).
pub const ANDROID_MUSIC_CLIENT_KEY: &str = "android_music";
/// Profile key of the PO-token gated mobile-web fallback.
pub const MWEB_CLIENT_KEY: &str = "mweb";

/// Metadata client identity used for YouTube Music InnerTube calls.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum MusicClient {
    /// Desktop web YouTube Music (`WEB_REMIX` on `music.youtube.com`).
    #[default]
    WebRemix,
    /// Android YouTube Music (`ANDROID_MUSIC`, e.g. line-synced lyrics).
    AndroidMusic,
}

impl MusicClient {
    pub fn key(self) -> &'static str {
        match self {
            Self::WebRemix => WEB_REMIX_CLIENT_KEY,
            Self::AndroidMusic => ANDROID_MUSIC_CLIENT_KEY,
        }
    }
}

const MAX_OVERRIDE_BYTES: u64 = 256 * 1024;

/// What a profile is used for.
#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClientRole {
    /// Used for `/player` extraction in the fallback chain.
    #[default]
    Player,
    /// Used for `next`, `browse`, `search`, comments and URL resolution.
    Metadata,
}

/// One InnerTube client identity: everything needed to build the request
/// context, the HTTP headers, and to decide whether JS / PO tokens are needed.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct ClientProfile {
    pub key: String,
    #[serde(default)]
    pub role: ClientRole,
    pub client_name: String,
    pub client_version: String,
    pub innertube_client_id: u32,
    pub user_agent: String,
    /// `Origin` header; empty = omitted (native app clients send none).
    #[serde(default)]
    pub origin: String,
    /// `Referer` header; empty = omitted.
    #[serde(default)]
    pub referer: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_make: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub os_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub platform: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_form_factor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub android_sdk_version: Option<u32>,
    /// Player JS variant name (key into the registry's `player_variants`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub player_js_variant: Option<String>,
    /// Digits appended to the 5-digit `signatureTimestamp` (downgraded TV
    /// clients send an 8-digit STS such as `20431001`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sts_suffix: Option<String>,
    /// Requires `signatureCipher` / `n` challenge solving through the JSC solver.
    #[serde(default)]
    pub needs_js: bool,
    /// Requires a GVS PO token (only used when a POT provider is configured).
    #[serde(default)]
    pub needs_pot: bool,
    /// Returns streams for "made for kids" videos.
    #[serde(default)]
    pub supports_made_for_kids: bool,
    /// Returns `hlsManifestUrl` for live streams.
    #[serde(default)]
    pub supports_hls: bool,
    /// Re-extracting a video this client already served (after its URLs were
    /// played) yields URLs googlevideo refuses with 403. The engine prefers
    /// other clients when re-extracting / re-minting such videos.
    #[serde(default)]
    pub reextract_unstable: bool,
    /// YouTube takes a browser's cookies from this client, so it can ask with the account.
    #[serde(default)]
    pub supports_cookies: bool,
    /// Route InnerTube requests for this profile to `music.youtube.com` instead
    /// of `www.youtube.com`.
    #[serde(default)]
    pub use_music_host: bool,
    /// Extra keys merged verbatim into `context.client`.
    #[serde(default, skip_serializing_if = "Map::is_empty")]
    pub extra_client_context: Map<String, Value>,
}

impl ClientProfile {
    /// Whether videos can be asked for with the instance's YouTube account. Its cookies are
    /// for `www.youtube.com` only.
    pub fn can_sign_in(&self) -> bool {
        self.role == ClientRole::Player
            && self.supports_cookies
            && !self.needs_pot
            && !self.use_music_host
    }

    /// `context` object for an InnerTube request body.
    pub fn context_json(&self, hl: &str, gl: &str, visitor_data: Option<&str>) -> Value {
        let mut client = Map::new();
        client.insert("clientName".into(), json!(self.client_name));
        client.insert("clientVersion".into(), json!(self.client_version));
        client.insert("hl".into(), json!(hl));
        client.insert("gl".into(), json!(gl));
        client.insert("timeZone".into(), json!("UTC"));
        client.insert("utcOffsetMinutes".into(), json!(0));
        client.insert("userAgent".into(), json!(self.user_agent));
        for (key, value) in [
            ("deviceMake", &self.device_make),
            ("deviceModel", &self.device_model),
            ("osName", &self.os_name),
            ("osVersion", &self.os_version),
            ("platform", &self.platform),
            ("clientFormFactor", &self.client_form_factor),
        ] {
            if let Some(v) = value {
                client.insert(key.into(), json!(v));
            }
        }
        if let Some(sdk) = self.android_sdk_version {
            client.insert("androidSdkVersion".into(), json!(sdk));
        }
        if let Some(vd) = visitor_data.filter(|v| !v.is_empty()) {
            client.insert("visitorData".into(), json!(vd));
        }
        for (k, v) in &self.extra_client_context {
            client.insert(k.clone(), v.clone());
        }
        json!({
            "client": Value::Object(client),
            "user": { "lockedSafetyMode": false },
            "request": { "useSsl": true, "internalExperimentFlags": [] },
        })
    }

    /// HTTP headers for an InnerTube call made as this client.
    pub fn headers(&self, visitor_data: Option<&str>) -> Vec<(&'static str, String)> {
        let mut headers = vec![
            ("User-Agent", self.user_agent.clone()),
            (
                "X-YouTube-Client-Name",
                self.innertube_client_id.to_string(),
            ),
            ("X-YouTube-Client-Version", self.client_version.clone()),
            ("Content-Type", "application/json".to_string()),
            ("Accept", "*/*".to_string()),
            ("Accept-Language", "en-US,en;q=0.9".to_string()),
        ];
        if !self.origin.is_empty() {
            headers.push(("Origin", self.origin.clone()));
        }
        if !self.referer.is_empty() {
            headers.push(("Referer", self.referer.clone()));
        }
        if let Some(vd) = visitor_data.filter(|v| !v.is_empty()) {
            headers.push(("X-Goog-Visitor-Id", vd.to_string()));
        }
        headers
    }

    /// Headers that must accompany media (googlevideo) requests for streams
    /// minted by this client: googlevideo checks the UA for app clients.
    pub fn media_headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = vec![("User-Agent", self.user_agent.clone())];
        if !self.origin.is_empty() {
            headers.push(("Origin", self.origin.clone()));
        }
        if !self.referer.is_empty() {
            headers.push(("Referer", self.referer.clone()));
        }
        headers
    }

    /// The STS value to send for this client given the player's 5-digit STS.
    pub fn effective_sts(&self, sts: u64) -> u64 {
        match self.sts_suffix.as_deref() {
            Some(suffix) if !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()) => {
                format!("{sts}{suffix}").parse().unwrap_or(sts)
            }
            _ => sts,
        }
    }

    fn validate(&self) -> Result<(), YouTubeError> {
        let key_ok = !self.key.is_empty()
            && self.key.len() <= 40
            && self
                .key
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
        if !key_ok {
            return Err(YouTubeError::InvalidInput(format!(
                "client profile key {:?} must be 1-40 chars of [a-z0-9_]",
                self.key
            )));
        }
        if self.client_name.is_empty()
            || self.client_version.is_empty()
            || self.user_agent.is_empty()
        {
            return Err(YouTubeError::InvalidInput(format!(
                "client profile {} is missing client_name / client_version / user_agent",
                self.key
            )));
        }
        let header_safe = |s: &str| !s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0);
        if !header_safe(&self.user_agent)
            || !header_safe(&self.origin)
            || !header_safe(&self.referer)
            || !header_safe(&self.client_version)
        {
            return Err(YouTubeError::InvalidInput(format!(
                "client profile {} contains control characters in a header value",
                self.key
            )));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RegistryFile {
    #[serde(default)]
    schema: u32,
    #[serde(default)]
    revision: String,
    #[serde(default)]
    player_variants: BTreeMap<String, String>,
    #[serde(default)]
    clients: Vec<ClientProfile>,
}

/// Immutable snapshot of all known client profiles.
#[derive(Clone, Debug)]
pub struct ClientRegistry {
    revision: String,
    profiles: Vec<ClientProfile>,
    player_variants: BTreeMap<String, String>,
}

impl ClientRegistry {
    /// Built-in registry only.
    pub fn builtin() -> Result<Self, YouTubeError> {
        Self::from_json(BUILTIN_CLIENTS_JSON)
    }

    /// Parse a complete registry document.
    pub fn from_json(raw: &str) -> Result<Self, YouTubeError> {
        let file: RegistryFile = serde_json::from_str(raw)
            .map_err(|e| YouTubeError::Parse(format!("clients registry: {e}")))?;
        let registry = Self {
            revision: String::new(),
            profiles: Vec::new(),
            player_variants: BTreeMap::new(),
        };
        registry.merged(file)
    }

    /// Built-in registry with an optional override file merged on top.
    pub fn load(override_file: Option<&Path>) -> Result<Self, YouTubeError> {
        let builtin = Self::builtin()?;
        match override_file {
            Some(path) => builtin.with_override_file(path),
            None => Ok(builtin),
        }
    }

    /// Merge an override file (same schema; profiles replace by `key`).
    pub fn with_override_file(&self, path: &Path) -> Result<Self, YouTubeError> {
        let meta = std::fs::metadata(path).map_err(|e| {
            YouTubeError::InvalidInput(format!("clients override {}: {e}", path.display()))
        })?;
        if meta.len() > MAX_OVERRIDE_BYTES {
            return Err(YouTubeError::InvalidInput(format!(
                "clients override {} exceeds {MAX_OVERRIDE_BYTES} bytes",
                path.display()
            )));
        }
        let raw = std::fs::read_to_string(path).map_err(|e| {
            YouTubeError::InvalidInput(format!("clients override {}: {e}", path.display()))
        })?;
        self.with_override_json(&raw)
    }

    /// Merge an override document held in memory.
    pub fn with_override_json(&self, raw: &str) -> Result<Self, YouTubeError> {
        let file: RegistryFile = serde_json::from_str(raw)
            .map_err(|e| YouTubeError::Parse(format!("clients override: {e}")))?;
        self.merged(file)
    }

    fn merged(&self, file: RegistryFile) -> Result<Self, YouTubeError> {
        let mut next = self.clone();
        if !file.revision.is_empty() {
            next.revision = file.revision;
        }
        for (name, path) in file.player_variants {
            let path_ok = !path.is_empty()
                && !path.starts_with('/')
                && !path.contains("..")
                && path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-'));
            if !path_ok {
                return Err(YouTubeError::InvalidInput(format!(
                    "player variant {name:?} has an unsafe path {path:?}"
                )));
            }
            next.player_variants.insert(name, path);
        }
        for profile in file.clients {
            profile.validate()?;
            if let Some(v) = &profile.player_js_variant {
                if !next.player_variants.contains_key(v) {
                    return Err(YouTubeError::InvalidInput(format!(
                        "client {} references unknown player variant {v:?}",
                        profile.key
                    )));
                }
            }
            match next.profiles.iter_mut().find(|p| p.key == profile.key) {
                Some(slot) => *slot = profile,
                None => next.profiles.push(profile),
            }
        }
        Ok(next)
    }

    pub fn revision(&self) -> &str {
        &self.revision
    }

    pub fn profiles(&self) -> &[ClientProfile] {
        &self.profiles
    }

    pub fn get(&self, key: &str) -> Option<&ClientProfile> {
        self.profiles.iter().find(|p| p.key == key)
    }

    /// The metadata (`WEB`) profile used for `next` / `browse` / `search`.
    pub fn metadata_profile(&self) -> Result<&ClientProfile, YouTubeError> {
        self.get(METADATA_CLIENT_KEY)
            .or_else(|| {
                self.profiles
                    .iter()
                    .find(|p| p.role == ClientRole::Metadata)
            })
            .ok_or_else(|| {
                YouTubeError::InvalidInput("client registry has no metadata profile".into())
            })
    }

    /// The requested YouTube Music metadata profile (`WEB_REMIX` or `ANDROID_MUSIC`).
    pub fn music_profile(&self, client: MusicClient) -> Result<&ClientProfile, YouTubeError> {
        let key = client.key();
        self.get(key)
            .filter(|p| p.role == ClientRole::Metadata)
            .ok_or_else(|| {
                YouTubeError::InvalidInput(format!(
                    "client registry has no metadata profile for {key:?}"
                ))
            })
    }

    /// Relative player JS path for a variant name.
    pub fn player_variant_path(&self, variant: &str) -> Option<&str> {
        self.player_variants.get(variant).map(String::as_str)
    }

    pub fn player_variants(&self) -> &BTreeMap<String, String> {
        &self.player_variants
    }

    /// Ordered player fallback chain for asking with the account. `requested` counts only if
    /// every client in it can do that: any other list is from before McHub signed in.
    pub fn account_chain(&self, requested: &[String]) -> Vec<ClientProfile> {
        let default = ACCOUNT_PLAYER_CHAIN.map(String::from);
        let keys = if requested.is_empty() || !self.without_sign_in(requested).is_empty() {
            &default[..]
        } else {
            requested
        };
        let mut chain: Vec<ClientProfile> = Vec::new();
        for profile in keys.iter().filter_map(|key| self.get(key.trim())) {
            if profile.can_sign_in() && !chain.iter().any(|p| p.key == profile.key) {
                chain.push(profile.clone());
            }
        }
        chain
    }

    /// The clients among `requested` that cannot ask with the account.
    pub fn without_sign_in<'a>(&self, requested: &'a [String]) -> Vec<&'a str> {
        let keys = requested.iter().map(|key| key.trim());
        keys.filter(|key| !self.get(key).is_some_and(ClientProfile::can_sign_in))
            .collect()
    }

    /// Ordered player fallback chain for asking without an account. Unknown keys
    /// and metadata-only profiles are skipped; PO-token clients are included only
    /// when a provider is configured, and `mweb` is appended automatically then.
    pub fn player_chain(&self, requested: &[String], pot_configured: bool) -> Vec<ClientProfile> {
        let keys: Vec<String> = if requested.is_empty() {
            ANONYMOUS_PLAYER_CHAIN
                .iter()
                .map(|s| s.to_string())
                .collect()
        } else {
            requested.to_vec()
        };
        let mut chain: Vec<ClientProfile> = Vec::new();
        for key in keys {
            let Some(profile) = self.get(key.trim()) else {
                continue;
            };
            if profile.role != ClientRole::Player || (profile.needs_pot && !pot_configured) {
                continue;
            }
            if !chain.iter().any(|p| p.key == profile.key) {
                chain.push(profile.clone());
            }
        }
        if pot_configured && !chain.iter().any(|p| p.key == MWEB_CLIENT_KEY) {
            if let Some(mweb) = self.get(MWEB_CLIENT_KEY) {
                chain.push(mweb.clone());
            }
        }
        chain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_registry_matches_expected_profiles() {
        let reg = ClientRegistry::builtin().expect("builtin");
        let vision = reg.get("visionos").unwrap();
        assert_eq!(vision.client_name, "VISIONOS");
        assert_eq!(vision.innertube_client_id, 101);
        assert_eq!(vision.client_version, "1.02");
        assert!(!vision.needs_js && !vision.needs_pot);

        let producer = reg.get("ios_producer").unwrap();
        assert_eq!(producer.innertube_client_id, 92);
        assert!(producer.supports_made_for_kids && !producer.needs_js && !producer.needs_pot);

        let samsung = reg.get("tv_samsung").unwrap();
        assert_eq!(samsung.client_name, "TVHTML5");
        assert!(samsung.user_agent.contains("Tizen"));
        assert!(samsung.needs_js && !samsung.needs_pot);

        let downgraded = reg.get("tv_downgraded").unwrap();
        assert_eq!(downgraded.player_js_variant.as_deref(), Some("tcl"));
        assert_eq!(downgraded.effective_sts(20431), 20_431_001);
        assert!(reg.player_variant_path("tcl").is_some());

        let mweb = reg.get("mweb").unwrap();
        assert!(mweb.needs_pot && mweb.needs_js);

        let web = reg.metadata_profile().unwrap();
        let web_account = reg.get("web_account").unwrap();
        assert_eq!(
            web_account.context_json("en", "US", None),
            web.context_json("en", "US", None)
        );
        assert_eq!(web_account.headers(None), web.headers(None));
        assert_eq!(web.client_name, "WEB");
        assert_eq!(web.role, ClientRole::Metadata);
        assert!(!web.use_music_host);

        let remix = reg.music_profile(MusicClient::WebRemix).unwrap();
        assert_eq!(remix.client_name, "WEB_REMIX");
        assert_eq!(remix.innertube_client_id, 67);
        assert_eq!(remix.role, ClientRole::Metadata);
        assert!(remix.use_music_host);
        assert_eq!(remix.origin, "https://music.youtube.com");

        let android_music = reg.music_profile(MusicClient::AndroidMusic).unwrap();
        assert_eq!(android_music.client_name, "ANDROID_MUSIC");
        assert_eq!(android_music.innertube_client_id, 21);
        assert_eq!(android_music.client_version, "7.21.50");
        assert_eq!(android_music.role, ClientRole::Metadata);
        assert!(android_music.use_music_host);
    }

    #[test]
    fn player_chain_respects_pot_and_roles() {
        let reg = ClientRegistry::builtin().unwrap();
        let chain: Vec<String> = reg
            .player_chain(&[], false)
            .into_iter()
            .map(|p| p.key)
            .collect();
        assert_eq!(
            chain,
            vec!["visionos", "ios_producer", "tv_samsung", "tv_downgraded"]
        );

        let chain: Vec<String> = reg
            .player_chain(&[], true)
            .into_iter()
            .map(|p| p.key)
            .collect();
        assert_eq!(chain.last().map(String::as_str), Some("mweb"));

        let requested = vec![
            "web".to_string(),
            "web_remix".to_string(),
            "android_music".to_string(),
            "mweb".to_string(),
            "bogus".to_string(),
            "tv_samsung".to_string(),
        ];
        let chain: Vec<String> = reg
            .player_chain(&requested, false)
            .into_iter()
            .map(|p| p.key)
            .collect();
        assert_eq!(chain, vec!["tv_samsung"]);
    }

    #[test]
    fn only_clients_that_take_cookies_ask_with_the_account() {
        let reg = ClientRegistry::builtin().unwrap();
        let chain = |requested: &[&str]| -> Vec<String> {
            let requested: Vec<String> = requested.iter().map(|s| s.to_string()).collect();
            let chain = reg.account_chain(&requested).into_iter();
            chain.map(|p| p.key).collect()
        };
        assert_eq!(chain(&[]), ACCOUNT_PLAYER_CHAIN);
        assert_eq!(
            chain(&["web_account", " tv_samsung", "web_account"]),
            ["web_account", "tv_samsung"]
        );
        // Lists from before McHub signed in.
        assert_eq!(chain(&["visionos"]), ACCOUNT_PLAYER_CHAIN);
        assert_eq!(chain(&["tv_samsung", "ios_producer"]), ACCOUNT_PLAYER_CHAIN);

        let keys = ["visionos", "tv_samsung", "web", "mweb", "bogus"].map(String::from);
        assert_eq!(
            reg.without_sign_in(&keys),
            ["visionos", "web", "mweb", "bogus"]
        );

        let mut elsewhere = reg.get("web_account").unwrap().clone();
        assert!(elsewhere.can_sign_in());
        elsewhere.use_music_host = true;
        assert!(!elsewhere.can_sign_in());
    }

    #[test]
    fn override_replaces_and_appends_profiles() {
        let reg = ClientRegistry::builtin().unwrap();
        let override_json = r#"{
            "revision": "hotfix-1",
            "player_variants": {"tv_next": "tv-player-next.vflset/tv-player-next.js"},
            "clients": [
              {"key":"visionos","client_name":"VISIONOS","client_version":"1.05","innertube_client_id":101,
               "user_agent":"UA-new"},
              {"key":"android_vr","client_name":"ANDROID_VR","client_version":"1.65.10","innertube_client_id":28,
               "user_agent":"com.google.android.apps.youtube.vr.oculus/1.65.10","player_js_variant":"tv_next"}
            ]
        }"#;
        let merged = reg.with_override_json(override_json).unwrap();
        assert_eq!(merged.revision(), "hotfix-1");
        assert_eq!(merged.get("visionos").unwrap().client_version, "1.05");
        assert!(merged.get("android_vr").is_some());
        assert!(merged.get("tv_samsung").is_some());

        let bad = r#"{"clients":[{"key":"Bad Key","client_name":"X","client_version":"1","innertube_client_id":1,"user_agent":"u"}]}"#;
        assert!(reg.with_override_json(bad).is_err());
        let crlf = r#"{"clients":[{"key":"x","client_name":"X","client_version":"1","innertube_client_id":1,"user_agent":"u\r\nInjected: 1"}]}"#;
        assert!(reg.with_override_json(crlf).is_err());
        let traversal = r#"{"player_variants":{"evil":"../../etc/passwd"}}"#;
        assert!(reg.with_override_json(traversal).is_err());
    }

    #[test]
    fn override_file_round_trip() {
        let dir = std::env::temp_dir().join(format!("mchub-yt-clients-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("override.json");
        std::fs::write(
            &path,
            r#"{"clients":[{"key":"tv_samsung","client_name":"TVHTML5","client_version":"7.1","innertube_client_id":7,"user_agent":"UA","needs_js":true,"player_js_variant":"tv"}]}"#,
        )
        .unwrap();
        let reg = ClientRegistry::load(Some(&path)).unwrap();
        assert_eq!(reg.get("tv_samsung").unwrap().client_version, "7.1");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn context_and_headers() {
        let reg = ClientRegistry::builtin().unwrap();
        let samsung = reg.get("tv_samsung").unwrap();
        let ctx = samsung.context_json("en", "US", Some("CgtWSVM"));
        assert_eq!(ctx["client"]["clientName"], "TVHTML5");
        assert_eq!(ctx["client"]["visitorData"], "CgtWSVM");
        assert_eq!(ctx["client"]["hl"], "en");
        let headers = samsung.headers(Some("CgtWSVM"));
        assert!(headers
            .iter()
            .any(|(k, v)| *k == "X-YouTube-Client-Name" && v == "7"));
        assert!(headers
            .iter()
            .any(|(k, v)| *k == "Origin" && v == "https://www.youtube.com"));
        assert!(headers.iter().any(|(k, _)| *k == "X-Goog-Visitor-Id"));
        let vision = reg.get("visionos").unwrap();
        assert!(!vision.headers(None).iter().any(|(k, _)| *k == "Origin"));
    }
}
