//! InnerTube v1 transport plus request builders and response parsers.

pub mod browse;
pub mod comments;
pub mod parse;
pub mod player;
pub mod search;
pub mod transport;

use crate::account::{AccountCookies, AccountManager, SignedIn};
use crate::clients::ClientProfile;
use crate::error::YouTubeError;
use crate::hedge::AttemptClock;
use crate::limits::{Lane, PolitenessGate};
use crate::session::{VisitorSessionManager, VisitorSnapshot};
use crate::util::{into_text, read_json};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::sync::Arc;
use transport::{HttpReply, HttpRequest, Transport};

/// Base URL of the InnerTube v1 API.
pub const YOUTUBEI_BASE: &str = "https://www.youtube.com/youtubei/v1/";
/// Base URL of the YouTube Music InnerTube v1 API.
pub const YOUTUBEI_MUSIC_BASE: &str = "https://music.youtube.com/youtubei/v1/";
/// Largest JSON response accepted.
pub const MAX_JSON_BODY: usize = 16 * 1024 * 1024;

/// InnerTube endpoints this crate is allowed to call.
pub const ALLOWED_ENDPOINTS: [&str; 7] = [
    "player",
    "next",
    "browse",
    "search",
    "navigation/resolve_url",
    "visitor_id",
    "music/get_search_suggestions",
];

/// InnerTube v1 base URL for `profile` (`music.youtube.com` or `www.youtube.com`).
pub fn base_url_for(profile: &ClientProfile) -> &'static str {
    if profile.use_music_host {
        YOUTUBEI_MUSIC_BASE
    } else {
        YOUTUBEI_BASE
    }
}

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

/// One InnerTube request.
pub struct ApiCall<'a> {
    pub endpoint: &'a str,
    /// Who asks.
    pub profile: &'a ClientProfile,
    /// Who fetches the visitor session, or checks the account, if that is due.
    pub metadata_profile: &'a ClientProfile,
    /// Must be an object; its `context` is filled in from `profile`.
    pub body: Value,
    pub lane: Lane,
    /// Started when the request goes out.
    pub clock: Option<&'a AttemptClock>,
}

/// What an InnerTube request brought back.
pub struct ApiAnswer<T> {
    pub value: T,
    /// When the session it belongs to, a visitor's or the account's, was started. The session
    /// may have been replaced since the request went out.
    pub session_at: Option<DateTime<Utc>>,
}

/// Whom YouTube sees asking.
enum AskedAs {
    Visitor(Option<VisitorSnapshot>),
    Account(SignedIn),
}

impl AskedAs {
    fn visitor_data(&self) -> Option<&str> {
        match self {
            Self::Visitor(session) => session.as_ref().map(|s| s.visitor_data.as_str()),
            Self::Account(account) => Some(account.visitor_data()),
        }
    }
}

/// Whether an answer says it was given to somebody signed in.
fn says_logged_in(json: &Value) -> Option<bool> {
    let services = json.pointer("/responseContext/serviceTrackingParams")?;
    let params = services
        .as_array()?
        .iter()
        .filter_map(|service| service.get("params")?.as_array())
        .flatten();
    let mut said = params
        .filter(|param| param["key"] == "logged_in")
        .filter_map(|param| param["value"].as_str())
        .peekable();
    said.peek()?;
    Some(said.any(|value| value == "1"))
}

/// Shared InnerTube caller: politeness gate, sessions, headers, limits.
pub struct InnerTubeApi {
    transport: Arc<dyn Transport>,
    gate: Arc<PolitenessGate>,
    visitor: Arc<VisitorSessionManager>,
    /// Asks for every video if set.
    account: Option<Arc<AccountManager>>,
    hl: String,
    gl: String,
}

impl InnerTubeApi {
    pub fn new(
        transport: Arc<dyn Transport>,
        gate: Arc<PolitenessGate>,
        visitor: Arc<VisitorSessionManager>,
        account: Option<Arc<AccountManager>>,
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
            transport,
            gate,
            visitor,
            account,
            hl: sanitize(hl, "en"),
            gl: sanitize(gl, "US"),
        }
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

    /// Current (or freshly bootstrapped) visitor session; failures degrade to none.
    pub async fn visitor_session(
        &self,
        metadata_profile: &ClientProfile,
    ) -> Option<VisitorSnapshot> {
        self.visitor
            .ensure(&*self.transport, metadata_profile, &self.hl, &self.gl)
            .await
            .ok()
    }

    /// Replaces the visitor session when it is missing or about to be due, so that no viewer's
    /// request has to. Requests made meanwhile keep using the old one.
    pub async fn renew_visitor_ahead(&self, metadata_profile: &ClientProfile) {
        self.visitor
            .renew_ahead(&*self.transport, metadata_profile, &self.hl, &self.gl)
            .await;
    }

    /// The same for the account.
    pub async fn renew_account_ahead(&self, metadata_profile: &ClientProfile) {
        if let Some(account) = &self.account {
            account
                .renew_ahead(&*self.transport, &metadata_profile.user_agent)
                .await;
        }
    }

    /// Signs in with `cookies` if YouTube accepts them, instead of the account used so far.
    pub async fn replace_account(
        &self,
        metadata_profile: &ClientProfile,
        cookies: AccountCookies,
    ) -> Result<(), YouTubeError> {
        let Some(account) = &self.account else {
            return Err(YouTubeError::InvalidInput(
                "this engine asks without an account".into(),
            ));
        };
        let _permit = self.permit(Lane::Foreground).await?;
        account
            .replace(&*self.transport, &metadata_profile.user_agent, cookies)
            .await
    }

    /// Refreshes an existing signed-out account's cookies without signing in a missing account,
    /// switching accounts, or overwriting a concurrent admin change.
    pub async fn refresh_account(
        &self,
        metadata_profile: &ClientProfile,
        cookies: AccountCookies,
        expected_fingerprint: &str,
    ) -> Result<crate::account::AccountRefreshOutcome, YouTubeError> {
        let Some(account) = &self.account else {
            return Ok(crate::account::AccountRefreshOutcome::NoAccount);
        };
        let _permit = self.permit(Lane::Foreground).await?;
        account
            .refresh(
                &*self.transport,
                &metadata_profile.user_agent,
                cookies,
                expected_fingerprint,
            )
            .await
    }

    /// POST `youtubei/v1/{endpoint}` and turn the answer into `T` with `read`, which runs on the
    /// blocking pool when the answer is large. An `Err` is a failure of the call itself; what
    /// `read` makes of the document is up to `T`.
    pub async fn call<T, F>(&self, call: ApiCall<'_>, read: F) -> Result<ApiAnswer<T>, YouTubeError>
    where
        T: Send + 'static,
        F: FnOnce(Value) -> T + Send + 'static,
    {
        let ApiCall {
            endpoint,
            profile,
            metadata_profile,
            mut body,
            lane,
            clock,
        } = call;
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
        let account = self.account.as_ref().filter(|_| endpoint == "player");
        if let Some(account) = account {
            if !profile.can_sign_in() {
                return Err(YouTubeError::InvalidInput(format!(
                    "client {} cannot ask with the youtube account",
                    profile.key
                )));
            }
            account.check()?;
        }
        let (reply, asked_as) = {
            let _permit = self.permit(lane).await?;
            let asked_as = match account {
                Some(account) => AskedAs::Account(
                    account
                        .ready(&*self.transport, &metadata_profile.user_agent)
                        .await?,
                ),
                None => AskedAs::Visitor(self.visitor_session(metadata_profile).await),
            };
            let visitor = asked_as.visitor_data();
            body["context"] = profile.context_json(&self.hl, &self.gl, visitor);
            let mut headers = profile.headers(visitor);
            if let AskedAs::Account(account) = &asked_as {
                headers.extend(account.headers());
            }
            if let Some(clock) = clock {
                clock.start();
            }
            let request = HttpRequest {
                url: format!("{}{endpoint}?prettyPrint=false", base_url_for(profile)),
                headers,
                body: Some(body),
                limit: MAX_JSON_BODY,
            };
            (self.transport.send(request).await?, asked_as)
        };
        let HttpReply {
            status,
            body,
            set_cookies,
        } = reply;
        if let (Some(account), AskedAs::Account(signed_in)) = (account, &asked_as) {
            account.observe(signed_in, &set_cookies);
            if status == 401 {
                return Err(account.refused(signed_in));
            }
        }
        if let Some(err) = status_error(status, endpoint) {
            // Prefer the upstream message when the error body is JSON.
            if let Ok(json) = serde_json::from_slice::<Value>(&body) {
                if let Some(detailed) = json_error(&json, endpoint) {
                    if detailed.kind() == err.kind() {
                        return Err(detailed);
                    }
                }
            }
            if err.is_bot_or_rate_limit() && account.is_none() {
                self.visitor.mark_bot_check();
            }
            return Err(err);
        }
        let name = endpoint.to_string();
        let (visitor, logged_in, value) = read_json(body, move |json| {
            if let Some(err) = json_error(&json, &name) {
                return Err(err);
            }
            let visitor = json
                .pointer("/responseContext/visitorData")
                .and_then(Value::as_str)
                .map(String::from);
            Ok((visitor, says_logged_in(&json), read(json)))
        })
        .await?;
        let session_at = match asked_as {
            AskedAs::Account(signed_in) => {
                // An answer for just anybody is not what was asked for.
                if let (Some(account), Some(false)) = (account, logged_in) {
                    return Err(account.refused(&signed_in));
                }
                Some(signed_in.started_at())
            }
            AskedAs::Visitor(asked_with) => {
                if let Some(visitor) = visitor {
                    self.visitor.observe_response_visitor_data(&visitor);
                }
                // Whoever asks without a session is given one with the answer.
                let session = asked_with.or_else(|| self.visitor.snapshot());
                session.map(|s| s.updated_at)
            }
        };
        Ok(ApiAnswer { value, session_at })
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
        let reply = self
            .transport
            .send(HttpRequest {
                url: parsed.into(),
                headers: vec![
                    ("User-Agent", user_agent.to_string()),
                    ("Accept-Language", "en-US,en;q=0.9".to_string()),
                ],
                body: None,
                limit,
            })
            .await?;
        if let Some(err) = status_error(reply.status, "get") {
            return Err(err);
        }
        into_text(reply.body)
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

    #[test]
    fn music_host_and_endpoint_allowlist() {
        assert!(ALLOWED_ENDPOINTS.contains(&"music/get_search_suggestions"));
        let reg = crate::clients::ClientRegistry::builtin().unwrap();
        assert_eq!(base_url_for(reg.metadata_profile().unwrap()), YOUTUBEI_BASE);
        assert_eq!(
            base_url_for(
                reg.music_profile(crate::clients::MusicClient::WebRemix)
                    .unwrap()
            ),
            YOUTUBEI_MUSIC_BASE
        );
        assert_eq!(
            base_url_for(
                reg.music_profile(crate::clients::MusicClient::AndroidMusic)
                    .unwrap()
            ),
            YOUTUBEI_MUSIC_BASE
        );
    }
}
