//! Client for an external YouTube cookie keeper over a local Unix socket
//! (`TUBE_ACCOUNT_KEEPER_SOCKET`).
//!
//! McHub pulls cookies on demand; the keeper never pushes.
//! - While `account.state == Missing`, McHub never contacts the keeper automatically. An admin
//!   must explicitly click "Use keeper's account" (`POST /api/hub/admin/tube/account/keeper`),
//!   which issues `read` (reading the closed profile without starting a browser).
//! - When YouTube signs out an existing account (`SignedOut`), upkeep tries `read` + `refresh()`
//!   first, and at most one `renew` browser visit per outage. Temporary `read` errors (busy login
//!   window, unreachable socket, transient YouTube 429/5xx) do not permanently burn the `renew`
//!   allowance so later upkeep ticks can retry `read` cleanly without launching a browser.
//! - Every error/refresh re-verifies that the same dead session is still signed out, so a
//!   concurrent admin sign-in or removal is never overwritten or contradicted.

use crate::error::{ApiError, ApiResult};
use crate::tube::youtube_account::YouTubeAccountStore;
use axum::http::StatusCode;
use mchub_youtube::{AccountRefreshOutcome, YouTubeEngine, YouTubeError, MAX_COOKIE_TEXT};
use serde::Deserialize;
use std::fmt;
use std::path::PathBuf;
use std::sync::{Mutex, RwLock};
use std::time::Duration;

const READ_TIMEOUT: Duration = Duration::from_secs(15);
const RENEW_TIMEOUT: Duration = Duration::from_secs(90);
const RENEW_RETRY_DELAY: Duration = Duration::from_millis(250);
const MAX_RESPONSE_BYTES: usize = MAX_COOKIE_TEXT + 4096;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeeperCommand {
    Read,
    Renew,
}

impl KeeperCommand {
    fn wire(self) -> &'static [u8] {
        match self {
            Self::Read => b"read\n",
            Self::Renew => b"renew\n",
        }
    }

    fn timeout(self) -> Duration {
        match self {
            Self::Read => READ_TIMEOUT,
            Self::Renew => RENEW_TIMEOUT,
        }
    }
}

#[derive(Deserialize)]
struct KeeperReply {
    ok: bool,
    #[serde(default)]
    cookies: Option<String>,
    #[serde(default)]
    code: Option<String>,
    #[serde(default)]
    message: Option<String>,
}

impl fmt::Debug for KeeperReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("KeeperReply")
            .field("ok", &self.ok)
            .field("has_cookies", &self.cookies.is_some())
            .field("code", &self.code)
            .field("message", &self.message)
            .finish()
    }
}

#[derive(Debug)]
enum KeeperError {
    Unconfigured,
    Busy(String),
    NoProfile(String),
    NotSignedIn(String),
    Unavailable(String),
}

impl KeeperError {
    fn message(&self) -> &str {
        match self {
            Self::Unconfigured => "No YouTube cookie keeper socket is configured on this server.",
            Self::Busy(msg)
            | Self::NoProfile(msg)
            | Self::NotSignedIn(msg)
            | Self::Unavailable(msg) => msg,
        }
    }

    fn into_api_error(self) -> ApiError {
        match self {
            Self::Unconfigured => ApiError::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                "tube_keeper_unconfigured",
                "No YouTube cookie keeper is configured on this server.",
            ),
            Self::Busy(msg) => ApiError::with_code(StatusCode::CONFLICT, "tube_keeper_busy", msg),
            Self::NoProfile(msg) | Self::NotSignedIn(msg) => ApiError::with_code(
                StatusCode::UNPROCESSABLE_ENTITY,
                "tube_keeper_signed_out",
                msg,
            ),
            Self::Unavailable(msg) => ApiError::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                "tube_keeper_unavailable",
                msg,
            ),
        }
    }
}

/// Outcome of one automatic recovery pass for a signed-out YouTube account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeeperRecoveryOutcome {
    NotConfigured,
    AlreadyAttempted,
    Recovered,
    Aborted,
    Failed(String),
}

#[derive(Default)]
struct AttemptState {
    /// Dead-session fingerprint that already received a definitive non-recoverable answer
    /// (`OtherSignIn`, `NoProfile`, or failed `renew`) and must stop retrying until an admin acts.
    blocked_for: Option<String>,
    /// Dead-session fingerprint for which a `renew` browser visit was already performed (caps
    /// browser launches to at most one per outage).
    renew_used_for: Option<String>,
    /// Fingerprint of the session most recently installed by a `read` recovery; if that same
    /// session immediately signs out again (e.g. home page accepted it but `/player` refused it),
    /// the next pass escalates to at most one `renew` instead of looping on `read`.
    last_read_recovered_fp: Option<String>,
}

pub struct TubeAccountKeeper {
    socket: Option<PathBuf>,
    io_lock: tokio::sync::Mutex<()>,
    attempts: Mutex<AttemptState>,
    last_error: RwLock<Option<String>>,
}

impl fmt::Debug for TubeAccountKeeper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TubeAccountKeeper")
            .field("configured", &self.socket.is_some())
            .finish_non_exhaustive()
    }
}

fn same_signed_out(engine: &YouTubeEngine, fingerprint: &str) -> bool {
    engine
        .account()
        .and_then(|a| a.signed_out_fingerprint())
        .as_deref()
        == Some(fingerprint)
}

impl TubeAccountKeeper {
    pub fn new(socket: Option<PathBuf>) -> Self {
        Self {
            socket,
            io_lock: tokio::sync::Mutex::new(()),
            attempts: Mutex::new(AttemptState::default()),
            last_error: RwLock::new(None),
        }
    }

    pub fn is_configured(&self) -> bool {
        self.socket.is_some()
    }

    pub fn last_error(&self) -> Option<String> {
        self.last_error
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_error(&self, err: Option<String>) {
        *self.last_error.write().unwrap_or_else(|e| e.into_inner()) = err;
    }

    /// Clears recorded attempt and error state after an admin manually signs in, adopts the
    /// keeper's account, or removes the account.
    pub fn clear_state(&self) {
        *self.attempts.lock().unwrap_or_else(|e| e.into_inner()) = AttemptState::default();
        self.set_error(None);
    }

    fn fail_if_unchanged(&self, engine: &YouTubeEngine, fingerprint: &str, msg: String) -> KeeperRecoveryOutcome {
        if !same_signed_out(engine, fingerprint) {
            return KeeperRecoveryOutcome::Aborted;
        }
        self.set_error(Some(msg.clone()));
        KeeperRecoveryOutcome::Failed(msg)
    }

    /// Explicitly adopts the keeper's currently saved browser cookies (`read` only — never starts
    /// a browser) when an admin clicks "Use keeper's account". Fails fast with 409 if a
    /// background refresh is already talking to the keeper.
    pub async fn adopt_account(&self, engine: &YouTubeEngine) -> ApiResult<()> {
        let cookies = self
            .ask_nonblocking(KeeperCommand::Read)
            .await
            .map_err(|err| err.into_api_error())?;
        match engine.sign_in(&cookies).await {
            Ok(()) => {
                self.clear_state();
                Ok(())
            }
            Err(YouTubeError::InvalidInput(why)) => Err(ApiError::with_code(
                StatusCode::UNPROCESSABLE_ENTITY,
                "tube_account_unreadable",
                format!("McHub can't use the keeper's cookies: {why}."),
            )),
            Err(YouTubeError::AccountRequired(_)) => Err(ApiError::with_code(
                StatusCode::UNPROCESSABLE_ENTITY,
                "tube_account_refused",
                "YouTube doesn't accept the keeper's cookies. Sign in again in the keeper browser and try once more.",
            )),
            Err(err) => Err(crate::tube::proxy::map_yt_error(err)),
        }
    }

    /// Attempts recovery for a `SignedOut` account with `fingerprint`:
    /// - First `read` (no browser) unless this exact session was just recovered via `read` and
    ///   immediately signed out again.
    /// - Only if `read` cookies are refused/signed out and `renew` has not yet been used for this
    ///   outage, runs at most one `renew` browser visit.
    /// - Temporary `read` errors (busy window, unreachable socket, transient YouTube error)
    ///   report `Failed` without permanently burning `renew`, so later ticks retry `read` only.
    pub async fn try_recover_signed_out(
        &self,
        engine: &YouTubeEngine,
        store: &YouTubeAccountStore,
        fingerprint: &str,
    ) -> KeeperRecoveryOutcome {
        if self.socket.is_none() {
            return KeeperRecoveryOutcome::NotConfigured;
        }
        let (skip_read_loop, renew_already_used) = {
            let guard = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
            if guard.blocked_for.as_deref() == Some(fingerprint) {
                return KeeperRecoveryOutcome::AlreadyAttempted;
            }
            (
                guard.last_read_recovered_fp.as_deref() == Some(fingerprint),
                guard.renew_used_for.as_deref() == Some(fingerprint),
            )
        };

        // Step 1: try reading the closed profile without starting Chromium.
        if !skip_read_loop {
            match self.ask(KeeperCommand::Read).await {
                Ok(cookies) => match engine.refresh_account(&cookies, fingerprint).await {
                    Ok(AccountRefreshOutcome::Done) => {
                        if let Err(err) = store.save_now(engine).await {
                            tracing::warn!(error = %err, "Failed to persist refreshed YouTube account");
                        }
                        let new_fp = engine
                            .account()
                            .and_then(|a| a.stored())
                            .and_then(|s| mchub_youtube::account::cookie_fingerprint(&s.cookies));
                        {
                            let mut guard =
                                self.attempts.lock().unwrap_or_else(|e| e.into_inner());
                            guard.blocked_for = None;
                            guard.renew_used_for = None;
                            guard.last_read_recovered_fp = new_fp;
                        }
                        self.set_error(None);
                        tracing::info!("Refreshed McHub's YouTube account from the keeper profile");
                        return KeeperRecoveryOutcome::Recovered;
                    }
                    Ok(
                        AccountRefreshOutcome::NoAccount
                        | AccountRefreshOutcome::ChangedMeanwhile,
                    ) => {
                        return KeeperRecoveryOutcome::Aborted;
                    }
                    Ok(AccountRefreshOutcome::OtherSignIn) => {
                        if !same_signed_out(engine, fingerprint) {
                            return KeeperRecoveryOutcome::Aborted;
                        }
                        self.attempts
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .blocked_for = Some(fingerprint.to_string());
                        let msg = "The keeper browser is signed in to a different YouTube account. Open Admin Operations -> Pulse -> YouTube Engine and click Use keeper's account to switch.".to_string();
                        return self.fail_if_unchanged(engine, fingerprint, msg);
                    }
                    Err(YouTubeError::AccountRequired(_)) => {
                        // Stored profile cookies are also expired: fall through to one `renew`.
                    }
                    Err(err) => {
                        // Transient verification error (network/429/5xx): keep `read` retryable.
                        let msg = format!("Could not verify keeper cookies with YouTube: {err}");
                        return self.fail_if_unchanged(engine, fingerprint, msg);
                    }
                },
                Err(KeeperError::NoProfile(msg)) => {
                    if !same_signed_out(engine, fingerprint) {
                        return KeeperRecoveryOutcome::Aborted;
                    }
                    self.attempts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .blocked_for = Some(fingerprint.to_string());
                    return self.fail_if_unchanged(engine, fingerprint, msg);
                }
                Err(err @ KeeperError::Busy(_) | err @ KeeperError::Unavailable(_)) => {
                    // Temporary failure (open login window or stopped socket): do not burn renew.
                    return self.fail_if_unchanged(engine, fingerprint, err.message().to_string());
                }
                Err(KeeperError::NotSignedIn(_)) => {
                    // YouTube removed LOGIN_INFO from the profile: fall through to one `renew`.
                }
                Err(KeeperError::Unconfigured) => return KeeperRecoveryOutcome::NotConfigured,
            }
        }

        if renew_already_used {
            self.attempts
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .blocked_for = Some(fingerprint.to_string());
            return KeeperRecoveryOutcome::AlreadyAttempted;
        }
        if !same_signed_out(engine, fingerprint) {
            return KeeperRecoveryOutcome::Aborted;
        }
        {
            let mut guard = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
            guard.renew_used_for = Some(fingerprint.to_string());
        }

        // Step 2: run one bounded browser refresh cycle (`renew`), retrying once on immediate
        // socket reset/empty reply while a prior socket-activated worker finishes exiting.
        let cookies = match self.ask_renew_with_retry().await {
            Ok(cookies) => cookies,
            Err(err @ KeeperError::Busy(_) | err @ KeeperError::Unavailable(_)) => {
                return self.fail_if_unchanged(engine, fingerprint, err.message().to_string());
            }
            Err(err) => {
                if same_signed_out(engine, fingerprint) {
                    self.attempts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .blocked_for = Some(fingerprint.to_string());
                }
                return self.fail_if_unchanged(engine, fingerprint, err.message().to_string());
            }
        };

        match engine.refresh_account(&cookies, fingerprint).await {
            Ok(AccountRefreshOutcome::Done) => {
                if let Err(err) = store.save_now(engine).await {
                    tracing::warn!(error = %err, "Failed to persist renewed YouTube account");
                }
                let new_fp = engine
                    .account()
                    .and_then(|a| a.stored())
                    .and_then(|s| mchub_youtube::account::cookie_fingerprint(&s.cookies));
                {
                    let mut guard = self.attempts.lock().unwrap_or_else(|e| e.into_inner());
                    guard.blocked_for = None;
                    guard.last_read_recovered_fp = None;
                    // If the renewed cookies are identical to the dead ones or immediately sign
                    // out again, prevent another browser launch loop on the same session.
                    guard.renew_used_for = new_fp;
                }
                self.set_error(None);
                tracing::info!("Renewed McHub's YouTube account via the keeper browser");
                KeeperRecoveryOutcome::Recovered
            }
            Ok(AccountRefreshOutcome::NoAccount | AccountRefreshOutcome::ChangedMeanwhile) => {
                KeeperRecoveryOutcome::Aborted
            }
            Ok(AccountRefreshOutcome::OtherSignIn) => {
                if same_signed_out(engine, fingerprint) {
                    self.attempts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .blocked_for = Some(fingerprint.to_string());
                }
                let msg = "The keeper browser is signed in to a different YouTube account. Open Admin Operations -> Pulse -> YouTube Engine and click Use keeper's account to switch.".to_string();
                self.fail_if_unchanged(engine, fingerprint, msg)
            }
            Err(YouTubeError::AccountRequired(_)) => {
                if same_signed_out(engine, fingerprint) {
                    self.attempts
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .blocked_for = Some(fingerprint.to_string());
                }
                let msg = "YouTube still refused the account after refreshing the keeper browser. Sign in again manually on the host.".to_string();
                self.fail_if_unchanged(engine, fingerprint, msg)
            }
            Err(err) => {
                let msg = format!("Could not verify renewed keeper cookies with YouTube: {err}");
                self.fail_if_unchanged(engine, fingerprint, msg)
            }
        }
    }

    async fn ask_renew_with_retry(&self) -> Result<String, KeeperError> {
        match self.ask(KeeperCommand::Renew).await {
            Err(KeeperError::Unavailable(_)) => {
                tokio::time::sleep(RENEW_RETRY_DELAY).await;
                self.ask(KeeperCommand::Renew).await
            }
            other => other,
        }
    }

    async fn ask(&self, cmd: KeeperCommand) -> Result<String, KeeperError> {
        let Some(path) = self.socket.as_deref() else {
            return Err(KeeperError::Unconfigured);
        };
        let _guard = self.io_lock.lock().await;
        self.ask_socket(path, cmd).await
    }

    async fn ask_nonblocking(&self, cmd: KeeperCommand) -> Result<String, KeeperError> {
        let Some(path) = self.socket.as_deref() else {
            return Err(KeeperError::Unconfigured);
        };
        let Ok(_guard) = self.io_lock.try_lock() else {
            return Err(KeeperError::Busy(
                "The YouTube cookie keeper is currently busy. Try again in a moment.".into(),
            ));
        };
        self.ask_socket(path, cmd).await
    }

    #[cfg(unix)]
    async fn ask_socket(
        &self,
        path: &std::path::Path,
        cmd: KeeperCommand,
    ) -> Result<String, KeeperError> {
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
        use tokio::net::UnixStream;

        let io = async {
            let mut stream = UnixStream::connect(path).await.map_err(|err| {
                KeeperError::Unavailable(format!(
                    "Could not connect to the YouTube cookie keeper socket: {err}"
                ))
            })?;
            stream.write_all(cmd.wire()).await.map_err(|err| {
                KeeperError::Unavailable(format!("Failed writing to cookie keeper: {err}"))
            })?;
            stream.flush().await.map_err(|err| {
                KeeperError::Unavailable(format!("Failed flushing cookie keeper request: {err}"))
            })?;
            let _ = stream.shutdown().await;

            let mut limited = BufReader::new(stream.take((MAX_RESPONSE_BYTES + 1) as u64));
            let mut line = String::new();
            limited.read_line(&mut line).await.map_err(|err| {
                KeeperError::Unavailable(format!("Failed reading cookie keeper reply: {err}"))
            })?;
            if line.len() > MAX_RESPONSE_BYTES {
                return Err(KeeperError::Unavailable(
                    "Cookie keeper reply exceeded maximum allowed size.".into(),
                ));
            }
            parse_keeper_reply(&line)
        };

        tokio::time::timeout(cmd.timeout(), io).await.map_err(|_| {
            KeeperError::Unavailable("Timed out waiting for the YouTube cookie keeper.".into())
        })?
    }

    #[cfg(not(unix))]
    async fn ask_socket(
        &self,
        _path: &std::path::Path,
        _cmd: KeeperCommand,
    ) -> Result<String, KeeperError> {
        Err(KeeperError::Unavailable(
            "Unix-socket YouTube cookie keepers are only supported on Unix hosts.".into(),
        ))
    }
}

fn parse_keeper_reply(raw: &str) -> Result<String, KeeperError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(KeeperError::Unavailable(
            "The YouTube cookie keeper closed the connection without replying.".into(),
        ));
    }
    let reply: KeeperReply = serde_json::from_str(trimmed).map_err(|_| {
        KeeperError::Unavailable("The YouTube cookie keeper returned an unreadable reply.".into())
    })?;
    if reply.ok {
        let cookies = reply
            .cookies
            .filter(|c| !c.trim().is_empty())
            .ok_or_else(|| {
                KeeperError::Unavailable("The YouTube cookie keeper returned empty cookies.".into())
            })?;
        return Ok(cookies);
    }
    let msg = reply
        .message
        .filter(|m| !m.trim().is_empty())
        .unwrap_or_else(|| "The YouTube cookie keeper failed.".into());
    match reply.code.as_deref() {
        Some("busy") => Err(KeeperError::Busy(msg)),
        Some("no_profile") => Err(KeeperError::NoProfile(msg)),
        Some("signed_out") => Err(KeeperError::NotSignedIn(msg)),
        _ => Err(KeeperError::Unavailable(msg)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_keeper_replies_without_leaking_cookies_in_debug() {
        let ok = parse_keeper_reply(r#"{"ok":true,"cookies":"SAPISID=secret; LOGIN_INFO=secret"}"#)
            .unwrap();
        assert!(ok.contains("SAPISID=secret"));

        let reply: KeeperReply =
            serde_json::from_str(r#"{"ok":true,"cookies":"SAPISID=supersecret"}"#).unwrap();
        assert!(!format!("{reply:?}").contains("supersecret"));

        assert!(matches!(
            parse_keeper_reply(r#"{"ok":false,"code":"busy","message":"window open"}"#),
            Err(KeeperError::Busy(msg)) if msg == "window open"
        ));
        assert!(matches!(
            parse_keeper_reply(r#"{"ok":false,"code":"no_profile","message":"run login"}"#),
            Err(KeeperError::NoProfile(msg)) if msg == "run login"
        ));
        assert!(matches!(
            parse_keeper_reply(r#"{"ok":false,"code":"signed_out","message":"log in"}"#),
            Err(KeeperError::NotSignedIn(msg)) if msg == "log in"
        ));
        assert!(matches!(
            parse_keeper_reply(r#"{"ok":false,"code":"error","message":"boom"}"#),
            Err(KeeperError::Unavailable(msg)) if msg == "boom"
        ));
    }
}
