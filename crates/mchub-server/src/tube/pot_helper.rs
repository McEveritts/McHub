//! Starts and looks after the PO-token helper that ships in the Linux release archives.
//!
//! The helper (`pot-provider/` next to the server binary, built from `helpers/pot-provider`) is a
//! Node.js program that runs attestation code downloaded from Google. It therefore gets nothing it
//! doesn't need: an empty environment, no file access outside its own folder, no writing, no child
//! processes and no native add-ons. The JIT stays off because McHub's systemd unit sets
//! `MemoryDenyWriteExecute`, which children inherit and a JIT can't start under.

use crate::config::Config;
use crate::state::AppState;
use std::ffi::OsString;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::watch;

/// Folder next to the server binary that holds the helper.
pub const HELPER_DIR: &str = "pot-provider";
const HELPER_ENTRY: &str = "run.cjs";
/// Upstream's usual port. Another free port is used when this one is taken.
const PREFERRED_PORT: u16 = 4416;
const MAX_HEAP_MB: u32 = 256;
const MAX_LOG_LINE: u64 = 2_000;

const NODE_PROBE: &str = "const f=process.allowedNodeEnvironmentFlags;\
     [process.versions.node,f.has('--permission'),f.has('--allow-net')].join(' ')";
const NODE_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// How [`supervise`] paces itself.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How long a new helper may take to answer.
    pub start_limit: Duration,
    pub start_poll: Duration,
    /// How often a running helper is checked, and how many misses in a row mean it hangs.
    pub check_every: Duration,
    pub max_misses: u32,
    /// Wait before restarting. Doubles up to `max_backoff` while it keeps failing early.
    pub min_backoff: Duration,
    pub max_backoff: Duration,
    /// Running this long counts as having worked, which resets the backoff.
    pub settled_after: Duration,
    /// How long the helper gets to exit by itself on shutdown.
    pub stop_grace: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            start_limit: Duration::from_secs(30),
            start_poll: Duration::from_millis(250),
            check_every: Duration::from_secs(60),
            max_misses: 3,
            min_backoff: Duration::from_secs(5),
            max_backoff: Duration::from_secs(10 * 60),
            settled_after: Duration::from_secs(10 * 60),
            stop_grace: Duration::from_secs(3),
        }
    }
}

/// Everything needed to start the helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PotHelper {
    node: PathBuf,
    dir: PathBuf,
    port: u16,
    /// Newer Node versions also deny network access unless it is granted.
    needs_allow_net: bool,
    dns_order: Option<&'static str>,
}

/// Whether this server can run its own helper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PotHelperStatus {
    /// Not wanted (YouTube off, demo mode, own provider configured) or not part of this install.
    NotUsed,
    /// The helper is installed but can't run; the text tells the admin what is missing.
    Blocked(String),
    Ready(PotHelper),
}

/// False when YouTube is off, in demo mode, or when the admin chose a provider (or none).
fn wanted(config: &Config) -> bool {
    config.tube.enabled && !config.demo_mode && config.tube.pot_helper
}

impl PotHelperStatus {
    pub fn detect(config: &Config) -> Self {
        if !wanted(config) {
            return Self::NotUsed;
        }
        let Some(dir) = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|p| p.join(HELPER_DIR)))
        else {
            return Self::NotUsed;
        };
        Self::detect_in(&dir, &node_candidates(), &config.tube.egress_family)
    }

    fn detect_in(dir: &Path, nodes: &[PathBuf], egress_family: &str) -> Self {
        if !dir.join(HELPER_ENTRY).is_file() {
            return Self::NotUsed;
        }
        let mut too_old: Option<String> = None;
        for node in nodes.iter().filter(|n| n.is_file()) {
            let Some(found) = probe_node(node) else {
                continue;
            };
            if !found.has_permission_model {
                too_old.get_or_insert(found.version);
                continue;
            }
            return Self::Ready(PotHelper {
                node: node.clone(),
                dir: dir.to_path_buf(),
                port: pick_port(),
                needs_allow_net: found.has_allow_net,
                dns_order: match egress_family {
                    "ipv4" => Some("ipv4first"),
                    "ipv6" => Some("ipv6first"),
                    _ => None,
                },
            });
        }
        Self::Blocked(match too_old {
            Some(version) => format!("Needs Node.js 22.13 or newer (found {version})"),
            None => "Needs Node.js 22.13 or newer".to_string(),
        })
    }

    pub fn ready(&self) -> Option<&PotHelper> {
        match self {
            Self::Ready(helper) => Some(helper),
            _ => None,
        }
    }

    /// Why an installed helper isn't running.
    pub fn blocked_reason(&self) -> Option<&str> {
        match self {
            Self::Blocked(reason) => Some(reason),
            _ => None,
        }
    }
}

impl PotHelper {
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn args(&self) -> Vec<OsString> {
        let mut allow_read = OsString::from("--allow-fs-read=");
        allow_read.push(&self.dir);
        let mut args: Vec<OsString> = vec![
            "--permission".into(),
            allow_read,
            "--jitless".into(),
            format!("--max-old-space-size={MAX_HEAP_MB}").into(),
        ];
        if self.needs_allow_net {
            args.push("--allow-net".into());
        }
        if let Some(order) = self.dns_order {
            args.push(format!("--dns-result-order={order}").into());
        }
        args.push(self.dir.join(HELPER_ENTRY).into());
        args.extend(["--host", "127.0.0.1", "--port"].map(OsString::from));
        args.push(self.port.to_string().into());
        args
    }

    fn spawn(&self) -> std::io::Result<Child> {
        Command::new(&self.node)
            .args(self.args())
            .env_clear()
            .current_dir(&self.dir)
            // The helper exits when this pipe closes, so it can't outlive McHub.
            .stdin(Stdio::piped())
            // It prints the tokens it makes.
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
    }
}

struct NodeInfo {
    version: String,
    has_permission_model: bool,
    has_allow_net: bool,
}

fn parse_node_probe(out: &str) -> Option<NodeInfo> {
    let mut parts = out.split_whitespace();
    let version = parts.next()?.to_string();
    if !version.starts_with(|c: char| c.is_ascii_digit()) || version.len() > 40 {
        return None;
    }
    Some(NodeInfo {
        version,
        has_permission_model: parts.next()? == "true",
        has_allow_net: parts.next()? == "true",
    })
}

/// Asks one `node` binary for its version and permission flags.
fn probe_node(node: &Path) -> Option<NodeInfo> {
    let mut child = std::process::Command::new(node)
        .args(["--jitless", "-p", NODE_PROBE])
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = Instant::now() + NODE_PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let mut out = String::new();
    let stdout = child.stdout.take()?;
    std::io::Read::read_to_string(&mut std::io::Read::take(stdout, 256), &mut out).ok()?;
    parse_node_probe(&out)
}

fn node_candidates() -> Vec<PathBuf> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let mut dirs: Vec<PathBuf> = std::env::split_paths(&path)
        .filter(|d| d.is_absolute())
        .collect();
    dirs.extend(["/usr/local/bin", "/usr/bin"].map(PathBuf::from));
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut found = Vec::new();
    for dir in dirs {
        for name in ["node", "nodejs"] {
            let candidate = dir.join(name);
            // Several names often lead to one binary; ask each binary only once.
            if let Ok(real) = std::fs::canonicalize(&candidate) {
                if !seen.contains(&real) {
                    seen.push(real);
                    found.push(candidate);
                }
            }
        }
    }
    found
}

fn pick_port() -> u16 {
    let free = |port| {
        std::net::TcpListener::bind(("127.0.0.1", port))
            .and_then(|l| l.local_addr())
            .map(|a| a.port())
    };
    free(PREFERRED_PORT)
        .or_else(|_| free(0))
        .unwrap_or(PREFERRED_PORT)
}

/// Keeps the helper running until shutdown. Returns at once when there is none to run.
pub async fn run_pot_helper(state: Arc<AppState>, shutdown: watch::Receiver<bool>) {
    let helper = match &state.tube.pot_helper {
        PotHelperStatus::Ready(helper) => helper.clone(),
        PotHelperStatus::Blocked(reason) => {
            tracing::info!(reason = %reason, "The built-in PO-token helper is not running");
            return;
        }
        PotHelperStatus::NotUsed => return,
    };
    let engine = state.tube.engine.clone();
    let healthy = move || {
        let engine = engine.clone();
        async move { engine.pot_health().await == Some(true) }
    };
    supervise(helper, healthy, shutdown, Timing::default()).await;
}

enum Ended {
    Shutdown,
    Exited(String),
    NoAnswer(&'static str),
}

async fn supervise<F, Fut>(
    helper: PotHelper,
    healthy: F,
    mut shutdown: watch::Receiver<bool>,
    timing: Timing,
) where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
{
    let mut backoff = timing.min_backoff;
    while !*shutdown.borrow() {
        let started = Instant::now();
        let reason = match helper.spawn() {
            Err(err) => format!("could not start {}: {err}", helper.node.display()),
            Ok(mut child) => {
                let stdin = child.stdin.take();
                let last_error = Arc::new(Mutex::new(None));
                let log = child
                    .stderr
                    .take()
                    .map(|pipe| tokio::spawn(forward_stderr(pipe, last_error.clone())));
                let ended = watch_child(&mut child, &healthy, &mut shutdown, timing).await;
                // Closing stdin asks the helper to exit; killing it is the fallback.
                drop(stdin);
                if tokio::time::timeout(timing.stop_grace, child.wait())
                    .await
                    .is_err()
                {
                    let _ = child.kill().await;
                }
                if let Some(log) = log {
                    let _ = tokio::time::timeout(Duration::from_secs(1), log).await;
                }
                let reason = match ended {
                    Ended::Shutdown => return,
                    Ended::Exited(status) => status,
                    Ended::NoAnswer(what) => what.to_string(),
                };
                let detail = last_error.lock().unwrap_or_else(|e| e.into_inner()).take();
                match detail {
                    Some(detail) => format!("{reason}: {detail}"),
                    None => reason,
                }
            }
        };
        if started.elapsed() >= timing.settled_after {
            backoff = timing.min_backoff;
        }
        tracing::warn!(
            reason = %reason,
            retry_in_secs = backoff.as_secs(),
            "The PO-token helper stopped; YouTube playback carries on without it"
        );
        tokio::select! {
            _ = tokio::time::sleep(backoff) => {}
            _ = shutdown.changed() => return,
        }
        backoff = (backoff * 2).min(timing.max_backoff);
    }
}

/// Waits until the helper exits, hangs or McHub shuts down.
async fn watch_child<F, Fut>(
    child: &mut Child,
    healthy: &F,
    shutdown: &mut watch::Receiver<bool>,
    timing: Timing,
) -> Ended
where
    F: Fn() -> Fut,
    Fut: Future<Output = bool>,
{
    let checks = async {
        let deadline = Instant::now() + timing.start_limit;
        while !healthy().await {
            if Instant::now() >= deadline {
                return "it did not answer after starting";
            }
            tokio::time::sleep(timing.start_poll).await;
        }
        tracing::info!("The PO-token helper is running");
        let mut misses = 0;
        loop {
            tokio::time::sleep(timing.check_every).await;
            misses = if healthy().await { 0 } else { misses + 1 };
            if misses >= timing.max_misses {
                return "it stopped answering";
            }
        }
    };
    tokio::select! {
        _ = shutdown.changed() => Ended::Shutdown,
        status = child.wait() => Ended::Exited(match status {
            Ok(status) => format!("it ended with {status}"),
            Err(err) => format!("waiting for it failed: {err}"),
        }),
        what = checks => Ended::NoAnswer(what),
    }
}

/// Sends the helper's error output to the debug log and remembers the last line that looks like the
/// cause, for the warning when it stops.
async fn forward_stderr(pipe: impl AsyncRead + Unpin, last_error: Arc<Mutex<Option<String>>>) {
    let mut reader = BufReader::new(pipe);
    loop {
        let mut raw = Vec::new();
        match (&mut reader)
            .take(MAX_LOG_LINE)
            .read_until(b'\n', &mut raw)
            .await
        {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let line = String::from_utf8_lossy(&raw);
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        tracing::debug!(line = %line, "PO-token helper");
        if ["Error", "Could not", "FATAL", "bad option"]
            .iter()
            .any(|mark| line.contains(mark))
        {
            let short: String = line.chars().take(200).collect();
            *last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(short);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures/pot_helper")
            .join(name)
    }

    fn helper_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(HELPER_ENTRY), "").unwrap();
        dir
    }

    fn fake_helper(dir: &Path) -> PotHelper {
        let status = PotHelperStatus::detect_in(dir, &[fixture("fake-node-24")], "ipv4");
        status.ready().expect("fake Node is usable").clone()
    }

    fn fast() -> Timing {
        Timing {
            start_limit: Duration::from_millis(300),
            start_poll: Duration::from_millis(10),
            check_every: Duration::from_millis(20),
            max_misses: 3,
            min_backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(40),
            settled_after: Duration::from_secs(60),
            stop_grace: Duration::from_millis(500),
        }
    }

    async fn wait_for(what: &str, check: impl Fn() -> bool) {
        for _ in 0..500 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for {what}");
    }

    fn runs(dir: &Path) -> usize {
        std::fs::read_to_string(dir.join("runs.txt"))
            .map(|s| s.lines().count())
            .unwrap_or(0)
    }

    #[test]
    fn detection_reports_what_is_missing() {
        let empty = tempfile::tempdir().unwrap();
        let node = fixture("fake-node-24");
        assert_eq!(
            PotHelperStatus::detect_in(empty.path(), std::slice::from_ref(&node), "ipv4"),
            PotHelperStatus::NotUsed,
            "an install without the helper has nothing to report"
        );

        let dir = helper_dir();
        let missing = PotHelperStatus::detect_in(dir.path(), &[], "ipv4");
        assert_eq!(
            missing.blocked_reason(),
            Some("Needs Node.js 22.13 or newer")
        );
        let old = fixture("fake-node-20");
        let too_old = PotHelperStatus::detect_in(dir.path(), std::slice::from_ref(&old), "ipv4");
        assert_eq!(
            too_old.blocked_reason(),
            Some("Needs Node.js 22.13 or newer (found 20.20.2)")
        );
        let second = PotHelperStatus::detect_in(dir.path(), &[old, node.clone()], "ipv4");
        assert_eq!(second.ready().map(|h| h.node.clone()), Some(node));
    }

    #[test]
    fn choosing_a_provider_or_turning_youtube_off_disables_the_helper() {
        let data = tempfile::tempdir().unwrap();
        let mut config = Config::default_for_tests(
            "127.0.0.1:0".parse().unwrap(),
            data.path().to_path_buf(),
            data.path().to_path_buf(),
        );
        config.demo_mode = false;
        config.tube.enabled = true;
        assert!(wanted(&config), "on by default");
        for change in [
            (|c: &mut Config| c.tube.pot_helper = false) as fn(&mut Config),
            |c| c.tube.enabled = false,
            |c| c.demo_mode = true,
        ] {
            let mut changed = config.clone();
            change(&mut changed);
            assert!(!wanted(&changed));
        }
    }

    #[test]
    fn node_probe_output_is_parsed_strictly() {
        let new = parse_node_probe("26.15.1 true true\n").unwrap();
        assert!(new.has_permission_model && new.has_allow_net);
        let lts = parse_node_probe("22.13.0 true false\n").unwrap();
        assert!(lts.has_permission_model && !lts.has_allow_net);
        for bad in ["", "24.0.0", "hello true true", "24.0.0 true"] {
            assert!(parse_node_probe(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn helper_starts_locked_down() {
        let dir = helper_dir();
        let mut helper = fake_helper(dir.path());
        let args = |h: &PotHelper| -> Vec<String> {
            h.args()
                .into_iter()
                .map(|a| a.into_string().unwrap())
                .collect()
        };
        let locked = args(&helper);
        let entry = dir.path().join(HELPER_ENTRY).display().to_string();
        let at = locked.iter().position(|a| *a == entry).unwrap();
        let node_flags = &locked[..at];
        assert!(node_flags.contains(&"--permission".to_string()));
        assert!(node_flags.contains(&"--jitless".to_string()));
        assert!(node_flags.contains(&format!("--allow-fs-read={}", dir.path().display())));
        assert!(!node_flags.iter().any(|a| a.starts_with("--allow-fs-write")
            || a == "--allow-child-process"
            || a == "--allow-addons"
            || a == "--allow-net"));
        assert_eq!(locked[at + 1..at + 3], ["--host", "127.0.0.1"]);

        helper.needs_allow_net = true;
        assert!(args(&helper).contains(&"--allow-net".to_string()));
    }

    #[tokio::test]
    async fn helper_gets_no_environment_and_stops_with_mchub() {
        let dir = helper_dir();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            fake_helper(dir.path()),
            || async { true },
            rx,
            fast(),
        ));
        wait_for("the helper to start", || runs(dir.path()) == 1).await;
        // CARGO_MANIFEST_DIR and HOME are set for the test process; a shell adds PWD and the like.
        let env = std::fs::read_to_string(dir.path().join("env.txt")).unwrap();
        assert!(!env.contains("CARGO") && !env.contains("HOME="), "{env}");

        tx.send(true).unwrap();
        task.await.unwrap();
        assert!(dir.path().join("stopped.txt").exists());
        assert_eq!(runs(dir.path()), 1);
    }

    #[tokio::test]
    async fn crashing_helper_is_started_again() {
        let dir = helper_dir();
        std::fs::write(dir.path().join("crash"), "").unwrap();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            fake_helper(dir.path()),
            || async { false },
            rx,
            fast(),
        ));
        wait_for("two restarts", || runs(dir.path()) >= 3).await;
        std::fs::remove_file(dir.path().join("crash")).unwrap();
        tx.send(true).unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn helper_that_stops_answering_is_replaced() {
        let dir = helper_dir();
        std::fs::write(dir.path().join("ignore-stdin"), "").unwrap();
        let answering = Arc::new(AtomicBool::new(true));
        let probe = answering.clone();
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            fake_helper(dir.path()),
            move || {
                let ok = probe.load(Ordering::SeqCst);
                async move { ok }
            },
            rx,
            fast(),
        ));
        wait_for("the first start", || runs(dir.path()) == 1).await;
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(runs(dir.path()), 1, "a healthy helper is left alone");
        answering.store(false, Ordering::SeqCst);
        wait_for("a replacement", || runs(dir.path()) >= 2).await;
        tx.send(true).unwrap();
        task.await.unwrap();
    }

    #[tokio::test]
    async fn last_error_line_explains_a_crash() {
        let log = b"warming up\nTypeError: broken\n    at main.cjs:1\nNode.js v24.0.0\n";
        let last = Arc::new(Mutex::new(None));
        forward_stderr(&log[..], last.clone()).await;
        assert_eq!(last.lock().unwrap().as_deref(), Some("TypeError: broken"));
    }

    /// Runs the packed helper with the real Node.js. CI sets `MCHUB_TEST_POT_HELPER_DIR` to the
    /// output of `scripts/build_pot_helper.sh`.
    #[tokio::test]
    async fn packed_helper_answers_and_stops() {
        let Some(dir) = std::env::var_os("MCHUB_TEST_POT_HELPER_DIR").map(PathBuf::from) else {
            eprintln!("skipped: MCHUB_TEST_POT_HELPER_DIR is not set");
            return;
        };
        let status = PotHelperStatus::detect_in(&dir, &node_candidates(), "ipv4");
        let helper = status
            .ready()
            .unwrap_or_else(|| panic!("{status:?}"))
            .clone();
        let url = helper.url();
        let engine = mchub_youtube::YouTubeEngine::new(mchub_youtube::YouTubeEngineConfig {
            pot_provider_url: Some(url),
            ..Default::default()
        })
        .unwrap();
        let up = Arc::new(AtomicBool::new(false));
        let (seen, probe) = (up.clone(), engine.clone());
        let (tx, rx) = watch::channel(false);
        let task = tokio::spawn(supervise(
            helper,
            move || {
                let (seen, engine) = (seen.clone(), probe.clone());
                async move {
                    let ok = engine.pot_health().await == Some(true);
                    seen.store(ok, Ordering::SeqCst);
                    ok
                }
            },
            rx,
            Timing::default(),
        ));
        wait_for("the packed helper to answer", || up.load(Ordering::SeqCst)).await;
        tx.send(true).unwrap();
        task.await.unwrap();
        assert_eq!(engine.pot_health().await, Some(false), "it is gone");
    }
}
