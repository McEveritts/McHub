//! InnerTube v1 transport plus request builders and response parsers.

pub mod browse;
pub mod comments;
pub mod parse;
pub mod player;
pub mod search;

use crate::clients::ClientProfile;
use crate::error::YouTubeError;
use crate::limits::{Lane, PolitenessGate};
use crate::session::VisitorSessionManager;
use crate::util::read_text_limited;
use serde_json::Value;
use std::sync::Arc;

/// Base URL of the InnerTube v1 API.
pub const YOUTUBEI_BASE: &str = "https://www.youtube.com/youtubei/v1/";
/// Largest JSON response accepted.
pub const MAX_JSON_BODY: usize = 16 * 1024 * 1024;

/// InnerTube endpoints this crate is allowed to call.
pub const ALLOWED_ENDPOINTS: [&str; 6] = [
    "player",
    "next",
    "browse",
    "search",
    "navigation/resolve_url",
    "visitor_id",
];

/// Validate an opaque continuation cursor.
pub fn validate_cursor(cursor: &str) -> Result<&str, YouTubeError> {
    let ok = !cursor.is_empty()
        && cursor.len() <= 8192
        && cursor
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'%' | b'='));
    if ok {
        Ok(cursor)
    } else {
        Err(YouTubeError::InvalidInput(
            "invalid continuation cursor".into(),
        ))
    }
}

/// Map an InnerTube HTTP status to an error (`None` = success).
pub fn status_error(status: u16, endpoint: &str) -> Option<YouTubeError> {
    match status {
        200..=299 => None,
        429 => Some(YouTubeError::RateLimited(format!("{endpoint}: HTTP 429"))),
        403 => Some(YouTubeError::BotCheck(format!("{endpoint}: HTTP 403"))),
        404 => Some(YouTubeError::NotFound(format!("{endpoint}: HTTP 404"))),
        400 => Some(YouTubeError::InvalidInput(format!(
            "{endpoint}: upstream rejected the request (HTTP 400)"
        ))),
        _ => Some(YouTubeError::Network(format!("{endpoint}: HTTP {status}"))),
    }
}

/// Map an InnerTube JSON `error` object (some failures return 200 + error).
pub fn json_error(json: &Value, endpoint: &str) -> Option<YouTubeError> {
    let err = json.get("error")?;
    let code = err.get("code").and_then(Value::as_u64).unwrap_or(0) as u16;
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or("unknown error");
    Some(match status_error(code, endpoint) {
        Some(YouTubeError::NotFound(_)) => YouTubeError::NotFound(format!("{endpoint}: {message}")),
        Some(YouTubeError::InvalidInput(_)) => {
            YouTubeError::InvalidInput(format!("{endpoint}: {message}"))
        }
        Some(other) => other,
        None => YouTubeError::Parse(format!("{endpoint}: {message}")),
    })
}

/// Shared InnerTube caller: politeness gate, visitor session, headers, limits.
#[derive(Debug)]
pub struct InnerTubeApi {
    http: reqwest::Client,
    gate: Arc<PolitenessGate>,
    visitor: Arc<VisitorSessionManager>,
    hl: String,
    gl: String,
}

impl InnerTubeApi {
    pub fn new(
        http: reqwest::Client,
        gate: Arc<PolitenessGate>,
        visitor: Arc<VisitorSessionManager>,
        hl: &str,
        gl: &str,
    ) -> Self {
        let sanitize = |raw: &str, fallback: &str| {
            let ok = (2..=8).contains(&raw.len())
                && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-');
            if ok {
                raw.to_string()
            } else {
                fallback.to_string()
            }
        };
        Self {
            http,
            gate,
            visitor,
            hl: sanitize(hl, "en"),
            gl: sanitize(gl, "US"),
        }
    }

    pub fn http(&self) -> &reqwest::Client {
        &self.http
    }

    pub fn gate(&self) -> &Arc<PolitenessGate> {
        &self.gate
    }

    pub fn visitor(&self) -> &Arc<VisitorSessionManager> {
        &self.visitor
    }

    pub fn hl(&self) -> &str {
        &self.hl
    }

    pub fn gl(&self) -> &str {
        &self.gl
    }

    async fn permit(&self, lane: Lane) -> Result<crate::limits::GatePermit, YouTubeError> {
        self.gate.acquire(lane).await.ok_or_else(|| {
            YouTubeError::RateLimited("politeness gate busy (opportunistic lane)".into())
        })
    }

    /// Current (or freshly bootstrapped) visitor data; failures degrade to none.
    pub async fn visitor_data(&self, metadata_profile: &ClientProfile) -> Option<String> {
        self.visitor
            .ensure(&self.http, metadata_profile, &self.hl, &self.gl)
            .await
            .ok()
    }

    /// POST `youtubei/v1/{endpoint}` as `profile`. `body` must be an object;
    /// its `context` is filled in here.
    pub async fn call(
        &self,
        endpoint: &str,
        profile: &ClientProfile,
        metadata_profile: &ClientProfile,
        mut body: Value,
        lane: Lane,
    ) -> Result<Value, YouTubeError> {
        if !ALLOWED_ENDPOINTS.contains(&endpoint) {
            return Err(YouTubeError::InvalidInput(format!(
                "endpoint {endpoint} is not allowed"
            )));
        }
        if !body.is_object() {
            return Err(YouTubeError::InvalidInput(
                "innertube body must be a JSON object".into(),
            ));
        }
        let _permit = self.permit(lane).await?;
        let visitor = self.visitor_data(metadata_profile).await;
        body["context"] = profile.context_json(&self.hl, &self.gl, visitor.as_deref());
        let url = format!("{YOUTUBEI_BASE}{endpoint}?prettyPrint=false");
        let mut req = self.http.post(&url).json(&body);
        for (k, v) in profile.headers(visitor.as_deref()) {
            req = req.header(k, v);
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        let text = read_text_limited(resp, MAX_JSON_BODY).await?;
        if let Some(err) = status_error(status, endpoint) {
            // Prefer the upstream message when the error body is JSON.
            if let Ok(json) = serde_json::from_str::<Value>(&text) {
                if let Some(detailed) = json_error(&json, endpoint) {
                    if detailed.kind() == err.kind() {
                        return Err(detailed);
                    }
                }
            }
            if err.is_bot_or_rate_limit() {
                self.visitor.mark_bot_check();
            }
            return Err(err);
        }
        let json: Value = serde_json::from_str(&text)
            .map_err(|e| YouTubeError::Parse(format!("{endpoint}: invalid json: {e}")))?;
        if let Some(err) = json_error(&json, endpoint) {
            return Err(err);
        }
        if let Some(vd) = json
            .pointer("/responseContext/visitorData")
            .and_then(Value::as_str)
        {
            self.visitor.observe_response_visitor_data(vd);
        }
        Ok(json)
    }

    /// GET a text resource on a YouTube host (player JS, iframe API, RSS,
    /// captions, suggestions) through the politeness gate.
    pub async fn get_text(
        &self,
        url: &str,
        user_agent: &str,
        lane: Lane,
        limit: usize,
    ) -> Result<String, YouTubeError> {
        let parsed =
            url::Url::parse(url).map_err(|e| YouTubeError::InvalidInput(format!("url: {e}")))?;
        let host_ok = parsed.scheme() == "https"
            && matches!(
                parsed.host_str(),
                Some(
                    "www.youtube.com"
                        | "youtube.com"
                        | "m.youtube.com"
                        | "suggestqueries-clients6.youtube.com"
                )
            );
        if !host_ok {
            return Err(YouTubeError::InvalidUpstreamUrl(format!(
                "{} is not an allowed youtube host",
                parsed.host_str().unwrap_or("?")
            )));
        }
        let _permit = self.permit(lane).await?;
        let resp = self
            .http
            .get(parsed)
            .header("User-Agent", user_agent)
            .header("Accept-Language", "en-US,en;q=0.9")
            .send()
            .await?;
        let status = resp.status().as_u16();
        if let Some(err) = status_error(status, "get") {
            return Err(err);
        }
        read_text_limited(resp, limit).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn cursor_validation() {
        assert!(validate_cursor("EpYDEgtkUXc0dzlXZ1hjURgAIAAwAA%3D%3D").is_ok());
        assert!(validate_cursor("").is_err());
        assert!(validate_cursor("abc def").is_err());
        assert!(validate_cursor(&"a".repeat(9000)).is_err());
    }

    #[test]
    fn status_and_json_errors() {
        assert!(status_error(200, "x").is_none());
        assert!(matches!(
            status_error(429, "x"),
            Some(YouTubeError::RateLimited(_))
        ));
        assert!(matches!(
            status_error(403, "x"),
            Some(YouTubeError::BotCheck(_))
        ));
        assert!(matches!(
            status_error(404, "x"),
            Some(YouTubeError::NotFound(_))
        ));
        assert!(matches!(
            status_error(500, "x"),
            Some(YouTubeError::Network(_))
        ));
        let body = json!({"error": {"code": 400, "message": "Request contains an invalid argument.", "status": "INVALID_ARGUMENT"}});
        let err = json_error(&body, "browse").unwrap();
        assert!(matches!(err, YouTubeError::InvalidInput(ref m) if m.contains("invalid argument")));
        assert!(json_error(&json!({"contents": {}}), "browse").is_none());
    }
}
