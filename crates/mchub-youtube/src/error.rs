//! Error type shared by every layer of the YouTube engine.

use thiserror::Error;

/// Every failure the engine can surface to `mchub-server`.
///
/// The enum is `Clone` so single-flight coordinators can fan the same result
/// out to every concurrent waiter.
#[derive(Clone, Debug, Error, PartialEq, Eq)]
pub enum YouTubeError {
    /// Caller supplied an id, cursor, URL, or option that failed validation.
    #[error("invalid input: {0}")]
    InvalidInput(String),
    /// The upstream object (video, channel, playlist, format) does not exist.
    #[error("not found: {0}")]
    NotFound(String),
    /// `playabilityStatus` was not `OK` (age gate, region lock, premiere, ...).
    #[error("video is not playable ({status}): {reason}")]
    Playability { status: String, reason: String },
    /// YouTube asked us to "confirm you're not a bot" (or returned 403 on InnerTube).
    #[error("bot check: {0}")]
    BotCheck(String),
    /// HTTP 429 or a local politeness/circuit-breaker refusal.
    #[error("rate limited: {0}")]
    RateLimited(String),
    /// Videos are only asked for with the instance's YouTube account, and there is none or
    /// YouTube no longer accepts it.
    #[error("youtube account needed: {0}")]
    AccountRequired(String),
    /// Transport error, timeout, or unexpected upstream HTTP status.
    #[error("network error: {0}")]
    Network(String),
    /// An upstream URL failed strict egress validation.
    #[error("invalid upstream url: {0}")]
    InvalidUpstreamUrl(String),
    /// The JS challenge solver (EJS on QuickJS) failed or is disabled.
    #[error("js challenge solver failed: {0}")]
    JscFailed(String),
    /// A PO token was required but the provider is missing or failing.
    #[error("po token unavailable: {0}")]
    PotUnavailable(String),
    /// Upstream returned a document we could not understand.
    #[error("parse error: {0}")]
    Parse(String),
    /// Every client in the fallback chain returned zero usable formats.
    #[error("no playable formats")]
    NoPlayableFormats,
}

impl YouTubeError {
    /// Stable machine-readable discriminant (for logs / health payloads).
    pub fn kind(&self) -> &'static str {
        match self {
            Self::InvalidInput(_) => "invalid_input",
            Self::NotFound(_) => "not_found",
            Self::Playability { .. } => "playability",
            Self::BotCheck(_) => "bot_check",
            Self::RateLimited(_) => "rate_limited",
            Self::AccountRequired(_) => "account_required",
            Self::Network(_) => "network",
            Self::InvalidUpstreamUrl(_) => "invalid_upstream_url",
            Self::JscFailed(_) => "jsc_failed",
            Self::PotUnavailable(_) => "pot_unavailable",
            Self::Parse(_) => "parse",
            Self::NoPlayableFormats => "no_playable_formats",
        }
    }

    /// True when McHub itself held the request back, so that YouTube never saw it.
    pub fn is_local_refusal(&self) -> bool {
        matches!(self, Self::RateLimited(msg) if msg.contains("politeness gate")
            || msg.contains("cooling down")
            || msg.contains("background polling paused"))
    }

    /// Suggested HTTP status for `mchub-server` to map this error onto.
    pub fn http_status_hint(&self) -> u16 {
        match self {
            Self::InvalidInput(_) => 400,
            Self::NotFound(_) => 404,
            Self::Playability { .. } if self.is_client_refusal() => 503,
            Self::Playability { .. } => 451,
            Self::BotCheck(_) | Self::RateLimited(_) | Self::AccountRequired(_) => 503,
            Self::Network(_) | Self::InvalidUpstreamUrl(_) | Self::Parse(_) => 502,
            Self::JscFailed(_) | Self::PotUnavailable(_) | Self::NoPlayableFormats => 502,
        }
    }

    /// True when the failure is YouTube pushing back on *us* (bot check / 429);
    /// these trip the per-client circuit breaker immediately.
    pub fn is_bot_or_rate_limit(&self) -> bool {
        matches!(self, Self::BotCheck(_) | Self::RateLimited(_))
    }

    /// True when retrying with another InnerTube client cannot help
    /// (bad input, removed/private video, premiere not started yet, no account to ask with).
    pub fn is_definitive(&self) -> bool {
        match self {
            Self::InvalidInput(_) | Self::NotFound(_) | Self::AccountRequired(_) => true,
            _ => self.is_live_offline(),
        }
    }

    /// "The page needs to be reloaded": how some clients answer for every broadcast. It is about
    /// the client, not about the video.
    pub fn is_client_refusal(&self) -> bool {
        matches!(self, Self::Playability { reason, .. }
            if reason.to_ascii_lowercase().contains("needs to be reloaded"))
    }

    /// The broadcast or premiere has not started, or is off the air for the moment.
    pub fn is_live_offline(&self) -> bool {
        matches!(self, Self::Playability { status, .. } if status == "LIVE_STREAM_OFFLINE")
    }

    /// Ranking used when aggregating failures across a client chain: the most
    /// informative error wins (a real playability reason beats a timeout).
    pub(crate) fn severity_rank(&self) -> u8 {
        match self {
            Self::InvalidInput(_) => 100,
            Self::AccountRequired(_) => 95,
            Self::NotFound(_) => 90,
            Self::Playability { .. } if self.is_client_refusal() => 5,
            Self::Playability { .. } => 80,
            Self::BotCheck(_) => 70,
            Self::RateLimited(_) => 60,
            Self::JscFailed(_) => 50,
            Self::PotUnavailable(_) => 45,
            Self::NoPlayableFormats => 40,
            Self::InvalidUpstreamUrl(_) => 30,
            Self::Parse(_) => 20,
            Self::Network(_) => 10,
        }
    }
}

impl From<reqwest::Error> for YouTubeError {
    fn from(err: reqwest::Error) -> Self {
        if err.is_timeout() {
            return Self::Network(format!("timeout: {}", redact_reqwest(&err)));
        }
        if let Some(status) = err.status() {
            return match status.as_u16() {
                429 => Self::RateLimited(format!("HTTP 429: {}", redact_reqwest(&err))),
                404 => Self::NotFound(format!("HTTP 404: {}", redact_reqwest(&err))),
                _ => Self::Network(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    redact_reqwest(&err)
                )),
            };
        }
        Self::Network(redact_reqwest(&err))
    }
}

impl From<serde_json::Error> for YouTubeError {
    fn from(err: serde_json::Error) -> Self {
        Self::Parse(format!("json: {err}"))
    }
}

/// reqwest error strings embed the full request URL (signed googlevideo
/// URLs, PO tokens); strip it so secrets never reach logs or API responses.
/// Manifest URLs carry the signature and our address in their path, not in the query.
fn redact_reqwest(err: &reqwest::Error) -> String {
    let mut text = err.to_string();
    if let Some(url) = err.url() {
        let full = url.as_str();
        let redacted = format!("{}://{}", url.scheme(), url.host_str().unwrap_or("?"));
        text = text.replace(full, &redacted);
    }
    text
}

/// Pick the most informative error from a list of per-client failures.
pub(crate) fn most_severe(errors: Vec<YouTubeError>) -> YouTubeError {
    errors
        .into_iter()
        .max_by_key(YouTubeError::severity_rank)
        .unwrap_or(YouTubeError::NoPlayableFormats)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classification_helpers() {
        assert!(YouTubeError::BotCheck("x".into()).is_bot_or_rate_limit());
        assert!(YouTubeError::RateLimited("x".into()).is_bot_or_rate_limit());
        assert!(!YouTubeError::Network("x".into()).is_bot_or_rate_limit());
        assert!(YouTubeError::NotFound("x".into()).is_definitive());
        let signed_out = YouTubeError::AccountRequired("x".into());
        assert!(signed_out.is_definitive() && !signed_out.is_bot_or_rate_limit());
        assert_eq!(signed_out.http_status_hint(), 503);
        assert!(YouTubeError::Playability {
            status: "LIVE_STREAM_OFFLINE".into(),
            reason: "Premieres soon".into()
        }
        .is_definitive());
        assert!(!YouTubeError::Playability {
            status: "UNPLAYABLE".into(),
            reason: "x".into()
        }
        .is_definitive());
        assert_eq!(
            YouTubeError::InvalidInput("x".into()).http_status_hint(),
            400
        );
        assert_eq!(
            YouTubeError::NoPlayableFormats.kind(),
            "no_playable_formats"
        );
    }

    #[test]
    fn most_severe_prefers_playability_over_network() {
        let picked = most_severe(vec![
            YouTubeError::Network("timeout".into()),
            YouTubeError::Playability {
                status: "LOGIN_REQUIRED".into(),
                reason: "age".into(),
            },
            YouTubeError::JscFailed("x".into()),
        ]);
        assert_eq!(picked.kind(), "playability");
        assert_eq!(most_severe(Vec::new()), YouTubeError::NoPlayableFormats);
    }

    #[tokio::test]
    async fn urls_in_errors_are_cut_after_the_host() {
        // Refused before anything is sent.
        let http = reqwest::Client::builder().https_only(true).build().unwrap();
        let url = "http://manifest.googlevideo.com/api/manifest/ip/192.0.2.7/sig/SECRET/index.m3u8?pot=TOKEN";
        let err = http.get(url).send().await.unwrap_err();
        assert!(err.to_string().contains("SECRET"), "{err}");
        let text = YouTubeError::from(err).to_string();
        assert!(text.contains("http://manifest.googlevideo.com"), "{text}");
        for secret in ["192.0.2.7", "SECRET", "TOKEN"] {
            assert!(!text.contains(secret), "{text}");
        }
    }
}
