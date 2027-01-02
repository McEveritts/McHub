//! The YouTube account videos are asked for with: one for the whole instance.
//!
//! Its cookies go to `https://www.youtube.com` and nowhere else, and no log line or error names
//! a value. YouTube decides when they stop being valid; then every video is refused until an
//! admin signs in again, because nothing falls back to asking without the account.

use crate::error::YouTubeError;
use crate::innertube::transport::{HttpRequest, Transport};
use crate::session::{extract_ytcfg_visitor_data, is_plausible_visitor_data, MAX_BOOTSTRAP_BODY};
use crate::util::into_text;
use chrono::{DateTime, Duration, NaiveDateTime, SecondsFormat, Utc};
use mchub_models::{TubeAccountState, TubeAccountStatus};
use regex::Regex;
use serde::{Deserialize, Serialize};
use sha1::{Digest, Sha1};
use sha2::Sha256;
use std::fmt;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

const ORIGIN: &str = "https://www.youtube.com";
const HOME_URL: &str = "https://www.youtube.com/?hl=en";
/// Largest text accepted as cookies: a browser's whole `cookies.txt` fits.
pub const MAX_COOKIE_TEXT: usize = 256 * 1024;
/// Largest `Cookie` header sent.
const MAX_COOKIE_HEADER: usize = 16 * 1024;
/// How long what the home page said about the account is used.
const SESSION_LIFETIME: Duration = Duration::hours(24);
/// How long before that upkeep asks again, so that no viewer has to wait for it.
const RENEW_AHEAD: Duration = Duration::hours(1);
/// How long a signed-out account is left alone before it is tried again.
const RECHECK_AFTER: Duration = Duration::minutes(10);
/// A refusal this soon after the home page confirmed the account means it is signed out. Later
/// ones are worth another look at the home page first.
const JUST_CONFIRMED: Duration = Duration::seconds(60);

const LOGIN_COOKIE: &str = "LOGIN_INFO";
/// What each `Authorization` scheme is computed from, by order of preference.
const AUTH_SCHEMES: [(&str, &[&str]); 3] = [
    ("SAPISIDHASH", &["SAPISID", "__Secure-3PAPISID"]),
    ("SAPISID1PHASH", &["__Secure-1PAPISID"]),
    ("SAPISID3PHASH", &["__Secure-3PAPISID"]),
];

const NO_ACCOUNT: &str = "no YouTube account is set up";
const SIGNED_OUT: &str = "YouTube has signed the account out";

/// The cookies of a signed-in youtube.com session.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountCookies(Vec<(String, String)>);

impl fmt::Debug for AccountCookies {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AccountCookies({} cookies)", self.0.len())
    }
}

/// What `Set-Cookie` headers changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CookieChange {
    worth_saving: bool,
    signed_out: bool,
}

impl AccountCookies {
    /// Reads a `Cookie` header as the browser's network inspector shows it, or a `cookies.txt`
    /// file, of which only the youtube.com entries are kept.
    pub fn parse(text: &str) -> Result<Self, YouTubeError> {
        Self::parse_at(text, Utc::now())
    }

    fn parse_at(text: &str, now: DateTime<Utc>) -> Result<Self, YouTubeError> {
        let invalid = |why: String| Err(YouTubeError::InvalidInput(why));
        if text.len() > MAX_COOKIE_TEXT {
            return invalid("that is too long to be a browser's cookies".into());
        }
        let mut cookies = Self(Vec::new());
        if text.lines().any(|line| line.split('\t').count() >= 7) {
            for (name, value) in text.lines().filter_map(|line| cookie_file_entry(line, now)) {
                cookies.set(name, value);
            }
        } else {
            let text = text.trim();
            let text = match text.get(..7) {
                Some(label) if label.eq_ignore_ascii_case("cookie:") => &text[7..],
                _ => text,
            };
            for (name, value) in text.split([';', '\n']).filter_map(|p| p.split_once('=')) {
                cookies.set(name.trim(), value.trim());
            }
        }
        if cookies.0.is_empty() {
            return invalid("there are no youtube.com cookies in that text".into());
        }
        let mut missing = Vec::new();
        if cookies.get(LOGIN_COOKIE).is_none() {
            missing.push(LOGIN_COOKIE);
        }
        if !AUTH_SCHEMES
            .iter()
            .any(|(_, names)| cookies.first_of(names).is_some())
        {
            missing.push("SAPISID");
        }
        if !missing.is_empty() {
            return invalid(format!(
                "these are not the cookies of a signed-in YouTube session ({} missing)",
                missing.join(" and ")
            ));
        }
        if cookies.header().len() > MAX_COOKIE_HEADER {
            return invalid("these are more cookies than YouTube accepts".into());
        }
        Ok(cookies)
    }

    fn get(&self, name: &str) -> Option<&str> {
        let (_, value) = self.0.iter().find(|(n, _)| n == name)?;
        Some(value)
    }

    fn first_of(&self, names: &[&str]) -> Option<&str> {
        names.iter().find_map(|name| self.get(name))
    }

    /// Ignores what could not be sent in a header. Returns whether anything changed.
    fn set(&mut self, name: &str, value: &str) -> bool {
        if !is_cookie_name(name) || !is_cookie_value(value) {
            return false;
        }
        match self.0.iter_mut().find(|(n, _)| n == name) {
            Some((_, old)) if old == value => false,
            Some((_, old)) => {
                *old = value.to_string();
                true
            }
            None => {
                self.0.push((name.to_string(), value.to_string()));
                true
            }
        }
    }

    /// The `Cookie` header. [`Self::parse`] reads it back.
    fn header(&self) -> String {
        let pairs: Vec<String> = self.0.iter().map(|(n, v)| format!("{n}={v}")).collect();
        pairs.join("; ")
    }

    /// The `Authorization` header YouTube's own pages send along with the cookies.
    fn authorization(&self, user_session_id: Option<&str>, at: i64) -> String {
        let hashes = AUTH_SCHEMES.iter().filter_map(|(scheme, names)| {
            let sid = self.first_of(names)?;
            let (user, suffix) = match user_session_id {
                Some(id) => (format!("{id} "), "_u"),
                None => (String::new(), ""),
            };
            let hash = hex::encode(Sha1::digest(format!("{user}{at} {sid} {ORIGIN}")));
            Some(format!("{scheme} {at}_{hash}{suffix}"))
        });
        hashes.collect::<Vec<_>>().join(" ")
    }

    /// Takes over what an answer set. The cookies that make it an account stay even if YouTube
    /// deletes them: the sign-in is checked again before the account is given up.
    fn apply(&mut self, set_cookies: &[String], now: DateTime<Utc>) -> CookieChange {
        let mut change = CookieChange::default();
        for cookie in set_cookies.iter().filter_map(|raw| SetCookie::read(raw)) {
            let changed = if !cookie.is_deletion(now) {
                self.set(cookie.name, cookie.value)
            } else if is_sign_in_cookie(cookie.name) {
                change.signed_out = true;
                false
            } else {
                let before = self.0.len();
                self.0.retain(|(name, _)| name != cookie.name);
                self.0.len() != before
            };
            // These are replaced with nearly every answer, and older ones work just as well.
            let fleeting = cookie.name.ends_with("SIDCC") || cookie.name == "YSC";
            change.worth_saving |= changed && !fleeting;
        }
        change
    }

    /// Stable opaque hash of the sign-in cookies (never contains raw values), used to
    /// deduplicate admin sign-out alerts per dead session.
    pub(crate) fn login_fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        for name in [
            LOGIN_COOKIE,
            "SAPISID",
            "__Secure-1PAPISID",
            "__Secure-3PAPISID",
        ] {
            if let Some(value) = self.get(name) {
                hasher.update(name.as_bytes());
                hasher.update(b"=");
                hasher.update(value.as_bytes());
                hasher.update(b"\0");
            }
        }
        hex::encode(hasher.finalize())
    }

    /// Whether two cookie jars share the same primary Google session (`SAPISID`, or
    /// `__Secure-3PAPISID` if `SAPISID` is absent).
    pub(crate) fn same_sign_in(&self, other: &Self) -> bool {
        if let (Some(a), Some(b)) = (self.get("SAPISID"), other.get("SAPISID")) {
            return a == b;
        }
        if let (Some(a), Some(b)) = (
            self.get("__Secure-3PAPISID"),
            other.get("__Secure-3PAPISID"),
        ) {
            return a == b;
        }
        false
    }
}

/// Opaque SHA-256 fingerprint of the sign-in cookies in a cookie header or `cookies.txt`
/// (never reveals raw values), returning `None` if `raw` does not parse as sign-in cookies.
pub fn cookie_fingerprint(raw: &str) -> Option<String> {
    AccountCookies::parse(raw)
        .ok()
        .map(|cookies| cookies.login_fingerprint())
}

fn is_sign_in_cookie(name: &str) -> bool {
    name == LOGIN_COOKIE || AUTH_SCHEMES.iter().any(|(_, names)| names.contains(&name))
}

fn is_cookie_name(name: &str) -> bool {
    !name.is_empty()
        && name.bytes().all(|b| {
            b.is_ascii_graphic() && !matches!(b, b';' | b',' | b'=' | b'"' | b'(' | b')' | b':')
        })
}

fn is_cookie_value(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|b| (b.is_ascii_graphic() || b == b' ') && b != b';')
}

/// Whether a cookie of this domain is sent to `www.youtube.com`.
fn is_youtube_domain(domain: &str) -> bool {
    let domain = domain.trim_start_matches('.');
    domain.eq_ignore_ascii_case("youtube.com") || domain.eq_ignore_ascii_case("www.youtube.com")
}

/// One line of a `cookies.txt`: domain, subdomains, path, secure, expires, name, value.
fn cookie_file_entry(line: &str, now: DateTime<Utc>) -> Option<(&str, &str)> {
    let line = line.strip_prefix("#HttpOnly_").unwrap_or(line);
    let fields: Vec<&str> = line.split('\t').map(str::trim).collect();
    let [domain, _, path, _, expires, name, value]: [&str; 7] = fields.get(..7)?.try_into().ok()?;
    // `0` is a cookie that lasts as long as the browser runs.
    let expires: f64 = expires.parse().unwrap_or(0.0);
    let expired = expires > 0.0 && expires <= now.timestamp() as f64;
    (is_youtube_domain(domain) && path == "/" && !expired).then_some((name, value))
}

/// The parts of a `Set-Cookie` header that matter here.
struct SetCookie<'a> {
    name: &'a str,
    value: &'a str,
    expires: Option<DateTime<Utc>>,
    max_age: Option<i64>,
}

impl<'a> SetCookie<'a> {
    /// `None` for a cookie that is not for the whole of `www.youtube.com`.
    fn read(raw: &'a str) -> Option<Self> {
        let mut parts = raw.split(';');
        let (name, value) = parts.next()?.split_once('=')?;
        let mut cookie = Self {
            name: name.trim(),
            value: value.trim(),
            expires: None,
            max_age: None,
        };
        for part in parts {
            let (key, value) = part.split_once('=').unwrap_or((part, ""));
            let value = value.trim();
            match key.trim().to_ascii_lowercase().as_str() {
                "domain" if !is_youtube_domain(value) => return None,
                "path" if value != "/" => return None,
                "expires" => cookie.expires = cookie_date(value),
                "max-age" => cookie.max_age = value.parse().ok(),
                _ => {}
            }
        }
        Some(cookie)
    }

    fn is_deletion(&self, now: DateTime<Utc>) -> bool {
        self.value.is_empty()
            || match self.max_age {
                Some(secs) => secs <= 0,
                None => self.expires.is_some_and(|at| at <= now),
            }
    }
}

fn cookie_date(raw: &str) -> Option<DateTime<Utc>> {
    ["%a, %d-%b-%Y %H:%M:%S GMT", "%a, %d %b %Y %H:%M:%S GMT"]
        .iter()
        .find_map(|format| NaiveDateTime::parse_from_str(raw, format).ok())
        .map(|at| at.and_utc())
}

/// What the signed-in home page says about the account.
#[derive(Clone, Debug, PartialEq, Eq)]
struct AccountSession {
    visitor_data: String,
    user_session_id: Option<String>,
    delegated_session_id: Option<String>,
    session_index: String,
    premium: bool,
    device_bound: Option<bool>,
    started_at: DateTime<Utc>,
}

impl AccountSession {
    fn read(html: &str, now: DateTime<Utc>) -> Result<Self, YouTubeError> {
        match page_setting(html, "LOGGED_IN").as_deref() {
            Some("true") => {}
            Some(_) => return Err(YouTubeError::AccountRequired(SIGNED_OUT.into())),
            None => {
                return Err(YouTubeError::Parse(
                    "youtube's home page doesn't say whether it is signed in".into(),
                ))
            }
        }
        let visitor_data = page_setting(html, "VISITOR_DATA")
            .filter(|v| is_plausible_visitor_data(v))
            .or_else(|| extract_ytcfg_visitor_data(html))
            .ok_or_else(|| YouTubeError::Parse("youtube's home page has no visitor data".into()))?;
        // These become headers.
        let id = |key: &str| {
            page_setting(html, key).filter(|v| {
                (1..=256).contains(&v.len())
                    && v.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'='))
            })
        };
        let device_bound = match page_setting(html, "IS_DBSC").as_deref() {
            Some("true") => Some(true),
            Some("false") => Some(false),
            _ => None,
        };
        Ok(Self {
            visitor_data,
            user_session_id: id("USER_SESSION_ID"),
            delegated_session_id: id("DELEGATED_SESSION_ID"),
            session_index: id("SESSION_INDEX").unwrap_or_else(|| "0".into()),
            premium: html.contains("YOUTUBE_PREMIUM_LOGO"),
            device_bound,
            started_at: now,
        })
    }

    fn older_than(&self, age: Duration, now: DateTime<Utc>) -> bool {
        now.signed_duration_since(self.started_at) >= age
    }
}

/// A string, number or boolean of the page's inline `ytcfg`, as text.
fn page_setting(html: &str, key: &str) -> Option<String> {
    let pattern = format!(r#""{key}"\s*:\s*("(?:[^"\\]|\\.)*"|true|false|\d+)"#);
    let found = Regex::new(&pattern).ok()?.captures(html)?;
    match serde_json::from_str(&found[1]).ok()? {
        serde_json::Value::String(text) => Some(text),
        other => Some(other.to_string()),
    }
}

/// The account as it is stored. Encrypt it: whoever has it is signed in to the account.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAccount {
    pub cookies: String,
    pub added_at: DateTime<Utc>,
    /// Stable `USER_SESSION_ID` from YouTube's home page, if known, so a keeper refresh can
    /// verify it belongs to the same account even if Google rotates `SAPISID`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user_session_id: Option<String>,
}

impl fmt::Debug for StoredAccount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredAccount")
            .field("added_at", &self.added_at)
            .finish_non_exhaustive()
    }
}

/// Outcome of refreshing an existing account from an external cookie keeper without ever signing
/// in a missing account or switching to a different account.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccountRefreshOutcome {
    Done,
    NoAccount,
    OtherSignIn,
    ChangedMeanwhile,
}

struct Account {
    cookies: AccountCookies,
    added_at: DateTime<Utc>,
    user_session_id: Option<String>,
    session: Option<Arc<AccountSession>>,
    premium: Option<bool>,
    device_bound: Option<bool>,
    signed_out_at: Option<DateTime<Utc>>,
    checked_at: Option<DateTime<Utc>>,
    /// Why the last check came to nothing.
    check_error: Option<String>,
}

impl Account {
    fn new(
        cookies: AccountCookies,
        added_at: DateTime<Utc>,
        user_session_id: Option<String>,
    ) -> Self {
        Self {
            cookies,
            added_at,
            user_session_id,
            session: None,
            premium: None,
            device_bound: None,
            signed_out_at: None,
            checked_at: None,
            check_error: None,
        }
    }

    fn start(&mut self, session: AccountSession) {
        self.premium = Some(session.premium);
        self.device_bound = session.device_bound;
        if session.user_session_id.is_some() {
            self.user_session_id = session.user_session_id.clone();
        }
        self.checked_at = Some(session.started_at);
        self.signed_out_at = None;
        self.check_error = None;
        self.session = Some(Arc::new(session));
    }

    /// Marks the account signed out and returns `true` if it transitioned from not signed out.
    fn end(&mut self, now: DateTime<Utc>) -> bool {
        let transitioned = self.signed_out_at.is_none();
        self.session = None;
        self.signed_out_at = Some(now);
        self.checked_at = Some(now);
        self.check_error = None;
        transitioned
    }

    /// Known to be signed out, and not due for another try.
    fn is_given_up(&self, now: DateTime<Utc>) -> bool {
        self.signed_out_at
            .is_some_and(|at| now.signed_duration_since(at) < RECHECK_AFTER)
    }
}

#[derive(Default)]
struct State {
    /// Counts accounts, so that an answer to the previous one changes nothing about this one.
    generation: u64,
    account: Option<Account>,
}

/// One request's view of the account.
pub(crate) struct SignedIn {
    generation: u64,
    session: Arc<AccountSession>,
    cookie: String,
    authorization: String,
}

impl SignedIn {
    pub(crate) fn visitor_data(&self) -> &str {
        &self.session.visitor_data
    }

    pub(crate) fn started_at(&self) -> DateTime<Utc> {
        self.session.started_at
    }

    /// What makes a request one of the account's.
    pub(crate) fn headers(&self) -> Vec<(&'static str, String)> {
        let mut headers = vec![
            ("Cookie", self.cookie.clone()),
            ("Authorization", self.authorization.clone()),
            ("X-Origin", ORIGIN.to_string()),
            ("X-Goog-AuthUser", self.session.session_index.clone()),
            ("X-Youtube-Bootstrap-Logged-In", "true".to_string()),
        ];
        if let Some(page) = &self.session.delegated_session_id {
            headers.push(("X-Goog-PageId", page.clone()));
        }
        headers
    }
}

/// Called without arguments when [`AccountManager::stored`] has something new to store.
pub type AccountChangedFn = Arc<dyn Fn() + Send + Sync>;

/// Called with the opaque dead-session fingerprint when the account transitions into `SignedOut`.
pub type AccountSignedOutFn = Arc<dyn Fn(String) + Send + Sync>;

/// Holds the account and keeps its session up to date.
#[derive(Default)]
pub struct AccountManager {
    state: RwLock<State>,
    /// Held while the home page is asked, so that it is asked once.
    checking: tokio::sync::Mutex<()>,
    on_change: RwLock<Option<AccountChangedFn>>,
    on_signed_out: RwLock<Option<AccountSignedOutFn>>,
}

impl fmt::Debug for AccountManager {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AccountManager")
            .field("status", &self.status())
            .finish_non_exhaustive()
    }
}

impl AccountManager {
    fn read(&self) -> RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Called after every change worth storing. It may come from any thread and must not block.
    pub fn set_change_callback(&self, callback: AccountChangedFn) {
        *self.on_change.write().unwrap_or_else(|e| e.into_inner()) = Some(callback);
    }

    /// Called once when the account transitions into `SignedOut`, with an opaque hash of the
    /// dead sign-in cookies. It may come from any thread and must not block.
    pub fn set_signed_out_callback(&self, callback: AccountSignedOutFn) {
        *self
            .on_signed_out
            .write()
            .unwrap_or_else(|e| e.into_inner()) = Some(callback);
    }

    fn changed(&self) {
        let callback = self
            .on_change
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(callback) = callback {
            callback();
        }
    }

    fn notify_signed_out(&self, fingerprint: String) {
        let callback = self
            .on_signed_out
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(callback) = callback {
            callback(fingerprint);
        }
    }

    /// Opaque fingerprint of the current account when it is signed out (`None` otherwise).
    pub fn signed_out_fingerprint(&self) -> Option<String> {
        let state = self.read();
        let account = state.account.as_ref()?;
        account
            .signed_out_at
            .map(|_| account.cookies.login_fingerprint())
    }

    /// Takes over an account stored earlier. Whether it is still signed in shows at first use.
    pub fn restore(&self, stored: &StoredAccount) -> Result<(), YouTubeError> {
        let cookies = AccountCookies::parse(&stored.cookies)?;
        let mut state = self.write();
        state.generation += 1;
        state.account = Some(Account::new(
            cookies,
            stored.added_at,
            stored.user_session_id.clone(),
        ));
        Ok(())
    }

    /// The account to store, or `None` if there is none.
    pub fn stored(&self) -> Option<StoredAccount> {
        let state = self.read();
        let account = state.account.as_ref()?;
        Some(StoredAccount {
            cookies: account.cookies.header(),
            added_at: account.added_at,
            user_session_id: account.user_session_id.clone(),
        })
    }

    pub fn status(&self) -> TubeAccountStatus {
        let state = self.read();
        let Some(account) = &state.account else {
            return TubeAccountStatus::default();
        };
        let text = |at: DateTime<Utc>| at.to_rfc3339_opts(SecondsFormat::Secs, true);
        TubeAccountStatus {
            state: match (&account.session, account.signed_out_at) {
                (_, Some(_)) => TubeAccountState::SignedOut,
                (Some(_), None) => TubeAccountState::SignedIn,
                (None, None) => TubeAccountState::Unchecked,
            },
            premium: account.premium,
            device_bound: account.device_bound,
            added_at: Some(text(account.added_at)),
            checked_at: account.checked_at.map(text),
            detail: account.check_error.clone(),
        }
    }

    /// An error if asking YouTube is pointless.
    pub(crate) fn check(&self) -> Result<(), YouTubeError> {
        self.current(Utc::now(), true).map(|_| ())
    }

    /// The session if there is one. `Ok(None)`: ask the home page first.
    fn current(
        &self,
        now: DateTime<Utc>,
        even_overdue: bool,
    ) -> Result<Option<SignedIn>, YouTubeError> {
        let refused = |why: &str| Err(YouTubeError::AccountRequired(why.into()));
        let state = self.read();
        let Some(account) = &state.account else {
            return refused(NO_ACCOUNT);
        };
        if account.is_given_up(now) {
            return refused(SIGNED_OUT);
        }
        let usable = |s: &&Arc<AccountSession>| {
            account.signed_out_at.is_none()
                && (even_overdue || !s.older_than(SESSION_LIFETIME, now))
        };
        Ok(account
            .session
            .as_ref()
            .filter(usable)
            .map(|session| SignedIn {
                generation: state.generation,
                session: session.clone(),
                cookie: account.cookies.header(),
                authorization: account
                    .cookies
                    .authorization(session.user_session_id.as_deref(), now.timestamp()),
            }))
    }

    /// The account, ready to ask with. Opens its session if there is none or it is overdue.
    pub(crate) async fn ready(
        &self,
        transport: &dyn Transport,
        user_agent: &str,
    ) -> Result<SignedIn, YouTubeError> {
        if let Some(ready) = self.current(Utc::now(), false)? {
            return Ok(ready);
        }
        let _checking = self.checking.lock().await;
        // Somebody else may have asked meanwhile.
        if let Some(ready) = self.current(Utc::now(), false)? {
            return Ok(ready);
        }
        let asked = self.ask_home_page(transport, user_agent).await;
        match (self.current(Utc::now(), true)?, asked) {
            (Some(ready), _) => Ok(ready),
            (None, Err(err)) => Err(err),
            (None, Ok(())) => Err(YouTubeError::AccountRequired(NO_ACCOUNT.into())),
        }
    }

    /// Replaces a session that is missing or nearly overdue. An account known to be signed out
    /// is left alone until somebody wants to watch something.
    pub(crate) async fn renew_ahead(&self, transport: &dyn Transport, user_agent: &str) {
        let due = || match &self.read().account {
            Some(account) if account.signed_out_at.is_none() => match &account.session {
                Some(session) => session.older_than(SESSION_LIFETIME - RENEW_AHEAD, Utc::now()),
                None => true,
            },
            _ => false,
        };
        if !due() {
            return;
        }
        let _checking = self.checking.lock().await;
        if !due() {
            return;
        }
        if let Err(err) = self.ask_home_page(transport, user_agent).await {
            tracing::warn!(error = %err, "checking the youtube account failed");
        }
    }

    async fn ask_home_page(
        &self,
        transport: &dyn Transport,
        user_agent: &str,
    ) -> Result<(), YouTubeError> {
        let (generation, cookies) = {
            let state = self.read();
            match &state.account {
                Some(account) => (state.generation, account.cookies.clone()),
                None => return Err(YouTubeError::AccountRequired(NO_ACCOUNT.into())),
            }
        };
        let opened = open_session(transport, user_agent, &cookies).await;
        let mut worth_saving = false;
        let mut signed_out_fp = None;
        let result = {
            let mut state = self.write();
            if state.generation != generation {
                return Ok(());
            }
            let Some(account) = state.account.as_mut() else {
                return Ok(());
            };
            match opened {
                Ok((session, set_cookies)) => {
                    let learned_uid = session.user_session_id.is_some()
                        && account.user_session_id != session.user_session_id;
                    worth_saving =
                        account.cookies.apply(&set_cookies, Utc::now()).worth_saving || learned_uid;
                    account.start(session);
                    Ok(())
                }
                Err(err @ YouTubeError::AccountRequired(_)) => {
                    tracing::warn!("youtube has signed the account out");
                    if account.end(Utc::now()) {
                        signed_out_fp = Some(account.cookies.login_fingerprint());
                    }
                    Err(err)
                }
                Err(err) => {
                    account.check_error = Some(err.to_string());
                    Err(err)
                }
            }
        };
        if worth_saving {
            self.changed();
        }
        if let Some(fp) = signed_out_fp {
            self.notify_signed_out(fp);
        }
        result
    }

    /// Checks that `cookies` are signed in and only then puts them in the place of the account
    /// used so far.
    pub(crate) async fn replace(
        &self,
        transport: &dyn Transport,
        user_agent: &str,
        mut cookies: AccountCookies,
    ) -> Result<(), YouTubeError> {
        let _checking = self.checking.lock().await;
        let (session, set_cookies) = open_session(transport, user_agent, &cookies).await?;
        cookies.apply(&set_cookies, Utc::now());
        {
            let mut account = Account::new(cookies, Utc::now(), session.user_session_id.clone());
            account.start(session);
            let mut state = self.write();
            state.generation += 1;
            state.account = Some(account);
        }
        self.changed();
        Ok(())
    }

    /// Refreshes an existing signed-out account's cookies without ever signing in a missing
    /// account, switching to a different Google account, or overwriting an account that an admin
    /// replaced or removed while the keeper was running.
    pub(crate) async fn refresh(
        &self,
        transport: &dyn Transport,
        user_agent: &str,
        mut cookies: AccountCookies,
        expected_fingerprint: &str,
    ) -> Result<AccountRefreshOutcome, YouTubeError> {
        let _checking = self.checking.lock().await;
        let (generation, added_at, expected_uid, same_sapisid) = {
            let state = self.read();
            let Some(account) = &state.account else {
                return Ok(AccountRefreshOutcome::NoAccount);
            };
            if account.signed_out_at.is_none()
                || account.cookies.login_fingerprint() != expected_fingerprint
            {
                return Ok(AccountRefreshOutcome::ChangedMeanwhile);
            }
            let same_sapisid = account.cookies.same_sign_in(&cookies);
            if !same_sapisid && account.user_session_id.is_none() {
                return Ok(AccountRefreshOutcome::OtherSignIn);
            }
            (
                state.generation,
                account.added_at,
                account.user_session_id.clone(),
                same_sapisid,
            )
        };
        let (session, set_cookies) = open_session(transport, user_agent, &cookies).await?;
        let same_uid = match (&expected_uid, &session.user_session_id) {
            (Some(a), Some(b)) => Some(a == b),
            _ => None,
        };
        // Reject when either account ID explicitly mismatches, or when SAPISID changed and
        // USER_SESSION_ID could not confirm it is still the same Google account.
        if same_uid == Some(false) || (!same_sapisid && same_uid != Some(true)) {
            return Ok(AccountRefreshOutcome::OtherSignIn);
        }
        cookies.apply(&set_cookies, Utc::now());
        {
            let mut state = self.write();
            if state.generation != generation {
                return Ok(AccountRefreshOutcome::ChangedMeanwhile);
            }
            let Some(current) = &state.account else {
                return Ok(AccountRefreshOutcome::ChangedMeanwhile);
            };
            if current.signed_out_at.is_none()
                || current.cookies.login_fingerprint() != expected_fingerprint
            {
                return Ok(AccountRefreshOutcome::ChangedMeanwhile);
            }
            let uid = session.user_session_id.clone().or(expected_uid);
            let mut account = Account::new(cookies, added_at, uid);
            account.start(session);
            state.generation += 1;
            state.account = Some(account);
        }
        self.changed();
        Ok(AccountRefreshOutcome::Done)
    }

    /// Forgets the account. Returns whether there was one.
    pub(crate) fn remove(&self) -> bool {
        let removed = {
            let mut state = self.write();
            state.generation += 1;
            state.account.take().is_some()
        };
        if removed {
            self.changed();
        }
        removed
    }

    /// Tries a signed-out account again at the next request rather than in a few minutes.
    pub(crate) fn recheck_soon(&self) {
        if let Some(account) = self.write().account.as_mut() {
            if account.signed_out_at.take().is_some() {
                account.session = None;
            }
        }
    }

    /// Takes over the cookies an answer to `asked_as` set.
    pub(crate) fn observe(&self, asked_as: &SignedIn, set_cookies: &[String]) {
        if set_cookies.is_empty() {
            return;
        }
        let change = {
            let mut state = self.write();
            let current = state.generation == asked_as.generation;
            match state.account.as_mut().filter(|_| current) {
                Some(account) => account.cookies.apply(set_cookies, Utc::now()),
                None => return,
            }
        };
        if change.worth_saving {
            self.changed();
        }
        if change.signed_out {
            self.doubt(asked_as);
        }
    }

    /// YouTube did not take `asked_as` for the account. Returns what to tell whoever asked.
    pub(crate) fn refused(&self, asked_as: &SignedIn) -> YouTubeError {
        self.doubt(asked_as);
        YouTubeError::AccountRequired(SIGNED_OUT.into())
    }

    /// Has the next request ask the home page again, or gives the account up if the home page
    /// has only just confirmed it.
    fn doubt(&self, asked_as: &SignedIn) {
        let now = Utc::now();
        let signed_out_fp = {
            let mut state = self.write();
            if state.generation != asked_as.generation {
                return;
            }
            let Some(account) = state.account.as_mut() else {
                return;
            };
            match &account.session {
                // Looked at again since.
                Some(session) if session.started_at != asked_as.session.started_at => None,
                Some(session) if session.older_than(JUST_CONFIRMED, now) => {
                    account.session = None;
                    None
                }
                Some(_) => {
                    tracing::warn!("youtube no longer accepts the account");
                    account
                        .end(now)
                        .then(|| account.cookies.login_fingerprint())
                }
                None => None,
            }
        };
        if let Some(fp) = signed_out_fp {
            self.notify_signed_out(fp);
        }
    }
}

/// Loads the home page with `cookies`. Returns the session and the cookies the page set.
async fn open_session(
    transport: &dyn Transport,
    user_agent: &str,
    cookies: &AccountCookies,
) -> Result<(AccountSession, Vec<String>), YouTubeError> {
    let user_agent = user_agent.trim_end_matches(",gzip(gfe)");
    let reply = transport
        .send(HttpRequest {
            url: HOME_URL.to_string(),
            headers: vec![
                ("User-Agent", user_agent.to_string()),
                ("Accept-Language", "en-US,en;q=0.9".to_string()),
                ("Cookie", cookies.header()),
            ],
            body: None,
            limit: MAX_BOOTSTRAP_BODY,
        })
        .await?;
    match reply.status {
        200..=299 => {}
        // To Google's sign-in page.
        300..=399 => return Err(YouTubeError::AccountRequired(SIGNED_OUT.into())),
        429 => {
            return Err(YouTubeError::RateLimited(
                "HTTP 429 while checking the account".into(),
            ))
        }
        status => {
            return Err(YouTubeError::Network(format!(
                "HTTP {status} while checking the account"
            )))
        }
    }
    let session = AccountSession::read(&into_text(reply.body)?, Utc::now())?;
    Ok((session, reply.set_cookies))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::innertube::transport::HttpReply;
    use futures::future::BoxFuture;
    use futures::FutureExt;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    pub(crate) const COOKIES: &str =
        "SAPISID=sapi/one; __Secure-1PAPISID=sapi/one; __Secure-3PAPISID=sapi/three; LOGIN_INFO=AFmmF2s:QUQ3; SIDCC=old";

    /// A signed-in home page.
    pub(crate) fn home_page(premium: bool) -> String {
        let logo = if premium {
            "YOUTUBE_PREMIUM_LOGO"
        } else {
            "YOUTUBE_LOGO"
        };
        format!(
            r#"<script>ytcfg.set({{"LOGGED_IN":true,"VISITOR_DATA":"CgtBY2NvdW50VmlzaXQ%3D","USER_SESSION_ID":"1234","SESSION_INDEX":"0","DELEGATED_SESSION_ID":null}});var logo={{"iconType":"{logo}"}};</script>"#
        )
    }

    const SIGNED_OUT_PAGE: &str =
        r#"<script>ytcfg.set({"LOGGED_IN":false,"VISITOR_DATA":"CgtBbm9ueW1vdXM%3D"});</script>"#;

    /// Answers with its replies in turn and repeats the last one.
    struct Pages {
        replies: Mutex<Vec<HttpReply>>,
        asked: Mutex<Vec<HttpRequest>>,
    }

    impl Pages {
        fn new(replies: impl IntoIterator<Item = HttpReply>) -> Self {
            Self {
                replies: Mutex::new(replies.into_iter().collect()),
                asked: Mutex::default(),
            }
        }

        fn count(&self) -> usize {
            self.asked.lock().unwrap().len()
        }
    }

    impl Transport for Pages {
        fn send(
            &self,
            request: HttpRequest,
        ) -> BoxFuture<'static, Result<HttpReply, YouTubeError>> {
            self.asked.lock().unwrap().push(request);
            let mut replies = self.replies.lock().unwrap();
            let reply = match replies.len() {
                0 => Err(YouTubeError::Network("offline".into())),
                1 => Ok(replies[0].clone()),
                _ => Ok(replies.remove(0)),
            };
            async move { reply }.boxed()
        }
    }

    fn page(body: impl Into<String>) -> HttpReply {
        HttpReply {
            status: 200,
            body: body.into().into(),
            ..Default::default()
        }
    }

    fn stored(cookies: &str) -> StoredAccount {
        StoredAccount {
            cookies: cookies.into(),
            added_at: "2027-01-01T00:00:00Z".parse().unwrap(),
            user_session_id: Some("1234".into()),
        }
    }

    fn restored() -> AccountManager {
        let manager = AccountManager::default();
        manager.restore(&stored(COOKIES)).unwrap();
        manager
    }

    fn age_session(manager: &AccountManager, by: Duration) {
        let mut state = manager.write();
        let account = state.account.as_mut().unwrap();
        let mut session = (**account.session.as_ref().unwrap()).clone();
        session.started_at -= by;
        account.session = Some(Arc::new(session));
    }

    #[test]
    fn reads_a_cookie_header_and_nothing_less_than_a_sign_in() {
        for text in [COOKIES.to_string(), format!("  cookie: {COOKIES}\n")] {
            let cookies = AccountCookies::parse(&text).unwrap();
            assert_eq!(cookies.header(), COOKIES);
            assert_eq!(AccountCookies::parse(&cookies.header()).unwrap(), cookies);
        }
        let error = |text: &str| AccountCookies::parse(text).unwrap_err().to_string();
        assert!(error("").contains("no youtube.com cookies"));
        assert!(error("hello").contains("no youtube.com cookies"));
        let no_login = error("SAPISID=secret-value; PREF=f6");
        assert!(no_login.contains("(LOGIN_INFO missing)"), "{no_login}");
        assert!(!no_login.contains("secret-value"));
        assert!(error("LOGIN_INFO=x").contains("(SAPISID missing)"));
        assert!(error("PREF=x").contains("(LOGIN_INFO and SAPISID missing)"));
        assert!(error(&"x".repeat(MAX_COOKIE_TEXT + 1)).contains("too long"));
        assert!(
            error(&format!("{COOKIES}; BIG={}", "x".repeat(MAX_COOKIE_HEADER)))
                .contains("more cookies")
        );
    }

    #[test]
    fn a_line_break_cannot_smuggle_in_a_header() {
        let text = format!("{COOKIES}; PREF=a\r\nX-Evil: 1");
        let header = AccountCookies::parse(&text).unwrap().header();
        assert!(!header.contains(['\r', '\n']) && !header.contains("X-Evil"));
    }

    #[test]
    fn reads_only_what_youtube_gets_from_a_cookies_file() {
        let now = "2027-01-01T00:00:00Z".parse().unwrap();
        let later = 1_900_000_000;
        let file = [
            "# Netscape HTTP Cookie File".to_string(),
            format!(".youtube.com\tTRUE\t/\tTRUE\t{later}\tSAPISID\tsapi/one"),
            format!("#HttpOnly_.youtube.com\tTRUE\t/\tTRUE\t{later}\tLOGIN_INFO\tinfo"),
            ".youtube.com\tTRUE\t/\tTRUE\t0\tYSC\tsession".to_string(),
            ".youtube.com\tTRUE\t/\tTRUE\t1600000000\tOLD\texpired".to_string(),
            format!("www.youtube.com\tFALSE\t/\tTRUE\t{later}\tHOST\twww"),
            format!("www.youtube.com\tFALSE\t/watch\tTRUE\t{later}\tELSEWHERE\tpath"),
            format!(".google.com\tTRUE\t/\tTRUE\t{later}\tSID\tgoogle"),
            format!(".notyoutube.com\tTRUE\t/\tTRUE\t{later}\tSID\tother"),
        ]
        .join("\r\n");
        assert_eq!(
            AccountCookies::parse_at(&file, now).unwrap().header(),
            "SAPISID=sapi/one; LOGIN_INFO=info; YSC=session; HOST=www"
        );
    }

    #[test]
    fn values_stay_out_of_debug_output() {
        let manager = restored();
        let cookies = AccountCookies::parse(COOKIES).unwrap();
        let text = format!("{manager:?} {cookies:?} {:?}", manager.stored());
        for secret in ["sapi/one", "sapi/three", "AFmmF2s"] {
            assert!(!text.contains(secret), "{text}");
        }
    }

    #[test]
    fn authorization_is_computed_like_youtubes_pages_do() {
        let cookies = AccountCookies::parse(COOKIES).unwrap();
        let hash = |text: &str| hex::encode(Sha1::digest(text));
        // FIPS 180 test vector: this is SHA-1.
        assert_eq!(hash("abc"), "a9993e364706816aba3e25717850c26c9cd0d89d");
        let one = hash("1234 1700000000 sapi/one https://www.youtube.com");
        let three = hash("1234 1700000000 sapi/three https://www.youtube.com");
        assert_eq!(
            cookies.authorization(Some("1234"), 1_700_000_000),
            format!(
                "SAPISIDHASH 1700000000_{one}_u SAPISID1PHASH 1700000000_{one}_u SAPISID3PHASH 1700000000_{three}_u"
            )
        );
        let only_third = AccountCookies::parse("LOGIN_INFO=x; __Secure-3PAPISID=sapi/three");
        let plain = hash("1700000000 sapi/three https://www.youtube.com");
        assert_eq!(
            only_third.unwrap().authorization(None, 1_700_000_000),
            format!("SAPISIDHASH 1700000000_{plain} SAPISID3PHASH 1700000000_{plain}")
        );
    }

    #[test]
    fn answers_update_the_cookies() {
        let now = "2027-01-01T00:00:00Z".parse().unwrap();
        let mut cookies = AccountCookies::parse(COOKIES).unwrap();
        let mut apply = |raw: &str| cookies.apply(&[raw.to_string()], now);
        let nothing = CookieChange::default();
        let save = CookieChange {
            worth_saving: true,
            ..nothing
        };
        let year = "Expires=Sat, 01-Jan-2028 00:00:00 GMT; Domain=.youtube.com; Path=/; Secure";
        assert_eq!(apply(&format!("SIDCC=new; {year}")), nothing);
        assert_eq!(apply(&format!("PREF=f6=4; {year}")), save);
        assert_eq!(apply(&format!("PREF=f6=4; {year}")), nothing);
        assert_eq!(apply("OTHER=1; Domain=.google.com; Path=/"), nothing);
        assert_eq!(apply("OTHER=1; Path=/watch"), nothing);
        assert_eq!(apply("not a cookie"), nothing);
        assert_eq!(
            apply("PREF=x; Expires=Thu, 01 Jan 1970 00:00:01 GMT; Path=/"),
            save
        );
        assert_eq!(
            apply("LOGIN_INFO=; Max-Age=0; Domain=.youtube.com; Path=/"),
            CookieChange {
                signed_out: true,
                ..nothing
            }
        );
        // The sign-in is checked before it is given up.
        assert_eq!(cookies.header(), COOKIES.replace("SIDCC=old", "SIDCC=new"));
    }

    #[test]
    fn reads_the_home_page() {
        let now = Utc::now();
        let session = AccountSession::read(&home_page(true), now).unwrap();
        assert_eq!(session.visitor_data, "CgtBY2NvdW50VmlzaXQ%3D");
        assert_eq!(session.user_session_id.as_deref(), Some("1234"));
        assert_eq!(session.delegated_session_id, None);
        assert_eq!(session.session_index, "0");
        assert!(session.premium);
        assert!(
            !AccountSession::read(&home_page(false), now)
                .unwrap()
                .premium
        );

        let header_break = home_page(true).replace("1234", r"12\r\nX: 1");
        let session = AccountSession::read(&header_break, now).unwrap();
        assert_eq!(session.user_session_id, None);

        let kind = |html: &str| AccountSession::read(html, now).unwrap_err().kind();
        assert_eq!(kind(SIGNED_OUT_PAGE), "account_required");
        // A page that changed is no proof that the account is gone.
        assert_eq!(kind("<html></html>"), "parse");
    }

    #[tokio::test]
    async fn asks_the_home_page_once_for_everybody() {
        let pages = Pages::new([page(home_page(true))]);
        let manager = restored();
        assert_eq!(manager.status().state, TubeAccountState::Unchecked);
        let agent = "Chrome,gzip(gfe)";
        let (one, two) = tokio::join!(manager.ready(&pages, agent), manager.ready(&pages, agent));
        let headers = one.unwrap().headers();
        assert!(headers.contains(&("X-Goog-AuthUser", "0".into())));
        assert!(headers.contains(&("X-Youtube-Bootstrap-Logged-In", "true".into())));
        assert!(!headers.iter().any(|(name, _)| *name == "X-Goog-PageId"));
        two.unwrap();
        assert_eq!(pages.count(), 1);
        let asked = pages.asked.lock().unwrap()[0].clone();
        assert_eq!(asked.url, HOME_URL);
        assert!(asked.headers.contains(&("User-Agent", "Chrome".into())));
        assert!(asked.headers.contains(&("Cookie", COOKIES.into())));

        let status = manager.status();
        assert_eq!(status.state, TubeAccountState::SignedIn);
        assert_eq!(status.premium, Some(true));
        assert_eq!(status.added_at.as_deref(), Some("2027-01-01T00:00:00Z"));
    }

    #[tokio::test]
    async fn without_an_account_youtube_is_not_asked() {
        let pages = Pages::new([page(home_page(true))]);
        let manager = AccountManager::default();
        let err = manager.ready(&pages, "ua").await.err().unwrap();
        assert_eq!(err, YouTubeError::AccountRequired(NO_ACCOUNT.into()));
        assert_eq!(manager.check(), Err(err));
        manager.renew_ahead(&pages, "ua").await;
        assert_eq!(pages.count(), 0);
        assert_eq!(manager.status(), TubeAccountStatus::default());
        assert_eq!(manager.stored(), None);
    }

    #[tokio::test]
    async fn a_signed_out_account_is_left_alone_for_a_while() {
        let pages = Pages::new([page(SIGNED_OUT_PAGE), page(home_page(false))]);
        let manager = restored();
        manager.check().unwrap();
        for _ in 0..3 {
            let err = manager.ready(&pages, "ua").await.err().unwrap();
            assert_eq!(err.kind(), "account_required");
        }
        manager.renew_ahead(&pages, "ua").await;
        assert_eq!(pages.count(), 1);
        assert_eq!(manager.status().state, TubeAccountState::SignedOut);
        assert!(manager.check().is_err());
        assert!(manager.stored().is_some(), "the cookies are kept");

        manager.recheck_soon();
        manager.ready(&pages, "ua").await.unwrap();
        assert_eq!(manager.status().state, TubeAccountState::SignedIn);
        assert_eq!(manager.status().premium, Some(false));
    }

    #[tokio::test]
    async fn an_outage_does_not_sign_the_account_out() {
        let manager = restored();
        let offline = Pages::new([]);
        let err = manager.ready(&offline, "ua").await.err().unwrap();
        assert_eq!(err.kind(), "network");
        let status = manager.status();
        assert_eq!(status.state, TubeAccountState::Unchecked);
        assert!(status.detail.unwrap().contains("offline"));

        let pages = Pages::new([page(home_page(true))]);
        manager.ready(&pages, "ua").await.unwrap();
        assert_eq!(manager.status().detail, None);
        // An overdue session is better than none.
        age_session(&manager, SESSION_LIFETIME);
        manager.ready(&offline, "ua").await.unwrap();
        assert_eq!(offline.count(), 2);
    }

    #[tokio::test]
    async fn upkeep_renews_the_session_before_it_is_due() {
        let pages = Pages::new([page(home_page(true))]);
        let manager = restored();
        manager.renew_ahead(&pages, "ua").await;
        manager.renew_ahead(&pages, "ua").await;
        assert_eq!(pages.count(), 1);
        age_session(&manager, SESSION_LIFETIME - RENEW_AHEAD);
        manager.renew_ahead(&pages, "ua").await;
        assert_eq!(pages.count(), 2);
    }

    #[tokio::test]
    async fn a_refusal_is_checked_unless_the_account_was_just_confirmed() {
        let pages = Pages::new([page(home_page(true))]);
        let manager = restored();
        let first = manager.ready(&pages, "ua").await.unwrap();
        age_session(&manager, JUST_CONFIRMED);
        let used = manager.ready(&pages, "ua").await.unwrap();
        // The session `first` was asked with has been replaced.
        assert_eq!(manager.refused(&first).kind(), "account_required");
        assert_eq!(manager.status().state, TubeAccountState::SignedIn);

        assert_eq!(manager.refused(&used).kind(), "account_required");
        assert_eq!(manager.status().state, TubeAccountState::Unchecked);
        let again = manager.ready(&pages, "ua").await.unwrap();
        assert_eq!(pages.count(), 2);
        manager.refused(&again);
        assert_eq!(manager.status().state, TubeAccountState::SignedOut);
    }

    #[tokio::test]
    async fn a_replacement_has_to_be_signed_in() {
        let changes = Arc::new(AtomicUsize::new(0));
        let manager = restored();
        let counter = changes.clone();
        manager.set_change_callback(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }));
        let fresh = AccountCookies::parse("LOGIN_INFO=b; SAPISID=second").unwrap();

        let signed_out = Pages::new([page(SIGNED_OUT_PAGE)]);
        let err = manager.replace(&signed_out, "ua", fresh.clone()).await;
        assert_eq!(err.unwrap_err().kind(), "account_required");
        let moved = Pages::new([HttpReply {
            status: 302,
            ..Default::default()
        }]);
        let err = manager.replace(&moved, "ua", fresh.clone()).await;
        assert_eq!(err.unwrap_err().kind(), "account_required");
        assert_eq!(manager.stored().unwrap().cookies, COOKIES);
        assert_eq!(changes.load(Ordering::Relaxed), 0);

        let old = manager
            .ready(&Pages::new([page(home_page(true))]), "ua")
            .await
            .unwrap();
        let mut reply = page(home_page(true));
        reply.set_cookies = vec!["PREF=x; Path=/".into()];
        let pages = Pages::new([reply]);
        manager.replace(&pages, "ua", fresh).await.unwrap();
        let now_stored = "LOGIN_INFO=b; SAPISID=second; PREF=x";
        assert_eq!(manager.stored().unwrap().cookies, now_stored);
        assert_eq!(changes.load(Ordering::Relaxed), 1);

        // An answer to the old account arrives late.
        manager.observe(&old, &["LOGIN_INFO=a; Path=/".to_string()]);
        manager.refused(&old);
        assert_eq!(manager.stored().unwrap().cookies, now_stored);
        assert_eq!(manager.status().state, TubeAccountState::SignedIn);

        assert!(manager.remove());
        assert!(!manager.remove());
        assert_eq!(manager.stored(), None);
        assert_eq!(changes.load(Ordering::Relaxed), 2);
    }

    #[tokio::test]
    async fn cookies_an_answer_sets_are_stored_when_they_matter() {
        let changes = Arc::new(AtomicUsize::new(0));
        let manager = restored();
        let counter = changes.clone();
        manager.set_change_callback(Arc::new(move || {
            counter.fetch_add(1, Ordering::Relaxed);
        }));
        let pages = Pages::new([page(home_page(true))]);
        let used = manager.ready(&pages, "ua").await.unwrap();
        manager.observe(&used, &["SIDCC=new; Path=/".to_string()]);
        assert_eq!(changes.load(Ordering::Relaxed), 0);
        manager.observe(&used, &["LOGIN_INFO=renewed; Path=/".to_string()]);
        assert_eq!(changes.load(Ordering::Relaxed), 1);
        let cookies = manager.stored().unwrap().cookies;
        assert!(cookies.contains("LOGIN_INFO=renewed") && cookies.contains("SIDCC=new"));
    }

    #[tokio::test]
    async fn reads_device_bound_flag_and_fires_signed_out_callback_once_per_session() {
        let now = Utc::now();
        let dbsc_page = home_page(true).replace(
            r#""DELEGATED_SESSION_ID":null"#,
            r#""DELEGATED_SESSION_ID":null,"IS_DBSC":true"#,
        );
        let non_dbsc_page = home_page(false).replace(
            r#""DELEGATED_SESSION_ID":null"#,
            r#""DELEGATED_SESSION_ID":null,"IS_DBSC":false"#,
        );
        assert_eq!(
            AccountSession::read(&dbsc_page, now).unwrap().device_bound,
            Some(true)
        );
        assert_eq!(
            AccountSession::read(&non_dbsc_page, now)
                .unwrap()
                .device_bound,
            Some(false)
        );
        assert_eq!(
            AccountSession::read(&home_page(true), now)
                .unwrap()
                .device_bound,
            None
        );

        let a = AccountCookies::parse(COOKIES).unwrap().login_fingerprint();
        let a_with_pref = AccountCookies::parse(&format!("{COOKIES}; PREF=f6=4"))
            .unwrap()
            .login_fingerprint();
        let b = AccountCookies::parse("SAPISID=other; LOGIN_INFO=AFmmF2s:other")
            .unwrap()
            .login_fingerprint();
        assert_eq!(a, a_with_pref);
        assert_ne!(a, b);
        assert!(!a.contains("sapi/one") && !a.contains("AFmmF2s"));

        let seen: Arc<Mutex<Vec<String>>> = Arc::default();
        let seen_cb = Arc::clone(&seen);
        let manager = restored();
        manager.set_signed_out_callback(Arc::new(move |fp| {
            seen_cb.lock().unwrap().push(fp);
        }));

        let pages = Pages::new([page(dbsc_page)]);
        let used = manager.ready(&pages, "ua").await.unwrap();
        assert_eq!(manager.status().device_bound, Some(true));
        assert_eq!(manager.signed_out_fingerprint(), None);

        // Refusal immediately after confirmation signs the account out and fires once.
        manager.refused(&used);
        manager.refused(&used);
        assert_eq!(manager.status().state, TubeAccountState::SignedOut);
        assert_eq!(
            manager.signed_out_fingerprint().as_deref(),
            Some(a.as_str())
        );
        assert_eq!(seen.lock().unwrap().as_slice(), std::slice::from_ref(&a));

        // Re-signing in with another session and signing out fires again with its own fingerprint.
        let fresh = AccountCookies::parse("SAPISID=other; LOGIN_INFO=AFmmF2s:other").unwrap();
        manager
            .replace(&Pages::new([page(non_dbsc_page)]), "ua", fresh)
            .await
            .unwrap();
        assert_eq!(manager.status().device_bound, Some(false));
        let used_b = manager
            .ready(&Pages::new([page(home_page(false))]), "ua")
            .await
            .unwrap();
        manager.refused(&used_b);
        assert_eq!(seen.lock().unwrap().as_slice(), &[a, b]);
    }

    #[tokio::test]
    async fn refresh_never_signs_in_missing_switches_accounts_or_resurrects_removed() {
        // 0. Legacy restored account with no user_session_id persists once it learns it.
        let legacy_changes = Arc::new(AtomicUsize::new(0));
        let legacy = AccountManager::default();
        legacy
            .restore(&StoredAccount {
                cookies: COOKIES.into(),
                added_at: "2027-01-01T00:00:00Z".parse().unwrap(),
                user_session_id: None,
            })
            .unwrap();
        let lc = Arc::clone(&legacy_changes);
        legacy.set_change_callback(Arc::new(move || {
            lc.fetch_add(1, Ordering::Relaxed);
        }));
        legacy
            .ready(&Pages::new([page(home_page(true))]), "ua")
            .await
            .unwrap();
        assert_eq!(legacy_changes.load(Ordering::Relaxed), 1);
        assert_eq!(
            legacy.stored().unwrap().user_session_id.as_deref(),
            Some("1234")
        );

        // 1. Missing account: never contacts YouTube.
        let empty = AccountManager::default();
        let pages = Pages::new([page(home_page(true))]);
        let fresh = AccountCookies::parse(COOKIES).unwrap();
        let fp = fresh.login_fingerprint();
        assert_eq!(
            empty
                .refresh(&pages, "ua", fresh.clone(), &fp)
                .await
                .unwrap(),
            AccountRefreshOutcome::NoAccount
        );
        assert_eq!(pages.count(), 0);
        assert_eq!(empty.status().state, TubeAccountState::Missing);

        // 2. Same SAPISID refreshes a signed-out account in place and preserves added_at.
        let manager = restored();
        let original_added = manager.stored().unwrap().added_at;
        let used = manager
            .ready(&Pages::new([page(home_page(true))]), "ua")
            .await
            .unwrap();
        // While still SignedIn, refresh returns ChangedMeanwhile (no accidental overwrite).
        assert_eq!(
            manager
                .refresh(
                    &Pages::new([page(home_page(true))]),
                    "ua",
                    fresh.clone(),
                    &fp,
                )
                .await
                .unwrap(),
            AccountRefreshOutcome::ChangedMeanwhile
        );
        manager.refused(&used);
        assert_eq!(manager.status().state, TubeAccountState::SignedOut);
        let dead_fp = manager.signed_out_fingerprint().unwrap();

        let rotated = AccountCookies::parse(
            "SAPISID=sapi/one; __Secure-3PAPISID=sapi/three; LOGIN_INFO=AFmmF2s:NEW; SIDCC=new",
        )
        .unwrap();
        assert_eq!(
            manager
                .refresh(
                    &Pages::new([page(home_page(true))]),
                    "ua",
                    rotated,
                    &dead_fp,
                )
                .await
                .unwrap(),
            AccountRefreshOutcome::Done
        );
        assert_eq!(manager.status().state, TubeAccountState::SignedIn);
        assert_eq!(manager.stored().unwrap().added_at, original_added);
        assert!(manager.stored().unwrap().cookies.contains("AFmmF2s:NEW"));

        // 3. Different SAPISID but matching USER_SESSION_ID (e.g. passive_signin rotation) succeeds.
        let used2 = manager
            .ready(&Pages::new([page(home_page(true))]), "ua")
            .await
            .unwrap();
        manager.refused(&used2);
        let dead_fp2 = manager.signed_out_fingerprint().unwrap();
        let rotated_sapisid =
            AccountCookies::parse("SAPISID=sapi/rotated; LOGIN_INFO=AFmmF2s:PASSIVE").unwrap();
        assert_eq!(
            manager
                .refresh(
                    &Pages::new([page(home_page(true))]),
                    "ua",
                    rotated_sapisid,
                    &dead_fp2,
                )
                .await
                .unwrap(),
            AccountRefreshOutcome::Done
        );
        assert!(manager
            .stored()
            .unwrap()
            .cookies
            .contains("AFmmF2s:PASSIVE"));

        // 4. Different Google account (different SAPISID and different USER_SESSION_ID) is rejected.
        let used3 = manager
            .ready(&Pages::new([page(home_page(true))]), "ua")
            .await
            .unwrap();
        manager.refused(&used3);
        let dead_fp3 = manager.signed_out_fingerprint().unwrap();
        let other_page =
            home_page(false).replace(r#""USER_SESSION_ID":"1234""#, r#""USER_SESSION_ID":"9999""#);
        let other_cookies =
            AccountCookies::parse("SAPISID=sapi/someone-else; LOGIN_INFO=AFmmF2s:OTHER").unwrap();
        assert_eq!(
            manager
                .refresh(
                    &Pages::new([page(other_page)]),
                    "ua",
                    other_cookies,
                    &dead_fp3,
                )
                .await
                .unwrap(),
            AccountRefreshOutcome::OtherSignIn
        );
        assert!(manager
            .stored()
            .unwrap()
            .cookies
            .contains("AFmmF2s:PASSIVE"));

        // 5. Removing the account mid-refresh returns ChangedMeanwhile and never resurrects it.
        struct RemoveWhileChecking {
            manager: Arc<AccountManager>,
            body: String,
        }
        impl Transport for RemoveWhileChecking {
            fn send(
                &self,
                _request: HttpRequest,
            ) -> BoxFuture<'static, Result<HttpReply, YouTubeError>> {
                assert!(self.manager.remove());
                let reply = page(self.body.clone());
                async move { Ok(reply) }.boxed()
            }
        }
        let shared = Arc::new(restored());
        let u = shared
            .ready(&Pages::new([page(home_page(true))]), "ua")
            .await
            .unwrap();
        shared.refused(&u);
        let shared_fp = shared.signed_out_fingerprint().unwrap();
        let transport = RemoveWhileChecking {
            manager: Arc::clone(&shared),
            body: home_page(true),
        };
        assert_eq!(
            shared
                .refresh(&transport, "ua", fresh, &shared_fp)
                .await
                .unwrap(),
            AccountRefreshOutcome::ChangedMeanwhile
        );
        assert_eq!(shared.status().state, TubeAccountState::Missing);
        assert_eq!(shared.stored(), None);
    }
}
