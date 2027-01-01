//! McHub-wide anonymous InnerTube visitor session (`visitorData`).
//!
//! One `visitorData` value is shared by every InnerTube call so YouTube sees a
//! single, consistent anonymous visitor. It is seeded from the persisted cache
//! on boot, bootstrapped on demand, and rotated every 24h or right after a
//! bot-check so a flagged identity is never reused.

use crate::clients::ClientProfile;
use crate::error::YouTubeError;
use crate::innertube::transport::{HttpRequest, Transport};
use crate::util::into_text;
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::{Arc, OnceLock, RwLock};

/// Callback invoked whenever a fresh `visitorData` is minted (for persistence).
pub type VisitorPersistFn = Arc<dyn Fn(&str, DateTime<Utc>) + Send + Sync>;

const VISITOR_ID_URL: &str = "https://www.youtube.com/youtubei/v1/visitor_id?prettyPrint=false";
const SW_JS_DATA_URL: &str = "https://www.youtube.com/sw.js_data";
const HOMEPAGE_URL: &str = "https://www.youtube.com/?hl=en&persist_hl=1";
pub(crate) const MAX_BOOTSTRAP_BODY: usize = 4 * 1024 * 1024;

/// Minimum age before a bot-check flag triggers another `visitor_id` bootstrap,
/// preventing a single failing fallback chain from hammering `/visitor_id`
/// multiple times per second.
pub const BOT_ROTATE_COOLDOWN_SECS: i64 = 30;

/// How long before it is due a session is replaced in the background.
pub const RENEW_AHEAD_SECS: i64 = 60 * 60;
/// Minimum time between two rotations caused by refused media URLs.
pub const MEDIA_ROTATE_COOLDOWN_SECS: i64 = 300;

/// What a refused media URL says about the session that minted it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaRefusal {
    /// The URL belongs to an earlier session: a fresh URL is enough.
    EarlierSession,
    /// The current session is limited and is replaced before the next request.
    Rotating,
    /// The session was replaced moments ago and is refused as well.
    StillRefused,
}

/// Point-in-time view of the visitor session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VisitorSnapshot {
    pub visitor_data: String,
    pub updated_at: DateTime<Utc>,
}

#[derive(Default)]
struct VisitorState {
    visitor_data: Option<String>,
    updated_at: Option<DateTime<Utc>>,
    flagged: bool,
    media_refused: bool,
    media_rotated_at: Option<DateTime<Utc>>,
    /// Media beyond the part a limited session may read was served in this session.
    media_proven: bool,
}

/// Shared visitor session manager.
pub struct VisitorSessionManager {
    state: RwLock<VisitorState>,
    rotate_after: ChronoDuration,
    persist: RwLock<Option<VisitorPersistFn>>,
    bootstrap_lock: tokio::sync::Mutex<()>,
}

impl Default for VisitorSessionManager {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for VisitorSessionManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        f.debug_struct("VisitorSessionManager")
            .field("has_visitor_data", &state.visitor_data.is_some())
            .field("updated_at", &state.updated_at)
            .field("flagged", &state.flagged)
            .finish()
    }
}

/// Whether a string is plausible `visitorData` (protobuf, base64url, maybe %-encoded).
pub fn is_plausible_visitor_data(raw: &str) -> bool {
    (8..=1024).contains(&raw.len())
        && raw
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'%' | b'='))
}

impl VisitorSessionManager {
    pub fn new() -> Self {
        Self::with_rotation(ChronoDuration::hours(24))
    }

    pub fn with_rotation(rotate_after: ChronoDuration) -> Self {
        Self {
            state: RwLock::new(VisitorState::default()),
            rotate_after,
            persist: RwLock::new(None),
            bootstrap_lock: tokio::sync::Mutex::new(()),
        }
    }

    /// Register the persistence callback (called after every rotation).
    pub fn set_persist_callback(&self, callback: VisitorPersistFn) {
        *self.persist.write().unwrap_or_else(|e| e.into_inner()) = Some(callback);
    }

    /// Seed from the persisted cache. Ignored when implausible.
    pub fn seed_visitor_data(&self, visitor_data: &str, updated_at: DateTime<Utc>) -> bool {
        if !is_plausible_visitor_data(visitor_data) {
            return false;
        }
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.visitor_data = Some(visitor_data.to_string());
        state.updated_at = Some(updated_at);
        state.flagged = false;
        state.media_refused = false;
        state.media_proven = false;
        true
    }

    /// Current value (even when due for rotation).
    pub fn snapshot(&self) -> Option<VisitorSnapshot> {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        match (&state.visitor_data, state.updated_at) {
            (Some(vd), Some(at)) => Some(VisitorSnapshot {
                visitor_data: vd.clone(),
                updated_at: at,
            }),
            _ => None,
        }
    }

    /// Getter used by the persistence layer.
    pub fn visitor_data(&self) -> Option<String> {
        self.snapshot().map(|s| s.visitor_data)
    }

    /// Age of the current identity in seconds.
    pub fn age_secs(&self, now: DateTime<Utc>) -> Option<i64> {
        self.snapshot()
            .map(|s| (now - s.updated_at).num_seconds().max(0))
    }

    /// True when missing, older than the rotation window, refused by the media
    /// servers, or flagged by a bot check after [`BOT_ROTATE_COOLDOWN_SECS`] has
    /// elapsed since the last mint.
    pub fn needs_rotation(&self, now: DateTime<Utc>) -> bool {
        let state = self.state.read().unwrap_or_else(|e| e.into_inner());
        match (&state.visitor_data, state.updated_at) {
            (Some(_), Some(at)) => {
                let age = now - at;
                if age >= self.rotate_after || state.media_refused {
                    true
                } else if state.flagged {
                    age >= ChronoDuration::seconds(BOT_ROTATE_COOLDOWN_SECS)
                } else {
                    false
                }
            }
            _ => true,
        }
    }

    /// Replaces a session that is missing or due within [`RENEW_AHEAD_SECS`]. Requests made
    /// meanwhile go on with the old one, so nobody waits.
    pub async fn renew_ahead(
        &self,
        transport: &dyn Transport,
        web: &ClientProfile,
        hl: &str,
        gl: &str,
    ) {
        let due = || self.needs_rotation(Utc::now() + ChronoDuration::seconds(RENEW_AHEAD_SECS));
        if !due() {
            return;
        }
        let _guard = self.bootstrap_lock.lock().await;
        if !due() {
            return;
        }
        match bootstrap_visitor_data(transport, web, hl, gl).await {
            Ok(fresh) => {
                self.install(fresh);
            }
            Err(err) => tracing::debug!(error = %err, "could not renew visitorData ahead of time"),
        }
    }

    /// A bot check was observed: rotate before the next request.
    pub fn mark_bot_check(&self) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        state.flagged = true;
    }

    /// A media URL that was asked for with the session minted at `session_at` was refused
    /// although it had not expired.
    ///
    /// YouTube limits some anonymous sessions to the first part of every file.
    /// Such a session never recovers, so it is replaced; at most once per
    /// [`MEDIA_ROTATE_COOLDOWN_SECS`], because the next one can be limited too.
    pub fn note_media_refused(
        &self,
        session_at: DateTime<Utc>,
        now: DateTime<Utc>,
    ) -> MediaRefusal {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.updated_at.is_some_and(|at| session_at < at) {
            return MediaRefusal::EarlierSession;
        }
        if state.media_refused {
            return MediaRefusal::Rotating;
        }
        if state
            .media_rotated_at
            .is_some_and(|at| now - at < ChronoDuration::seconds(MEDIA_ROTATE_COOLDOWN_SECS))
        {
            return MediaRefusal::StillRefused;
        }
        state.media_refused = true;
        state.media_rotated_at = Some(now);
        MediaRefusal::Rotating
    }

    /// A media URL that was asked for with the session minted at `session_at` was served past
    /// the point where a limited session is refused.
    pub fn note_media_served(&self, session_at: DateTime<Utc>) {
        let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
        if state.updated_at.is_some_and(|at| session_at >= at) {
            state.media_proven = true;
        }
    }

    /// Whether this session is known not to be a limited one.
    pub fn is_media_proven(&self) -> bool {
        self.state
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .media_proven
    }

    /// Adopt a `visitorData` echoed by InnerTube when we have none yet.
    pub fn observe_response_visitor_data(&self, visitor_data: &str) {
        if !is_plausible_visitor_data(visitor_data) {
            return;
        }
        let adopted = {
            let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
            if state.visitor_data.is_some() && !state.flagged {
                return;
            }
            let now = Utc::now();
            state.visitor_data = Some(visitor_data.to_string());
            state.updated_at = Some(now);
            state.flagged = false;
            state.media_proven = false;
            now
        };
        self.persist(visitor_data, adopted);
    }

    fn install(&self, visitor_data: String) -> VisitorSnapshot {
        let now = Utc::now();
        {
            let mut state = self.state.write().unwrap_or_else(|e| e.into_inner());
            state.visitor_data = Some(visitor_data.clone());
            state.updated_at = Some(now);
            state.flagged = false;
            state.media_refused = false;
            state.media_proven = false;
        }
        self.persist(&visitor_data, now);
        VisitorSnapshot {
            visitor_data,
            updated_at: now,
        }
    }

    fn persist(&self, visitor_data: &str, at: DateTime<Utc>) {
        let callback = self
            .persist
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(cb) = callback {
            cb(visitor_data, at);
        }
    }

    /// Return a usable session, bootstrapping/rotating when required.
    ///
    /// When bootstrapping fails but an older value exists, the stale value is
    /// returned (degraded but functional) rather than failing the request.
    pub async fn ensure(
        &self,
        transport: &dyn Transport,
        web: &ClientProfile,
        hl: &str,
        gl: &str,
    ) -> Result<VisitorSnapshot, YouTubeError> {
        if !self.needs_rotation(Utc::now()) {
            if let Some(session) = self.snapshot() {
                return Ok(session);
            }
        }
        let _guard = self.bootstrap_lock.lock().await;
        // Another task may have finished bootstrapping while we waited.
        if !self.needs_rotation(Utc::now()) {
            if let Some(session) = self.snapshot() {
                return Ok(session);
            }
        }
        match bootstrap_visitor_data(transport, web, hl, gl).await {
            Ok(fresh) => Ok(self.install(fresh)),
            Err(err) => {
                tracing::warn!(error = %err, "visitorData bootstrap failed");
                // Keep the old session rather than bootstrapping on every request.
                self.state
                    .write()
                    .unwrap_or_else(|e| e.into_inner())
                    .media_refused = false;
                self.snapshot().ok_or(err)
            }
        }
    }
}

/// Mint a new `visitorData` via `/youtubei/v1/visitor_id`, falling back to
/// `sw.js_data`, then the homepage `ytcfg`.
pub async fn bootstrap_visitor_data(
    transport: &dyn Transport,
    web: &ClientProfile,
    hl: &str,
    gl: &str,
) -> Result<String, YouTubeError> {
    let mut errors = Vec::new();
    let request = |url: &str, headers, body| HttpRequest {
        url: url.to_string(),
        headers,
        body,
        limit: MAX_BOOTSTRAP_BODY,
    };

    let body = json!({ "context": web.context_json(hl, gl, None) });
    let req = request(VISITOR_ID_URL, web.headers(None), Some(body));
    match send_text(transport, req).await {
        Ok(text) => match serde_json::from_str::<Value>(&text) {
            Ok(json) => {
                if let Some(vd) = json
                    .pointer("/responseContext/visitorData")
                    .and_then(Value::as_str)
                    .filter(|v| is_plausible_visitor_data(v))
                {
                    return Ok(vd.to_string());
                }
                errors.push("visitor_id: no visitorData".to_string());
            }
            Err(e) => errors.push(format!("visitor_id: {e}")),
        },
        Err(e) => errors.push(format!("visitor_id: {e}")),
    }

    let headers = vec![
        ("User-Agent", web.user_agent.clone()),
        ("Referer", "https://www.youtube.com/sw.js".to_string()),
    ];
    match send_text(transport, request(SW_JS_DATA_URL, headers, None)).await {
        Ok(text) => {
            if let Some(vd) = parse_sw_js_data(&text) {
                return Ok(vd);
            }
            errors.push("sw.js_data: no visitorData".to_string());
        }
        Err(e) => errors.push(format!("sw.js_data: {e}")),
    }

    let headers = vec![
        ("User-Agent", web.user_agent.clone()),
        ("Accept-Language", "en-US,en;q=0.9".to_string()),
    ];
    match send_text(transport, request(HOMEPAGE_URL, headers, None)).await {
        Ok(html) => {
            if let Some(vd) = extract_ytcfg_visitor_data(&html) {
                return Ok(vd);
            }
            errors.push("homepage: no VISITOR_DATA in ytcfg".to_string());
        }
        Err(e) => errors.push(format!("homepage: {e}")),
    }

    Err(YouTubeError::Network(format!(
        "visitorData bootstrap failed: {}",
        errors.join("; ")
    )))
}

async fn send_text(
    transport: &dyn Transport,
    request: HttpRequest,
) -> Result<String, YouTubeError> {
    let reply = transport.send(request).await?;
    match reply.status {
        200..=299 => into_text(reply.body),
        429 => Err(YouTubeError::RateLimited(
            "HTTP 429 during visitor bootstrap".into(),
        )),
        status => Err(YouTubeError::Network(format!("HTTP {status}"))),
    }
}

/// Parse `https://www.youtube.com/sw.js_data`: `)]}'` + JSON array where the
/// visitor data lives at `[0][2][0][0][13]`.
pub fn parse_sw_js_data(body: &str) -> Option<String> {
    let trimmed = body.trim_start();
    let json_text = trimmed.strip_prefix(")]}'").unwrap_or(trimmed);
    let value: Value = serde_json::from_str(json_text.trim()).ok()?;
    let candidate = value.pointer("/0/2/0/0/13").and_then(Value::as_str)?;
    is_plausible_visitor_data(candidate).then(|| candidate.to_string())
}

/// Extract `VISITOR_DATA` (or `visitorData`) from a page's inline `ytcfg`.
pub fn extract_ytcfg_visitor_data(html: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r#""(?:VISITOR_DATA|visitorData)"\s*:\s*"([A-Za-z0-9_\-%=]{8,1024})""#)
            .expect("static regex")
    });
    re.captures(html).map(|c| c[1].to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn parses_sw_js_data_and_ytcfg() {
        let body = r#")]}'
[["yt.sw.adr",null,[[["1","2",null,null,null,null,null,null,null,null,null,null,null,"CgtWaXNpdG9yMTIzKP2Z",null]]]]]"#;
        assert_eq!(
            parse_sw_js_data(body).as_deref(),
            Some("CgtWaXNpdG9yMTIzKP2Z")
        );
        assert_eq!(parse_sw_js_data("garbage"), None);

        let html = r#"<script>ytcfg.set({"INNERTUBE_API_KEY":"k","VISITOR_DATA":"CgtBQkNERUZHSElKSyiAgICA%3D%3D","X":1});</script>"#;
        assert_eq!(
            extract_ytcfg_visitor_data(html).as_deref(),
            Some("CgtBQkNERUZHSElKSyiAgICA%3D%3D")
        );
        assert_eq!(extract_ytcfg_visitor_data("<html></html>"), None);
    }

    #[test]
    fn rotation_seed_and_bot_check() {
        let mgr = VisitorSessionManager::new();
        let now = Utc::now();
        assert!(mgr.needs_rotation(now));
        assert!(!mgr.seed_visitor_data("bad value!", now));
        assert!(mgr.seed_visitor_data("CgtWaXNpdG9yMTIz", now - ChronoDuration::hours(1)));
        assert!(!mgr.needs_rotation(now));
        assert_eq!(mgr.age_secs(now), Some(3600));
        mgr.mark_bot_check();
        assert!(mgr.needs_rotation(now));
        // Freshly minted visitorData throttles back-to-back bot-check rotations.
        assert!(mgr.seed_visitor_data("CgtWaXNpdG9yMTIz", now - ChronoDuration::seconds(5)));
        mgr.mark_bot_check();
        assert!(!mgr.needs_rotation(now));
        assert!(mgr.needs_rotation(now + ChronoDuration::seconds(BOT_ROTATE_COOLDOWN_SECS)));
        assert!(mgr.seed_visitor_data("CgtWaXNpdG9yMTIz", now - ChronoDuration::hours(25)));
        assert!(mgr.needs_rotation(now));
    }

    #[test]
    fn refused_media_replaces_the_session_once_per_cooldown() {
        let mgr = VisitorSessionManager::new();
        let now = Utc::now();
        let started = now - ChronoDuration::seconds(5);
        assert!(mgr.seed_visitor_data("CgtWaXNpdG9yMTIz", started));

        // A URL of an earlier session says nothing about this one.
        let earlier = started - ChronoDuration::seconds(1);
        assert_eq!(
            mgr.note_media_refused(earlier, now),
            MediaRefusal::EarlierSession
        );
        assert!(!mgr.needs_rotation(now));

        // Unlike a bot check, a limited session is replaced however new it is.
        assert_eq!(mgr.note_media_refused(now, now), MediaRefusal::Rotating);
        assert!(mgr.needs_rotation(now));
        // A second refused stream of the same session changes nothing.
        assert_eq!(mgr.note_media_refused(now, now), MediaRefusal::Rotating);

        mgr.install("CgtOZXdWaXNpdG9y".into());
        let next = Utc::now();
        assert!(!mgr.needs_rotation(next));
        assert_eq!(
            mgr.note_media_refused(next, next),
            MediaRefusal::StillRefused
        );
        assert!(!mgr.needs_rotation(next));

        let later = now + ChronoDuration::seconds(MEDIA_ROTATE_COOLDOWN_SECS);
        assert_eq!(mgr.note_media_refused(later, later), MediaRefusal::Rotating);
        assert!(mgr.needs_rotation(later));
    }

    #[test]
    fn a_session_is_proven_by_its_own_media_only() {
        let mgr = VisitorSessionManager::new();
        let started = Utc::now() - ChronoDuration::seconds(5);
        assert!(mgr.seed_visitor_data("CgtWaXNpdG9yMTIz", started));
        assert!(!mgr.is_media_proven());
        mgr.note_media_served(started - ChronoDuration::seconds(1));
        assert!(!mgr.is_media_proven(), "served by an earlier session");
        mgr.note_media_served(started);
        assert!(mgr.is_media_proven());
        mgr.install("CgtOZXdWaXNpdG9y".into());
        assert!(!mgr.is_media_proven(), "a new session starts unproven");
    }

    #[test]
    fn observe_response_adopts_only_when_empty_or_flagged() {
        let mgr = VisitorSessionManager::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let c2 = calls.clone();
        mgr.set_persist_callback(Arc::new(move |_, _| {
            c2.fetch_add(1, Ordering::SeqCst);
        }));
        mgr.observe_response_visitor_data("CgtGaXJzdFZhbHVl");
        assert_eq!(mgr.visitor_data().as_deref(), Some("CgtGaXJzdFZhbHVl"));
        mgr.observe_response_visitor_data("CgtTZWNvbmRWYWx1ZQ");
        assert_eq!(mgr.visitor_data().as_deref(), Some("CgtGaXJzdFZhbHVl"));
        mgr.mark_bot_check();
        mgr.observe_response_visitor_data("CgtTZWNvbmRWYWx1ZQ");
        assert_eq!(mgr.visitor_data().as_deref(), Some("CgtTZWNvbmRWYWx1ZQ"));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }
}
