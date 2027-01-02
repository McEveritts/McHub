//! Native self-contained YouTube server subsystem (`/api/hub/tube/*`).
//!
//! Module map:
//! - [`cache`]: ephemeral `tube-cache.sqlite` (player/JS/feed caches) + bounded thumbnail disk cache.
//! - [`youtube_account`]: the one YouTube account the whole instance asks for videos with.
//! - [`keeper`]: optional local Unix-socket client for refreshing that account from a dedicated
//!   browser profile on demand.
//! - [`account`]: per-user state in `mchub.sqlite` (subscriptions, groups, history, playlists, prefs).
//! - [`sponsorblock`]: privacy-preserving SponsorBlock lookups, votes and submissions.
//! - [`dearrow`]: DeArrow titles/thumbnails and Return YouTube Dislike counts.
//! - [`extras`]: the two above for a page that waits for them only a moment.
//! - [`import_review`]: pending subscription import review (storage + handlers).
//! - [`channel_kinds`] / [`classify`]: official-artist lookup results and their background worker.
//! - [`filters`]: server-side clutter / content filter engine.
//! - [`taste`]: per-person ranking maths (pure functions, no I/O).
//! - [`signals`]: what the ranking learns from, stored per person in `mchub.sqlite`.
//! - [`for_you`]: the "For you" page, autoplay picks and the server-popular list.
//! - [`party`]: in-memory real-time watch parties.
//! - [`archive`]: "Save to Jellyfin" archival jobs.
//! - [`pot_helper`]: starts and supervises the PO-token helper shipped with releases.
//! - [`demo`]: deterministic `MCHUB_DEMO_MODE` fixtures.
//! - [`demo_live`]: the demo broadcast.
//! - [`service`]: `TubeService` (engine + stores), auth cache, stream guard, RSS breaker.
//! - [`proxy`]: sealed same-origin media / caption / image proxies.
//! - [`hls`]: broadcasts as HLS: shared compact playlists, segments through [`media_cache`].
//! - [`media_cache`]: media shared between viewers, readable while it is still arriving.
//! - [`prefetch`]: gets a video ready that somebody is about to open.
//! - [`ranges`]: one byte range from googlevideo, kept going when upstream breaks or refuses.
//! - [`segments`]: where the segments of a file are, read from its index.
//! - [`relay`]: serves ranges through the cache and fetches what each viewer asks for next.
//! - [`warm`]: fetches the start of a video before the player asks for it.
//! - [`live`]: broadcasts as DASH, with one upstream poll per broadcast.
//! - [`feed`]: background RSS feed scheduler and on-demand refresh.
//! - [`upkeep`]: renews the visitor session before a viewer has to wait for it.
//! - [`pages`]: YouTube's answers for search, channel, playlist and comment pages, kept briefly.
//! - [`images`]: signed image proxy with one download per image.
//! - [`flights`]: one task per key, however many people ask.
//! - [`routes`]: the `/api/hub/tube/*` Axum router.

pub mod account;
pub mod archive;
pub mod cache;
pub mod channel_kinds;
pub mod classify;
pub mod dearrow;
pub mod demo;
pub mod demo_live;
pub mod extras;
pub mod feed;
pub mod filters;
pub mod flights;
pub mod for_you;
pub mod hls;
pub mod images;
pub mod import_review;
pub mod keeper;
pub mod live;
pub mod media_cache;
pub mod pages;
pub mod party;
pub mod pot_helper;
pub mod prefetch;
pub mod proxy;
pub mod ranges;
pub mod relay;
pub mod routes;
pub mod segments;
pub mod service;
pub mod signals;
pub mod sponsorblock;
pub mod taste;
pub mod upkeep;
pub mod warm;
pub mod youtube_account;

use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{DateTime, SecondsFormat, Utc};
use rand::rngs::SysRng;
use rand::TryRng;
use sha2::{Digest, Sha256};
use std::sync::{Mutex, MutexGuard};

/// Signature domain for `/api/hub/tube/img/{kind}/{id}?sig=...` proxy URLs.
pub const IMG_SIG_DOMAIN: &str = "mchub-tube-img-v1";
/// Path prefix of the signed image proxy route.
pub const IMG_ROUTE_PREFIX: &str = "/api/hub/tube/img";
/// Path prefix of the demo-mode media route (`/api/hub/tube/demo-media/{video_id}[/asset]`).
pub const DEMO_MEDIA_ROUTE_PREFIX: &str = "/api/hub/tube/demo-media";

/// Image kind: `id` is an 11-char YouTube video id (route maps it to `i.ytimg.com/vi/{id}/…`).
pub const IMG_KIND_VIDEO: &str = "vi";
/// Image kind: `id` is a base64url-encoded upstream `https://` URL on an allowlisted host
/// (channel avatars, banners, DeArrow thumbnails, playlist covers).
pub const IMG_KIND_REMOTE: &str = "r";
/// Demo-mode image kind: `id` is a demo channel id; route serves `demo::demo_image_svg`.
pub const IMG_KIND_DEMO_AVATAR: &str = "dav";
/// Demo-mode image kind: `id` is a demo channel id (channel banner art).
pub const IMG_KIND_DEMO_BANNER: &str = "dbn";

/// Upstream image hosts the proxy may fetch for [`IMG_KIND_REMOTE`] refs.
pub const ALLOWED_REMOTE_IMG_HOSTS: [&str; 8] = [
    "i.ytimg.com",
    "i1.ytimg.com",
    "i9.ytimg.com",
    "yt3.ggpht.com",
    "yt3.googleusercontent.com",
    "yt4.ggpht.com",
    "lh3.googleusercontent.com",
    "dearrow-thumb.ajay.app",
];

/// Per-user watch progress marker used by feed annotation and the filter engine.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TubeWatchedMark {
    pub position_secs: f64,
    pub duration_secs: f64,
    pub completed: bool,
}

/// Locks `m`, also after a holder panicked: these locks guard caches and bookkeeping that are never
/// left half changed.
pub(crate) fn lock<T: ?Sized>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn now_unix() -> i64 {
    Utc::now().timestamp()
}

pub(crate) fn now_unix_ms() -> i64 {
    Utc::now().timestamp_millis()
}

/// Formats unix seconds as an RFC 3339 UTC string (`None` for out-of-range values).
pub fn unix_to_iso(secs: i64) -> Option<String> {
    DateTime::<Utc>::from_timestamp(secs, 0).map(|dt| dt.to_rfc3339_opts(SecondsFormat::Secs, true))
}

/// Parses an RFC 3339 timestamp into unix seconds.
pub fn iso_to_unix(raw: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(raw.trim())
        .ok()
        .map(|dt| dt.timestamp())
}

/// Lowercase hex SHA-256 digest of `input`.
pub fn sha256_hex(input: &str) -> String {
    hex::encode(Sha256::digest(input.as_bytes()))
}

/// 4-char SHA-256 hash prefix used by SponsorBlock/DeArrow k-anonymity lookups.
pub fn video_hash_prefix(video_id: &str) -> String {
    let mut full = sha256_hex(video_id);
    full.truncate(4);
    full
}

/// Cryptographically random lowercase hex string of `bytes * 2` characters.
pub(crate) fn random_hex(bytes: usize) -> ApiResult<String> {
    let mut buf = vec![0u8; bytes];
    SysRng
        .try_fill_bytes(&mut buf)
        .map_err(|e| ApiError::Internal(format!("OS RNG failure: {e}")))?;
    Ok(hex::encode(buf))
}

/// Replaces control characters with spaces, collapses surrounding whitespace and truncates
/// to `max_chars` Unicode scalar values.
pub(crate) fn clean_text(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.trim().chars().take(max_chars).collect::<String>()
}

pub(crate) fn finite_non_negative(value: f64) -> f64 {
    if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    }
}

fn img_sig_payload(kind: &str, id: &str) -> String {
    format!("{kind}/{id}")
}

/// Builds a signed, cookie-free image proxy URL: `/api/hub/tube/img/{kind}/{id}?sig=...`.
pub fn signed_img_url(crypto: &Crypto, kind: &str, id: &str) -> String {
    let sig = crypto.sign_deterministic_hex(IMG_SIG_DOMAIN, &img_sig_payload(kind, id));
    format!(
        "{IMG_ROUTE_PREFIX}/{}/{}?sig={sig}",
        urlencoding::encode(kind),
        urlencoding::encode(id)
    )
}

/// Constant-time verification of a [`signed_img_url`] signature.
pub fn verify_img_sig(crypto: &Crypto, kind: &str, id: &str, sig: &str) -> bool {
    crypto.verify_deterministic_hex(IMG_SIG_DOMAIN, &img_sig_payload(kind, id), sig)
}

/// Signed proxy URL for a video thumbnail.
pub fn video_thumbnail_url(crypto: &Crypto, video_id: &str) -> String {
    signed_img_url(crypto, IMG_KIND_VIDEO, video_id)
}

/// Returns the normalized URL when `raw` is an `https://` URL on an allowlisted image host.
pub fn allowed_remote_img_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let candidate = if let Some(rest) = trimmed.strip_prefix("//") {
        format!("https://{rest}")
    } else {
        trimmed.to_string()
    };
    let parsed = url::Url::parse(&candidate).ok()?;
    if parsed.scheme() != "https" || !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    if parsed.port().is_some_and(|p| p != 443) {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if !ALLOWED_REMOTE_IMG_HOSTS.contains(&host.as_str()) {
        return None;
    }
    Some(parsed.to_string())
}

/// Signs an upstream image URL as an [`IMG_KIND_REMOTE`] proxy URL (`None` if not allowlisted).
pub fn signed_remote_img_url(crypto: &Crypto, upstream_url: &str) -> Option<String> {
    let normalized = allowed_remote_img_url(upstream_url)?;
    let id = URL_SAFE_NO_PAD.encode(normalized.as_bytes());
    Some(signed_img_url(crypto, IMG_KIND_REMOTE, &id))
}

/// Decodes and re-validates an [`IMG_KIND_REMOTE`] id back into its upstream URL.
pub fn decode_remote_img_ref(id: &str) -> Option<String> {
    if id.len() > 4096 {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(id.as_bytes()).ok()?;
    let raw = String::from_utf8(bytes).ok()?;
    allowed_remote_img_url(&raw)
}

/// Validates a local `/api/hub/tube/img/{kind}/{id}[?sig=<32 hex>]` path strictly:
/// rejects `%`-encoding (such as `%2e%2e`), extra path segments, non-image kinds, and
/// unexpected query parameters so stored image URLs can never pivot to another API route.
pub fn is_safe_local_img_url(raw: &str) -> bool {
    let Some(rest) = raw
        .strip_prefix(IMG_ROUTE_PREFIX)
        .and_then(|s| s.strip_prefix('/'))
    else {
        return false;
    };
    if raw.contains('%') || raw.contains("..") || raw.contains('\\') || raw.contains('#') {
        return false;
    }
    let (path, query) = match rest.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (rest, None),
    };
    let Some((kind, id)) = path.split_once('/') else {
        return false;
    };
    if id.is_empty() || id.contains('/') {
        return false;
    }
    let valid_id = match kind {
        IMG_KIND_VIDEO | IMG_KIND_DEMO_AVATAR | IMG_KIND_DEMO_BANNER => {
            id.len() <= 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        }
        IMG_KIND_REMOTE => {
            id.len() <= 2048
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                && decode_remote_img_ref(id).is_some()
        }
        _ => false,
    };
    if !valid_id {
        return false;
    }
    match query {
        None => true,
        Some(q) => q.strip_prefix("sig=").is_some_and(|sig| {
            sig.len() == 32 && sig.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        }),
    }
}

/// Passes through validated local `/api/hub/tube/img/*` URLs and signs allowlisted remote image URLs.
pub fn proxied_img_url(crypto: &Crypto, raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if is_safe_local_img_url(trimmed) {
        return Some(trimmed.to_string());
    }
    signed_remote_img_url(crypto, trimmed)
}

/// Normalizes a client- or upstream-supplied image URL for storage: signed remote proxy URLs
/// are decoded back to their upstream URL (so stored data survives key rotation), allowlisted
/// upstream URLs are kept, validated local `/api/hub/tube/img/` paths are kept verbatim, and
/// anything else is dropped.
pub fn normalize_stored_img_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > 2048 {
        return None;
    }
    let remote_prefix = format!("{IMG_ROUTE_PREFIX}/{IMG_KIND_REMOTE}/");
    if let Some(rest) = trimmed.strip_prefix(&remote_prefix) {
        if trimmed.contains('%') || trimmed.contains("..") {
            return None;
        }
        let id = rest.split('?').next().unwrap_or_default();
        if id.contains('/') {
            return None;
        }
        return decode_remote_img_ref(id);
    }
    if trimmed.starts_with(IMG_ROUTE_PREFIX) {
        return is_safe_local_img_url(trimmed).then(|| trimmed.to_string());
    }
    allowed_remote_img_url(trimmed)
}

/// Human-friendly relative time (`"3 hours ago"`) for unix seconds relative to `now`.
pub fn relative_time_text(published_unix: i64, now_unix: i64) -> String {
    let delta = (now_unix - published_unix).max(0);
    let (value, unit) = if delta < 60 {
        return "just now".to_string();
    } else if delta < 3_600 {
        (delta / 60, "minute")
    } else if delta < 86_400 {
        (delta / 3_600, "hour")
    } else if delta < 7 * 86_400 {
        (delta / 86_400, "day")
    } else if delta < 30 * 86_400 {
        (delta / (7 * 86_400), "week")
    } else if delta < 365 * 86_400 {
        (delta / (30 * 86_400), "month")
    } else {
        (delta / (365 * 86_400), "year")
    };
    if value == 1 {
        format!("1 {unit} ago")
    } else {
        format!("{value} {unit}s ago")
    }
}

#[cfg(test)]
pub(crate) fn test_crypto() -> Crypto {
    Crypto::from_key_bytes([7u8; 32])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn signed_img_urls_roundtrip_and_reject_tampering() {
        let crypto = test_crypto();
        let url = signed_img_url(&crypto, IMG_KIND_VIDEO, "dQw4w9WgXcQ");
        assert!(url.starts_with("/api/hub/tube/img/vi/dQw4w9WgXcQ?sig="));
        let sig = url.rsplit("sig=").next().unwrap();
        assert!(verify_img_sig(&crypto, IMG_KIND_VIDEO, "dQw4w9WgXcQ", sig));
        assert!(!verify_img_sig(&crypto, IMG_KIND_VIDEO, "dQw4w9WgXcR", sig));
        assert!(!verify_img_sig(
            &crypto,
            IMG_KIND_REMOTE,
            "dQw4w9WgXcQ",
            sig
        ));
    }

    #[test]
    fn remote_img_refs_enforce_allowlist() {
        let crypto = test_crypto();
        assert!(signed_remote_img_url(&crypto, "https://evil.example/x.jpg").is_none());
        assert!(signed_remote_img_url(&crypto, "http://yt3.ggpht.com/a").is_none());
        assert!(signed_remote_img_url(&crypto, "https://yt3.ggpht.com:8443/a").is_none());
        let url = signed_remote_img_url(&crypto, "//yt3.ggpht.com/abc=s88").expect("allowed");
        let id = url
            .trim_start_matches("/api/hub/tube/img/r/")
            .split('?')
            .next()
            .unwrap();
        assert_eq!(
            decode_remote_img_ref(id).as_deref(),
            Some("https://yt3.ggpht.com/abc=s88")
        );
        let signed_vi = signed_img_url(&crypto, IMG_KIND_VIDEO, "dQw4w9WgXcQ");
        assert_eq!(
            proxied_img_url(&crypto, &signed_vi).as_deref(),
            Some(signed_vi.as_str())
        );
        // Encoded traversal and arbitrary `/api/hub/tube/*` paths must be rejected.
        assert!(normalize_stored_img_url("/api/hub/tube/img/%2e%2e/watch/dQw4w9WgXcQ").is_none());
        assert!(proxied_img_url(&crypto, "/api/hub/tube/img/%2e%2e/watch/dQw4w9WgXcQ").is_none());
        assert!(proxied_img_url(&crypto, "/api/hub/tube/watch/dQw4w9WgXcQ?refresh=1").is_none());
        assert!(normalize_stored_img_url("/api/hub/tube/img/vi/abc?sig=nothex").is_none());
        assert!(normalize_stored_img_url("/api/hub/tube/img/evil/abc").is_none());
    }

    #[test]
    fn helpers_behave() {
        assert_eq!(video_hash_prefix("dQw4w9WgXcQ").len(), 4);
        assert_eq!(clean_text("  a\u{0}b\n ", 10), "a b");
        assert_eq!(clean_text("abcdef", 3), "abc");
        assert_eq!(relative_time_text(0, 30), "just now");
        assert_eq!(relative_time_text(0, 7_200), "2 hours ago");
        assert_eq!(relative_time_text(0, 86_400), "1 day ago");
        assert_eq!(random_hex(16).unwrap().len(), 32);
        let iso = unix_to_iso(1_700_000_000).unwrap();
        assert_eq!(iso_to_unix(&iso), Some(1_700_000_000));
    }
}
