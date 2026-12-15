//! JS challenge (`n` / `sig`) solver built on the vendored, SHA-256 pinned
//! yt-dlp EJS scripts (Unlicense) running inside QuickJS-ng via `rquickjs`.
//!
//! Two isolation modes:
//! - [`JscMode::Subprocess`] (default): re-executes the current binary with the
//!   `jsc-worker` argument; JSON in on stdin, JSON out on stdout, hard 20s
//!   timeout, one worker at a time.
//! - [`JscMode::InProcess`]: a dedicated big-stack thread with a fresh QuickJS
//!   runtime per solve (384 MiB heap cap, 15s interrupt deadline).
//!
//! The first solve for a player returns EJS's *preprocessed* player, which is
//! cached per STS key so later solves skip the expensive AST rewrite.

mod worker;

pub use worker::{run_ejs_blocking, run_jsc_worker_stdio, JSC_WORKER_ARG};

use crate::error::YouTubeError;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Semaphore;

/// Vendored yt-dlp/ejs release.
pub const EJS_VERSION: &str = "0.9.0";
/// SHA-256 of `ejs/yt.solver.core.min.js` (must match `ejs/PINS.sha256`).
pub const EJS_CORE_SHA256: &str =
    "0d53402acfb7633a0cef0f7721a4c6afcaf535e69b9929b3735cd91d86b4d304";
/// SHA-256 of `ejs/yt.solver.lib.min.js` (must match `ejs/PINS.sha256`).
pub const EJS_LIB_SHA256: &str = "e6fe4b2737342acc9d89fa5f92d396327f70e4eb440502559dd10698db4eeb92";

pub(crate) const EJS_CORE_JS: &str = include_str!("ejs/yt.solver.core.min.js");
pub(crate) const EJS_LIB_JS: &str = include_str!("ejs/yt.solver.lib.min.js");
const EJS_PINS_FILE: &str = include_str!("ejs/PINS.sha256");

/// QuickJS heap cap per solve.
pub const JSC_MEMORY_LIMIT: usize = 384 * 1024 * 1024;
/// In-engine interrupt deadline per solve.
pub const JSC_DEADLINE: Duration = Duration::from_secs(15);
/// Wall-clock limit for one subprocess solve (spawn + solve + exit).
pub const JSC_SUBPROCESS_TIMEOUT: Duration = Duration::from_secs(20);
/// Largest player JS accepted for solving.
pub const MAX_PLAYER_JS_BYTES: usize = 12 * 1024 * 1024;
const MAX_WORKER_OUTPUT: usize = 48 * 1024 * 1024;
const PREPROCESSED_CACHE_CAP: usize = 4;

/// How (and whether) JS challenges are solved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum JscMode {
    #[default]
    Subprocess,
    InProcess,
    Off,
}

impl JscMode {
    /// Parse `TUBE_JSC` (`subprocess` | `inprocess` | `off`); unknown = `Subprocess`.
    pub fn parse(raw: &str) -> Self {
        match raw
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "")
            .as_str()
        {
            "inprocess" => Self::InProcess,
            "off" | "none" | "disabled" => Self::Off,
            _ => Self::Subprocess,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Subprocess => "subprocess",
            Self::InProcess => "inprocess",
            Self::Off => "off",
        }
    }
}

/// Verify the embedded EJS scripts against the compiled-in pins and the
/// vendored `PINS.sha256` manifest.
pub fn verify_ejs_pins() -> Result<(), YouTubeError> {
    let core = hex::encode(Sha256::digest(EJS_CORE_JS.as_bytes()));
    let lib = hex::encode(Sha256::digest(EJS_LIB_JS.as_bytes()));
    if core != EJS_CORE_SHA256 {
        return Err(YouTubeError::JscFailed(format!(
            "yt.solver.core.min.js digest mismatch: {core}"
        )));
    }
    if lib != EJS_LIB_SHA256 {
        return Err(YouTubeError::JscFailed(format!(
            "yt.solver.lib.min.js digest mismatch: {lib}"
        )));
    }
    let mut manifest = BTreeMap::new();
    for line in EJS_PINS_FILE.lines() {
        let mut parts = line.split_whitespace();
        if let (Some(hash), Some(name)) = (parts.next(), parts.next()) {
            manifest.insert(
                name.trim_start_matches('*').to_string(),
                hash.to_ascii_lowercase(),
            );
        }
    }
    if manifest.get("yt.solver.core.min.js").map(String::as_str) != Some(EJS_CORE_SHA256)
        || manifest.get("yt.solver.lib.min.js").map(String::as_str) != Some(EJS_LIB_SHA256)
    {
        return Err(YouTubeError::JscFailed(
            "PINS.sha256 does not match compiled-in pins".into(),
        ));
    }
    Ok(())
}

/// Challenge kind understood by EJS.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChallengeType {
    N,
    Sig,
}

/// One batch of challenges of a single kind.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChallengeRequest {
    #[serde(rename = "type")]
    pub kind: ChallengeType,
    pub challenges: Vec<String>,
}

/// Exact input object handed to EJS `jsc(...)` (also the worker wire format).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum JscInput {
    Player {
        player: String,
        requests: Vec<ChallengeRequest>,
        #[serde(default)]
        output_preprocessed: bool,
    },
    Preprocessed {
        preprocessed_player: String,
        requests: Vec<ChallengeRequest>,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum JscResponse {
    Result {
        #[serde(default)]
        data: HashMap<String, Value>,
    },
    Error {
        #[serde(default)]
        error: String,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum JscOutput {
    Result {
        #[serde(default)]
        responses: Vec<JscResponse>,
        #[serde(default)]
        preprocessed_player: Option<String>,
    },
    Error {
        #[serde(default)]
        error: String,
    },
}

/// Solved challenges (input → output).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct JscSolution {
    pub n: HashMap<String, String>,
    pub sig: HashMap<String, String>,
}

/// Validate a solver output before it is spliced into a media URL.
fn plausible_solution(kind: ChallengeType, input: &str, output: &str) -> bool {
    if output.is_empty() || output.len() > 512 {
        return false;
    }
    if !output
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'=' | b'.' | b'%'))
    {
        return false;
    }
    match kind {
        // Throttling functions that failed return `enhanced_except_...` or echo input.
        ChallengeType::N => !output.starts_with("enhanced_except") && output != input,
        ChallengeType::Sig => true,
    }
}

/// Parse a raw EJS output document into a solution (+ optional preprocessed player).
pub fn parse_jsc_output(
    raw: &str,
    requested_n: &[String],
    requested_sig: &[String],
) -> Result<(JscSolution, Option<String>), YouTubeError> {
    let output: JscOutput = serde_json::from_str(raw)
        .map_err(|e| YouTubeError::JscFailed(format!("solver output: {e}")))?;
    let (responses, preprocessed) = match output {
        JscOutput::Result {
            responses,
            preprocessed_player,
        } => (responses, preprocessed_player),
        JscOutput::Error { error } => return Err(YouTubeError::JscFailed(error)),
    };
    let mut solution = JscSolution::default();
    let mut errors = Vec::new();
    let kinds: Vec<ChallengeType> = request_kinds(requested_n, requested_sig);
    for (kind, response) in kinds.iter().zip(responses) {
        match response {
            JscResponse::Result { data } => {
                for (input, value) in data {
                    let Some(out) = value.as_str() else {
                        continue;
                    };
                    if !plausible_solution(*kind, &input, out) {
                        errors.push(format!("{kind:?} solution for {input} rejected"));
                        continue;
                    }
                    match kind {
                        ChallengeType::N => solution.n.insert(input, out.to_string()),
                        ChallengeType::Sig => solution.sig.insert(input, out.to_string()),
                    };
                }
            }
            JscResponse::Error { error } => {
                errors.push(format!("{kind:?}: {}", first_line(&error)))
            }
        }
    }
    let missing_n = requested_n.iter().any(|c| !solution.n.contains_key(c));
    let missing_sig = requested_sig.iter().any(|c| !solution.sig.contains_key(c));
    if missing_n || missing_sig {
        return Err(YouTubeError::JscFailed(if errors.is_empty() {
            "solver returned incomplete results".to_string()
        } else {
            errors.join("; ")
        }));
    }
    Ok((solution, preprocessed))
}

fn request_kinds(n: &[String], sig: &[String]) -> Vec<ChallengeType> {
    let mut kinds = Vec::new();
    if !n.is_empty() {
        kinds.push(ChallengeType::N);
    }
    if !sig.is_empty() {
        kinds.push(ChallengeType::Sig);
    }
    kinds
}

fn build_requests(n: &[String], sig: &[String]) -> Vec<ChallengeRequest> {
    let mut requests = Vec::new();
    if !n.is_empty() {
        requests.push(ChallengeRequest {
            kind: ChallengeType::N,
            challenges: n.to_vec(),
        });
    }
    if !sig.is_empty() {
        requests.push(ChallengeRequest {
            kind: ChallengeType::Sig,
            challenges: sig.to_vec(),
        });
    }
    requests
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

/// Run one solve on a dedicated big-stack thread (in-process mode).
pub async fn run_in_process(
    input_json: String,
    deadline: Duration,
) -> Result<String, YouTubeError> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("mchub-jsc".into())
        .stack_size(worker::JSC_THREAD_STACK)
        .spawn(move || {
            let _ = tx.send(run_ejs_blocking(&input_json, deadline));
        })
        .map_err(|e| YouTubeError::JscFailed(format!("spawn solver thread: {e}")))?;
    match tokio::time::timeout(deadline + Duration::from_secs(5), rx).await {
        Ok(Ok(result)) => result,
        Ok(Err(_)) => Err(YouTubeError::JscFailed(
            "solver thread exited without a result".into(),
        )),
        Err(_) => Err(YouTubeError::JscFailed(
            "solver thread exceeded its deadline".into(),
        )),
    }
}

/// Run one solve in an isolated `jsc-worker` child process.
pub async fn run_subprocess(
    exe: &std::path::Path,
    input_json: String,
    timeout: Duration,
) -> Result<String, YouTubeError> {
    let mut child = tokio::process::Command::new(exe)
        .arg(JSC_WORKER_ARG)
        .env_clear()
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| YouTubeError::JscFailed(format!("spawn jsc worker {}: {e}", exe.display())))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| YouTubeError::JscFailed("worker stdin unavailable".into()))?;
    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| YouTubeError::JscFailed("worker stdout unavailable".into()))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| YouTubeError::JscFailed("worker stderr unavailable".into()))?;

    let io = async {
        let write = async {
            let res = stdin.write_all(input_json.as_bytes()).await;
            drop(stdin);
            res
        };
        let read_out = async {
            let mut buf = Vec::new();
            (&mut stdout)
                .take(MAX_WORKER_OUTPUT as u64 + 1)
                .read_to_end(&mut buf)
                .await
                .map(|_| buf)
        };
        let read_err = async {
            let mut buf = Vec::new();
            (&mut stderr)
                .take(64 * 1024)
                .read_to_end(&mut buf)
                .await
                .map(|_| buf)
        };
        let (w, out, err) = tokio::join!(write, read_out, read_err);
        let status = child.wait().await;
        (w, out, err, status)
    };
    let (write_res, out, err, status) = match tokio::time::timeout(timeout, io).await {
        Ok(v) => v,
        Err(_) => {
            // `kill_on_drop` reaps the child when `child` is dropped here.
            return Err(YouTubeError::JscFailed(format!(
                "jsc worker timed out after {}s",
                timeout.as_secs()
            )));
        }
    };
    let out = out.map_err(|e| YouTubeError::JscFailed(format!("read worker stdout: {e}")))?;
    if out.len() > MAX_WORKER_OUTPUT {
        return Err(YouTubeError::JscFailed(
            "jsc worker output too large".into(),
        ));
    }
    let reply: worker::WorkerReply = match serde_json::from_slice(&out) {
        Ok(r) => r,
        Err(parse_err) => {
            let stderr_text = err
                .map(|b| String::from_utf8_lossy(&b).into_owned())
                .unwrap_or_default();
            return Err(YouTubeError::JscFailed(format!(
                "jsc worker produced no reply (status {:?}, write {:?}): {parse_err}; stderr: {}",
                status.ok().and_then(|s| s.code()),
                write_res.err().map(|e| e.kind()),
                first_line(stderr_text.trim())
            )));
        }
    };
    if reply.ok {
        reply
            .output
            .map(|v| v.to_string())
            .ok_or_else(|| YouTubeError::JscFailed("jsc worker reply missing output".into()))
    } else {
        Err(YouTubeError::JscFailed(
            reply
                .error
                .unwrap_or_else(|| "jsc worker failed".to_string()),
        ))
    }
}

/// Challenge solver front-end with the per-STS preprocessed-player cache.
pub struct JscSolver {
    mode: JscMode,
    worker_exe: Option<PathBuf>,
    preprocessed: Mutex<VecDeque<(String, Arc<String>)>>,
    subprocess_gate: Semaphore,
    deadline: Duration,
    subprocess_timeout: Duration,
}

impl std::fmt::Debug for JscSolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JscSolver")
            .field("mode", &self.mode)
            .field("worker_exe", &self.worker_exe)
            .field("cached_players", &self.cached_players())
            .finish()
    }
}

impl JscSolver {
    /// Create a solver; verifies the EJS pins unless the mode is `Off`.
    pub fn new(mode: JscMode) -> Result<Self, YouTubeError> {
        if mode != JscMode::Off {
            verify_ejs_pins()?;
        }
        Ok(Self {
            mode,
            worker_exe: None,
            preprocessed: Mutex::new(VecDeque::new()),
            subprocess_gate: Semaphore::new(1),
            deadline: JSC_DEADLINE,
            subprocess_timeout: JSC_SUBPROCESS_TIMEOUT,
        })
    }

    /// Override the worker executable (defaults to `std::env::current_exe()`).
    pub fn with_worker_exe(mut self, exe: PathBuf) -> Self {
        self.worker_exe = Some(exe);
        self
    }

    /// Override the deadlines (tests / probe).
    pub fn with_deadlines(mut self, deadline: Duration, subprocess_timeout: Duration) -> Self {
        self.deadline = deadline;
        self.subprocess_timeout = subprocess_timeout;
        self
    }

    pub fn mode(&self) -> JscMode {
        self.mode
    }

    pub fn is_enabled(&self) -> bool {
        self.mode != JscMode::Off
    }

    /// Number of preprocessed players cached.
    pub fn cached_players(&self) -> usize {
        self.preprocessed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    fn cached_preprocessed(&self, key: &str) -> Option<Arc<String>> {
        self.preprocessed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.clone())
    }

    fn store_preprocessed(&self, key: &str, value: String) {
        let mut cache = self.preprocessed.lock().unwrap_or_else(|e| e.into_inner());
        cache.retain(|(k, _)| k != key);
        cache.push_back((key.to_string(), Arc::new(value)));
        while cache.len() > PREPROCESSED_CACHE_CAP {
            cache.pop_front();
        }
    }

    /// Drop the cached preprocessed player for `sts_key`.
    pub fn forget(&self, sts_key: &str) {
        self.preprocessed
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(k, _)| k != sts_key);
    }

    async fn run(&self, input: &JscInput) -> Result<String, YouTubeError> {
        let input_json = serde_json::to_string(input)?;
        match self.mode {
            JscMode::Off => Err(YouTubeError::JscFailed(
                "js challenge solving is disabled (TUBE_JSC=off)".into(),
            )),
            JscMode::InProcess => run_in_process(input_json, self.deadline).await,
            JscMode::Subprocess => {
                let exe = match &self.worker_exe {
                    Some(p) => p.clone(),
                    None => std::env::current_exe()
                        .map_err(|e| YouTubeError::JscFailed(format!("current_exe: {e}")))?,
                };
                let _permit = self
                    .subprocess_gate
                    .acquire()
                    .await
                    .map_err(|_| YouTubeError::JscFailed("solver gate closed".into()))?;
                run_subprocess(&exe, input_json, self.subprocess_timeout).await
            }
        }
    }

    /// Solve `n` and `sig` challenges for a player.
    ///
    /// `sts_key` identifies the player build (e.g. `"{sts}:{player_id}:{variant}"`)
    /// and keys the preprocessed-player cache.
    pub async fn solve(
        &self,
        sts_key: &str,
        player_js: &str,
        n: &[String],
        sig: &[String],
    ) -> Result<JscSolution, YouTubeError> {
        if !self.is_enabled() {
            return Err(YouTubeError::JscFailed(
                "js challenge solving is disabled (TUBE_JSC=off)".into(),
            ));
        }
        let n: Vec<String> = dedup(n);
        let sig: Vec<String> = dedup(sig);
        if n.is_empty() && sig.is_empty() {
            return Ok(JscSolution::default());
        }
        let requests = build_requests(&n, &sig);

        if let Some(pre) = self.cached_preprocessed(sts_key) {
            let input = JscInput::Preprocessed {
                preprocessed_player: pre.as_str().to_string(),
                requests: requests.clone(),
            };
            match self
                .run(&input)
                .await
                .and_then(|raw| parse_jsc_output(&raw, &n, &sig))
            {
                Ok((solution, _)) => return Ok(solution),
                Err(err) => {
                    tracing::warn!(error = %err, sts_key, "preprocessed player solve failed; retrying from source");
                    self.forget(sts_key);
                }
            }
        }

        if player_js.len() > MAX_PLAYER_JS_BYTES {
            return Err(YouTubeError::JscFailed(
                "player js exceeds size limit".into(),
            ));
        }
        let input = JscInput::Player {
            player: player_js.to_string(),
            requests,
            output_preprocessed: true,
        };
        let raw = self.run(&input).await?;
        let (solution, preprocessed) = parse_jsc_output(&raw, &n, &sig)?;
        if let Some(pre) = preprocessed.filter(|p| !p.is_empty() && p.len() <= MAX_PLAYER_JS_BYTES)
        {
            self.store_preprocessed(sts_key, pre);
        }
        Ok(solution)
    }
}

fn dedup(items: &[String]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if !item.is_empty() && !out.contains(item) {
            out.push(item.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pins_verify() {
        verify_ejs_pins().expect("embedded EJS scripts match pins");
    }

    #[test]
    fn mode_parse() {
        assert_eq!(JscMode::parse("inprocess"), JscMode::InProcess);
        assert_eq!(JscMode::parse("in-process"), JscMode::InProcess);
        assert_eq!(JscMode::parse("OFF"), JscMode::Off);
        assert_eq!(JscMode::parse("subprocess"), JscMode::Subprocess);
        assert_eq!(JscMode::parse("weird"), JscMode::Subprocess);
    }

    #[test]
    fn input_wire_format_matches_ejs() {
        let input = JscInput::Player {
            player: "P".into(),
            requests: build_requests(&["abc".into()], &[]),
            output_preprocessed: true,
        };
        let v: Value = serde_json::to_value(&input).unwrap();
        assert_eq!(v["type"], "player");
        assert_eq!(v["requests"][0]["type"], "n");
        assert_eq!(v["requests"][0]["challenges"][0], "abc");
        assert_eq!(v["output_preprocessed"], true);
        let pre = JscInput::Preprocessed {
            preprocessed_player: "X".into(),
            requests: vec![],
        };
        assert_eq!(serde_json::to_value(&pre).unwrap()["type"], "preprocessed");
    }

    #[test]
    fn output_parsing_validates_solutions() {
        let n = vec!["nIn1".to_string()];
        let sig = vec!["SIGIN".to_string()];
        let raw = r#"{"type":"result","preprocessed_player":"PRE",
            "responses":[{"type":"result","data":{"nIn1":"nOut1"}},{"type":"result","data":{"SIGIN":"SIGOUT"}}]}"#;
        let (sol, pre) = parse_jsc_output(raw, &n, &sig).unwrap();
        assert_eq!(sol.n["nIn1"], "nOut1");
        assert_eq!(sol.sig["SIGIN"], "SIGOUT");
        assert_eq!(pre.as_deref(), Some("PRE"));

        let bad = r#"{"type":"result","responses":[{"type":"result","data":{"nIn1":"enhanced_except_abc"}}]}"#;
        assert!(parse_jsc_output(bad, &n, &[]).is_err());
        let echo = r#"{"type":"result","responses":[{"type":"result","data":{"nIn1":"nIn1"}}]}"#;
        assert!(parse_jsc_output(echo, &n, &[]).is_err());
        let err = r#"{"type":"result","responses":[{"type":"error","error":"Failed to extract n function"}]}"#;
        let e = parse_jsc_output(err, &n, &[]).unwrap_err();
        assert!(e.to_string().contains("Failed to extract n function"));
        let inject = r#"{"type":"result","responses":[{"type":"result","data":{"nIn1":"a&b=c"}}]}"#;
        assert!(parse_jsc_output(inject, &n, &[]).is_err());
    }

    #[tokio::test]
    async fn off_mode_refuses() {
        let solver = JscSolver::new(JscMode::Off).unwrap();
        let err = solver.solve("k", "", &["a".into()], &[]).await.unwrap_err();
        assert!(matches!(err, YouTubeError::JscFailed(_)));
        assert!(solver.solve("k", "", &[], &[]).await.is_err());
    }

    #[tokio::test]
    async fn in_process_rejects_unrecognised_player_cleanly() {
        let solver = JscSolver::new(JscMode::InProcess).unwrap();
        let err = solver
            .solve(
                "20000:deadbeef:main",
                "var x = 1;",
                &["abcdefgh".into()],
                &[],
            )
            .await
            .unwrap_err();
        assert!(matches!(err, YouTubeError::JscFailed(_)), "{err:?}");
        assert_eq!(solver.cached_players(), 0);
    }

    #[tokio::test]
    async fn subprocess_reports_missing_worker() {
        let solver = JscSolver::new(JscMode::Subprocess)
            .unwrap()
            .with_worker_exe(PathBuf::from("/nonexistent/mchub-jsc-worker"));
        let err = solver
            .solve("k", "var x=1;", &["abc".into()], &[])
            .await
            .unwrap_err();
        assert!(err.to_string().contains("spawn jsc worker"), "{err}");
    }
}
