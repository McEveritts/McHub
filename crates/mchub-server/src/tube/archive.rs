//! "Save to Jellyfin" archival: `tube_archive_jobs` CRUD plus a background runner that either
//! simulates completion (demo mode), invokes `TUBE_ARCHIVE_HOOK_CMD` as an argv list (never via
//! a shell) with a scrubbed environment, or delegates to a pluggable native downloader. Every
//! reported output path must stay inside `TUBE_ARCHIVE_DIR`.

use super::{clean_text, now_iso};
use crate::config::TubeConfig;
use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use futures::future::BoxFuture;
use mchub_models::{TubeArchiveJob, TubeArchiveRequest, TubeArchiveStatus};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

pub const TUBE_ARCHIVE_MAX_ACTIVE_PER_USER: usize = 3;
pub const TUBE_ARCHIVE_MAX_GLOBAL_CONCURRENT: usize = 2;
pub const TUBE_ARCHIVE_DAILY_QUOTA: usize = 20;
pub const TUBE_ARCHIVE_LIST_LIMIT: usize = 100;
pub const TUBE_ARCHIVE_HOOK_TIMEOUT: Duration = Duration::from_secs(2 * 3_600);
pub const TUBE_ARCHIVE_DEMO_DELAY: Duration = Duration::from_millis(1_500);
const OUTPUT_TAIL_BYTES: usize = 8 * 1024;
const MAX_DETAIL_CHARS: usize = 500;
/// Kept well below Linux/macOS `NAME_MAX` (255 bytes) so appending ` [videoId].mp4.part`
/// never trips `ENAMETOOLONG` even for multi-byte CJK / emoji titles.
const MAX_COMPONENT_BYTES: usize = 180;
const DEMO_ARCHIVE_ROOT: &str = "/media/youtube";
/// Environment variables forwarded to the hook process (everything else is scrubbed).
const HOOK_ENV_PASSTHROUGH: [&str; 5] = ["PATH", "HOME", "LANG", "LC_ALL", "TMPDIR"];

/// Native downloader seam (wired to `mchub_youtube` by the routes layer). Returns the final
/// file path, which must live inside `target_dir`.
pub trait TubeArchiveDownloader: Send + Sync {
    fn download<'a>(
        &'a self,
        job: &'a TubeArchiveJob,
        target_dir: &'a Path,
        audio_only: bool,
    ) -> BoxFuture<'a, Result<PathBuf, String>>;
}

/// Callback invoked after every persisted status transition (e.g. to push a WS refresh).
pub type ArchiveUpdateFn = Arc<dyn Fn(&TubeArchiveJob) + Send + Sync>;

#[derive(Clone)]
pub struct ArchiveRunOptions {
    pub demo_mode: bool,
    pub archive_dir: Option<PathBuf>,
    pub hook_cmd: Option<String>,
    pub audio_only: bool,
    pub hook_timeout: Duration,
    pub demo_delay: Duration,
    pub downloader: Option<Arc<dyn TubeArchiveDownloader>>,
    pub on_update: Option<ArchiveUpdateFn>,
    /// Optional server-wide concurrency cap shared across all archive jobs.
    pub concurrency_limit: Option<Arc<tokio::sync::Semaphore>>,
}

impl ArchiveRunOptions {
    pub fn from_config(cfg: &TubeConfig, demo_mode: bool, audio_only: bool) -> Self {
        Self {
            demo_mode,
            archive_dir: cfg.archive_dir.clone(),
            hook_cmd: cfg.archive_hook_cmd.clone(),
            audio_only,
            hook_timeout: TUBE_ARCHIVE_HOOK_TIMEOUT,
            demo_delay: TUBE_ARCHIVE_DEMO_DELAY,
            downloader: None,
            on_update: None,
            concurrency_limit: None,
        }
    }

    pub fn with_downloader(mut self, downloader: Arc<dyn TubeArchiveDownloader>) -> Self {
        self.downloader = Some(downloader);
        self
    }

    pub fn with_on_update(mut self, on_update: ArchiveUpdateFn) -> Self {
        self.on_update = Some(on_update);
        self
    }

    pub fn with_concurrency_limit(mut self, limit: Arc<tokio::sync::Semaphore>) -> Self {
        self.concurrency_limit = Some(limit);
        self
    }

    /// Whether a real (non-demo) archive can run at all with this configuration.
    pub fn is_configured(&self) -> bool {
        self.demo_mode
            || self.hook_cmd.is_some()
            || (self.downloader.is_some() && self.archive_dir.is_some())
    }
}

#[derive(Clone)]
pub struct TubeArchiveStore {
    db: Db,
}

impl TubeArchiveStore {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    pub fn create_job(&self, user_id: &str, req: &TubeArchiveRequest) -> ApiResult<TubeArchiveJob> {
        let video_id = req.video_id.trim();
        if !mchub_models::is_valid_yt_video_id(video_id) {
            return Err(ApiError::BadRequest("Invalid YouTube video id".into()));
        }
        let title = req
            .title
            .as_deref()
            .map(|t| clean_text(t, 300))
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| video_id.to_string());
        let channel_name = req
            .channel_name
            .as_deref()
            .map(|c| clean_text(c, 200))
            .unwrap_or_default();

        let mut conn = self.db.conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let (active, duplicate): (i64, i64) = tx.query_row(
            "SELECT COUNT(*), COALESCE(SUM(video_id = ?2), 0) FROM tube_archive_jobs
             WHERE user_id = ?1 AND status IN ('queued', 'running')",
            params![user_id, video_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if duplicate > 0 {
            return Err(ApiError::Conflict(
                "This video is already being archived".into(),
            ));
        }
        if usize::try_from(active).unwrap_or(usize::MAX) >= TUBE_ARCHIVE_MAX_ACTIVE_PER_USER {
            return Err(ApiError::TooManyRequests(format!(
                "At most {TUBE_ARCHIVE_MAX_ACTIVE_PER_USER} archive jobs may run at once"
            )));
        }
        let cutoff = (chrono::Utc::now() - chrono::Duration::hours(24))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        let daily: i64 = tx.query_row(
            "SELECT COUNT(*) FROM tube_archive_jobs WHERE user_id = ?1 AND created_at >= ?2",
            params![user_id, cutoff],
            |r| r.get(0),
        )?;
        if usize::try_from(daily).unwrap_or(usize::MAX) >= TUBE_ARCHIVE_DAILY_QUOTA {
            return Err(ApiError::TooManyRequests(format!(
                "Daily archive quota reached ({TUBE_ARCHIVE_DAILY_QUOTA} jobs per 24 hours)"
            )));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_iso();
        tx.execute(
            "INSERT INTO tube_archive_jobs (
                 id, user_id, video_id, title, channel_name, status, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, 'queued', ?6, ?6)",
            params![id, user_id, video_id, title, channel_name, now],
        )?;
        tx.commit()?;
        Ok(TubeArchiveJob {
            id,
            user_id: user_id.to_string(),
            video_id: video_id.to_string(),
            title,
            channel_name,
            status: TubeArchiveStatus::Queued,
            detail: None,
            output_path: None,
            created_at: now.clone(),
            updated_at: now,
        })
    }

    pub fn list_jobs(&self, user_id: &str) -> ApiResult<Vec<TubeArchiveJob>> {
        let conn = self.db.conn()?;
        let mut stmt = conn.prepare_cached(&format!(
            "{JOB_SELECT} WHERE user_id = ?1 ORDER BY created_at DESC, id DESC LIMIT ?2"
        ))?;
        let rows = stmt.query_map(
            params![
                user_id,
                i64::try_from(TUBE_ARCHIVE_LIST_LIMIT).unwrap_or(100)
            ],
            map_job,
        )?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub fn get_job(&self, user_id: &str, job_id: &str) -> ApiResult<Option<TubeArchiveJob>> {
        let conn = self.db.conn()?;
        Ok(conn
            .query_row(
                &format!("{JOB_SELECT} WHERE user_id = ?1 AND id = ?2"),
                params![user_id, job_id],
                map_job,
            )
            .optional()?)
    }

    /// Persists a status transition and returns the updated job (`None` if it vanished).
    pub fn update_job_status(
        &self,
        job_id: &str,
        status: TubeArchiveStatus,
        detail: Option<&str>,
        output_path: Option<&str>,
    ) -> ApiResult<Option<TubeArchiveJob>> {
        let status = if status == TubeArchiveStatus::Unknown {
            TubeArchiveStatus::Failed
        } else {
            status
        };
        let conn = self.db.conn()?;
        let changed = conn.execute(
            "UPDATE tube_archive_jobs SET status = ?2, detail = ?3,
                 output_path = COALESCE(?4, output_path), updated_at = ?5
             WHERE id = ?1",
            params![
                job_id,
                status.as_str(),
                detail.map(|d| clean_text(d, MAX_DETAIL_CHARS)),
                output_path,
                now_iso()
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        Ok(conn
            .query_row(
                &format!("{JOB_SELECT} WHERE id = ?1"),
                params![job_id],
                map_job,
            )
            .optional()?)
    }

    /// Marks queued/running jobs left behind by a restart as failed. Call once at startup.
    pub fn fail_interrupted_jobs(&self) -> ApiResult<usize> {
        let conn = self.db.conn()?;
        Ok(conn.execute(
            "UPDATE tube_archive_jobs
             SET status = 'failed', detail = 'Interrupted by server restart', updated_at = ?1
             WHERE status IN ('queued', 'running')",
            params![now_iso()],
        )?)
    }
}

const JOB_SELECT: &str = "SELECT id, user_id, video_id, title, channel_name, status, detail,
    output_path, created_at, updated_at FROM tube_archive_jobs";

fn map_job(r: &rusqlite::Row<'_>) -> rusqlite::Result<TubeArchiveJob> {
    Ok(TubeArchiveJob {
        id: r.get(0)?,
        user_id: r.get(1)?,
        video_id: r.get(2)?,
        title: r.get(3)?,
        channel_name: r.get(4)?,
        status: TubeArchiveStatus::parse(&r.get::<_, String>(5)?),
        detail: r.get(6)?,
        output_path: r.get(7)?,
        created_at: r.get(8)?,
        updated_at: r.get(9)?,
    })
}

/// Makes a single safe path component (no separators, reserved characters, dot-only names,
/// or UTF-8 byte lengths that could push the final filename over `NAME_MAX`).
pub fn sanitize_path_component(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        let mapped = if c.is_control()
            || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
        {
            '_'
        } else {
            c
        };
        if out.len() + mapped.len_utf8() > MAX_COMPONENT_BYTES {
            break;
        }
        out.push(mapped);
    }
    let trimmed = out.trim().trim_matches('.').trim();
    if trimmed.is_empty() {
        "Unknown".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Splits a configured command line into argv, honouring single/double quotes and backslash
/// escapes. No variable expansion, globbing, pipes or redirection — the result is executed
/// directly, never through a shell.
pub fn split_command_line(raw: &str) -> Option<Vec<String>> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some('"'), '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                }
            }
            (Some(_), c) => current.push(c),
            (None, '"' | '\'') => {
                quote = Some(c);
                in_token = true;
            }
            (None, '\\') => {
                if let Some(next) = chars.next() {
                    current.push(next);
                    in_token = true;
                }
            }
            (None, c) if c.is_whitespace() => {
                if in_token {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
            }
            (None, c) => {
                current.push(c);
                in_token = true;
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    if in_token {
        args.push(current);
    }
    (!args.is_empty()).then_some(args)
}

/// Creates (if needed) `{archive_dir}/{channel}` and returns its canonical path, verifying it
/// stays inside the canonical archive root.
fn prepare_target_dir(
    archive_dir: &Path,
    channel_name: &str,
) -> Result<(PathBuf, PathBuf), String> {
    std::fs::create_dir_all(archive_dir)
        .map_err(|e| format!("Cannot create archive directory: {e}"))?;
    let root = archive_dir
        .canonicalize()
        .map_err(|e| format!("Cannot resolve archive directory: {e}"))?;
    let channel = if channel_name.trim().is_empty() {
        "YouTube".to_string()
    } else {
        sanitize_path_component(channel_name)
    };
    let target = root.join(channel);
    std::fs::create_dir_all(&target)
        .map_err(|e| format!("Cannot create channel archive directory: {e}"))?;
    let target = target
        .canonicalize()
        .map_err(|e| format!("Cannot resolve channel archive directory: {e}"))?;
    if !target.starts_with(&root) {
        return Err("Archive target escapes TUBE_ARCHIVE_DIR".into());
    }
    Ok((root, target))
}

/// Returns the canonical `candidate` if it exists inside `root`.
fn contained_path(root: &Path, candidate: &Path) -> Option<PathBuf> {
    if !candidate.is_absolute() {
        return None;
    }
    let canonical = candidate.canonicalize().ok()?;
    canonical.starts_with(root).then_some(canonical)
}

async fn read_tail<R: AsyncRead + Unpin>(mut reader: R) -> Vec<u8> {
    let mut tail = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                tail.extend_from_slice(&buf[..n]);
                if tail.len() > OUTPUT_TAIL_BYTES * 2 {
                    let cut = tail.len() - OUTPUT_TAIL_BYTES;
                    tail.drain(..cut);
                }
            }
        }
    }
    if tail.len() > OUTPUT_TAIL_BYTES {
        let cut = tail.len() - OUTPUT_TAIL_BYTES;
        tail.drain(..cut);
    }
    tail
}

fn tail_text(bytes: &[u8], max_chars: usize) -> String {
    let text = String::from_utf8_lossy(bytes);
    let trimmed = text.trim();
    let count = trimmed.chars().count();
    let skipped: String = trimmed
        .chars()
        .skip(count.saturating_sub(max_chars))
        .collect();
    clean_text(&skipped, max_chars)
}

struct HookOutcome {
    output_path: Option<String>,
    detail: String,
}

async fn run_hook(
    job: &TubeArchiveJob,
    argv: &[String],
    target: Option<&(PathBuf, PathBuf)>,
    opts: &ArchiveRunOptions,
) -> Result<HookOutcome, String> {
    let (program, base_args) = argv.split_first().ok_or("Empty archive hook command")?;
    let video_url = format!("https://www.youtube.com/watch?v={}", job.video_id);
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(base_args)
        .arg(&video_url)
        .arg(&job.video_id)
        .env_clear()
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    if let Some((_, target_dir)) = target {
        cmd.arg(target_dir);
        cmd.env("MCHUB_TUBE_OUTPUT_DIR", target_dir);
    }
    for key in HOOK_ENV_PASSTHROUGH {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    cmd.env("MCHUB_TUBE_JOB_ID", &job.id)
        .env("MCHUB_TUBE_VIDEO_ID", &job.video_id)
        .env("MCHUB_TUBE_VIDEO_URL", &video_url)
        .env("MCHUB_TUBE_TITLE", &job.title)
        .env("MCHUB_TUBE_CHANNEL", &job.channel_name)
        .env(
            "MCHUB_TUBE_AUDIO_ONLY",
            if opts.audio_only { "1" } else { "0" },
        );

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to start archive hook: {e}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let stdout_task = tokio::spawn(async move {
        match stdout {
            Some(s) => read_tail(s).await,
            None => Vec::new(),
        }
    });
    let stderr_task = tokio::spawn(async move {
        match stderr {
            Some(s) => read_tail(s).await,
            None => Vec::new(),
        }
    });
    let status = match tokio::time::timeout(opts.hook_timeout, child.wait()).await {
        Ok(Ok(status)) => status,
        Ok(Err(e)) => return Err(format!("Archive hook failed: {e}")),
        Err(_) => {
            let _ = child.kill().await;
            return Err("Archive hook timed out".into());
        }
    };
    let stdout = stdout_task.await.unwrap_or_default();
    let stderr = stderr_task.await.unwrap_or_default();
    if !status.success() {
        let err_tail = tail_text(&stderr, 300);
        return Err(if err_tail.is_empty() {
            format!("Archive hook exited with {status}")
        } else {
            format!("Archive hook exited with {status}: {err_tail}")
        });
    }
    let reported = String::from_utf8_lossy(&stdout)
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(PathBuf::from);
    let output_path = match (target, reported) {
        (Some((root, target_dir)), Some(p)) => {
            let root = root.clone();
            let target_dir = target_dir.clone();
            let checked = tokio::task::spawn_blocking(move || contained_path(&root, &p))
                .await
                .ok()
                .flatten();
            Some(checked.unwrap_or(target_dir).display().to_string())
        }
        (Some((_, target_dir)), None) => Some(target_dir.display().to_string()),
        (None, _) => None,
    };
    Ok(HookOutcome {
        output_path,
        detail: "Archived via TUBE_ARCHIVE_HOOK_CMD".into(),
    })
}

fn notify(opts: &ArchiveRunOptions, job: Option<&TubeArchiveJob>) {
    if let (Some(cb), Some(job)) = (&opts.on_update, job) {
        cb(job);
    }
}

async fn persist_status(
    store: &TubeArchiveStore,
    opts: &ArchiveRunOptions,
    job_id: &str,
    status: TubeArchiveStatus,
    detail: Option<&str>,
    path: Option<&str>,
) -> Option<TubeArchiveJob> {
    let store = store.clone();
    let id = job_id.to_string();
    let detail_owned = detail.map(str::to_string);
    let path_owned = path.map(str::to_string);
    match tokio::task::spawn_blocking(move || {
        store.update_job_status(&id, status, detail_owned.as_deref(), path_owned.as_deref())
    })
    .await
    {
        Ok(Ok(updated)) => {
            notify(opts, updated.as_ref());
            updated
        }
        Ok(Err(err)) => {
            tracing::warn!(error = %err, job_id = %job_id, "Failed to persist archive job status");
            None
        }
        Err(err) => {
            tracing::warn!(error = %err, job_id = %job_id, "Archive status persist task panicked");
            None
        }
    }
}

/// Runs one archive job to completion, persisting every status transition. Returns the final
/// job state (falls back to the input job if the row vanished).
pub async fn run_archive_job(
    store: &TubeArchiveStore,
    job: TubeArchiveJob,
    opts: &ArchiveRunOptions,
) -> TubeArchiveJob {
    // Acquire the optional global concurrency slot before flipping the job to Running.
    let _global_permit = match &opts.concurrency_limit {
        Some(sem) => match sem.clone().acquire_owned().await {
            Ok(permit) => Some(permit),
            Err(_) => {
                return persist_status(
                    store,
                    opts,
                    &job.id,
                    TubeArchiveStatus::Failed,
                    Some("Server is shutting down"),
                    None,
                )
                .await
                .unwrap_or(job);
            }
        },
        None => None,
    };

    persist_status(
        store,
        opts,
        &job.id,
        TubeArchiveStatus::Running,
        Some("Archiving…"),
        None,
    )
    .await;

    if opts.demo_mode {
        tokio::time::sleep(opts.demo_delay).await;
        let channel = if job.channel_name.trim().is_empty() {
            "YouTube".to_string()
        } else {
            sanitize_path_component(&job.channel_name)
        };
        let ext = if opts.audio_only { "m4a" } else { "mp4" };
        let simulated = format!(
            "{DEMO_ARCHIVE_ROOT}/{channel}/{} [{}].{ext}",
            sanitize_path_component(&job.title),
            job.video_id
        );
        return persist_status(
            store,
            opts,
            &job.id,
            TubeArchiveStatus::Completed,
            Some("Demo mode: archive simulated"),
            Some(&simulated),
        )
        .await
        .unwrap_or(job);
    }

    let target = match opts.archive_dir.clone() {
        Some(dir) => {
            let channel_name = job.channel_name.clone();
            match tokio::task::spawn_blocking(move || prepare_target_dir(&dir, &channel_name)).await
            {
                Ok(Ok(t)) => Some(t),
                Ok(Err(err)) => {
                    return persist_status(
                        store,
                        opts,
                        &job.id,
                        TubeArchiveStatus::Failed,
                        Some(&err),
                        None,
                    )
                    .await
                    .unwrap_or(job);
                }
                Err(err) => {
                    let msg = format!("Failed to prepare archive directory: {err}");
                    return persist_status(
                        store,
                        opts,
                        &job.id,
                        TubeArchiveStatus::Failed,
                        Some(&msg),
                        None,
                    )
                    .await
                    .unwrap_or(job);
                }
            }
        }
        None => None,
    };

    let result: Result<(Option<String>, String), String> = if let Some(raw) = &opts.hook_cmd {
        match split_command_line(raw) {
            Some(argv) => run_hook(&job, &argv, target.as_ref(), opts)
                .await
                .map(|o| (o.output_path, o.detail)),
            None => Err("TUBE_ARCHIVE_HOOK_CMD could not be parsed".into()),
        }
    } else if let (Some(downloader), Some((root, target_dir))) = (&opts.downloader, &target) {
        match downloader.download(&job, target_dir, opts.audio_only).await {
            Ok(path) => {
                let root = root.clone();
                let checked = tokio::task::spawn_blocking(move || contained_path(&root, &path))
                    .await
                    .ok()
                    .flatten();
                match checked {
                    Some(p) => Ok((Some(p.display().to_string()), "Archived".into())),
                    None => Err("Downloader wrote outside TUBE_ARCHIVE_DIR".into()),
                }
            }
            Err(err) => Err(err),
        }
    } else if opts.downloader.is_some() {
        Err("TUBE_ARCHIVE_DIR is not configured".into())
    } else {
        Err("Archiving is not configured (set TUBE_ARCHIVE_HOOK_CMD or TUBE_ARCHIVE_DIR)".into())
    };

    match result {
        Ok((path, detail)) => persist_status(
            store,
            opts,
            &job.id,
            TubeArchiveStatus::Completed,
            Some(&detail),
            path.as_deref(),
        )
        .await
        .unwrap_or(job),
        Err(err) => persist_status(
            store,
            opts,
            &job.id,
            TubeArchiveStatus::Failed,
            Some(&err),
            None,
        )
        .await
        .unwrap_or(job),
    }
}

/// Spawns [`run_archive_job`] on the Tokio runtime.
pub fn spawn_archive_job(
    store: TubeArchiveStore,
    job: TubeArchiveJob,
    opts: ArchiveRunOptions,
) -> tokio::task::JoinHandle<TubeArchiveJob> {
    tokio::spawn(async move { run_archive_job(&store, job, &opts).await })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn setup() -> (tempfile::TempDir, TubeArchiveStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
        db.upsert_user("u1", "alice", "Alice", false, None).unwrap();
        (dir, TubeArchiveStore::new(db))
    }

    fn req(video_id: &str) -> TubeArchiveRequest {
        TubeArchiveRequest {
            video_id: video_id.into(),
            title: Some("My: Video/Title?".into()),
            channel_name: Some("../Chan".into()),
            audio_only: None,
        }
    }

    fn opts() -> ArchiveRunOptions {
        ArchiveRunOptions {
            demo_mode: false,
            archive_dir: None,
            hook_cmd: None,
            audio_only: false,
            hook_timeout: Duration::from_secs(20),
            demo_delay: Duration::from_millis(1),
            downloader: None,
            on_update: None,
            concurrency_limit: None,
        }
    }

    #[test]
    fn sanitizes_components_and_splits_commands() {
        assert_eq!(sanitize_path_component("../a/b"), "_a_b");
        assert_eq!(sanitize_path_component(".."), "Unknown");
        assert_eq!(sanitize_path_component("  "), "Unknown");
        // Multi-byte titles stay well below 255-byte NAME_MAX.
        let cjk = "日本語タイトル".repeat(30);
        let safe_cjk = sanitize_path_component(&cjk);
        assert!(safe_cjk.len() <= MAX_COMPONENT_BYTES);
        assert!(!safe_cjk.is_empty());
        assert_eq!(
            split_command_line(r#"/usr/bin/tool --name "a b" 'c d' e\ f"#).unwrap(),
            vec!["/usr/bin/tool", "--name", "a b", "c d", "e f"]
        );
        assert_eq!(
            split_command_line("tool; rm -rf /").unwrap(),
            vec!["tool;", "rm", "-rf", "/"],
            "shell metacharacters are plain argv text"
        );
        assert!(split_command_line("\"unterminated").is_none());
        assert!(split_command_line("   ").is_none());
    }

    #[test]
    fn job_crud_limits_and_restart_recovery() {
        let (_dir, store) = setup();
        let job = store.create_job("u1", &req("vidAAAAAAA1")).unwrap();
        assert_eq!(job.status, TubeArchiveStatus::Queued);
        assert_eq!(job.title, "My: Video/Title?");
        assert!(matches!(
            store.create_job("u1", &req("vidAAAAAAA1")),
            Err(ApiError::Conflict(_))
        ));
        store.create_job("u1", &req("vidAAAAAAA2")).unwrap();
        store.create_job("u1", &req("vidAAAAAAA3")).unwrap();
        assert!(matches!(
            store.create_job("u1", &req("vidAAAAAAA4")),
            Err(ApiError::TooManyRequests(_))
        ));
        assert!(store.create_job("u1", &req("bad")).is_err());
        let updated = store
            .update_job_status(
                &job.id,
                TubeArchiveStatus::Completed,
                Some("ok"),
                Some("/x"),
            )
            .unwrap()
            .unwrap();
        assert_eq!(updated.status, TubeArchiveStatus::Completed);
        assert_eq!(updated.output_path.as_deref(), Some("/x"));
        assert!(store.get_job("u1", &job.id).unwrap().is_some());
        assert!(store.get_job("u2", &job.id).unwrap().is_none());
        assert_eq!(store.list_jobs("u1").unwrap().len(), 3);
        assert_eq!(store.fail_interrupted_jobs().unwrap(), 2);
        assert!(store
            .update_job_status("missing", TubeArchiveStatus::Failed, None, None)
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn demo_mode_completes_with_simulated_path() {
        let (_dir, store) = setup();
        let job = store.create_job("u1", &req("vidAAAAAAA1")).unwrap();
        let updates = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&updates);
        let options = ArchiveRunOptions {
            demo_mode: true,
            ..opts()
        }
        .with_on_update(Arc::new(move |_job: &TubeArchiveJob| {
            counter.fetch_add(1, Ordering::SeqCst);
        }));
        let done = spawn_archive_job(store.clone(), job, options)
            .await
            .unwrap();
        assert_eq!(done.status, TubeArchiveStatus::Completed);
        assert_eq!(
            done.output_path.as_deref(),
            Some("/media/youtube/_Chan/My_ Video_Title_ [vidAAAAAAA1].mp4")
        );
        assert_eq!(updates.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn unconfigured_real_mode_fails_cleanly() {
        let (_dir, store) = setup();
        let job = store.create_job("u1", &req("vidAAAAAAA1")).unwrap();
        assert!(!opts().is_configured());
        let done = run_archive_job(&store, job, &opts()).await;
        assert_eq!(done.status, TubeArchiveStatus::Failed);
        assert!(done.detail.unwrap().contains("not configured"));
    }

    struct FakeDownloader {
        escape: bool,
    }

    impl TubeArchiveDownloader for FakeDownloader {
        fn download<'a>(
            &'a self,
            job: &'a TubeArchiveJob,
            target_dir: &'a Path,
            _audio_only: bool,
        ) -> BoxFuture<'a, Result<PathBuf, String>> {
            Box::pin(async move {
                if self.escape {
                    return Ok(std::env::temp_dir());
                }
                let path = target_dir.join(format!("{}.mp4", job.video_id));
                std::fs::write(&path, b"x").map_err(|e| e.to_string())?;
                Ok(path)
            })
        }
    }

    #[tokio::test]
    async fn native_downloader_output_must_stay_inside_archive_dir() {
        let (dir, store) = setup();
        let archive = dir.path().join("archive");
        let ok_opts = ArchiveRunOptions {
            archive_dir: Some(archive.clone()),
            ..opts()
        }
        .with_downloader(Arc::new(FakeDownloader { escape: false }));
        assert!(ok_opts.is_configured());
        let job = store.create_job("u1", &req("vidAAAAAAA1")).unwrap();
        let done = run_archive_job(&store, job, &ok_opts).await;
        assert_eq!(done.status, TubeArchiveStatus::Completed);
        let out = PathBuf::from(done.output_path.unwrap());
        assert!(out.starts_with(archive.canonicalize().unwrap()));
        assert!(out.ends_with("_Chan/vidAAAAAAA1.mp4"));

        let bad_opts = ArchiveRunOptions {
            archive_dir: Some(archive),
            ..opts()
        }
        .with_downloader(Arc::new(FakeDownloader { escape: true }));
        let job = store.create_job("u1", &req("vidAAAAAAA2")).unwrap();
        let done = run_archive_job(&store, job, &bad_opts).await;
        assert_eq!(done.status, TubeArchiveStatus::Failed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn hook_runs_without_shell_and_validates_reported_path() {
        use std::os::unix::fs::PermissionsExt;
        let (dir, store) = setup();
        let archive = dir.path().join("archive");
        let script = dir.path().join("hook.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             if [ -n \"$MCHUB_SESSION_SECRET\" ]; then echo leaked >&2; exit 9; fi\n\
             if [ \"$1\" = \"--fail\" ]; then echo 'boom happened' >&2; exit 3; fi\n\
             if [ \"$1\" = \"--escape\" ]; then echo /etc/passwd; exit 0; fi\n\
             out=\"$MCHUB_TUBE_OUTPUT_DIR/$MCHUB_TUBE_VIDEO_ID.mp4\"\n\
             echo \"$2 $3\" > \"$out\"\n\
             echo progress line\n\
             echo \"$out\"\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let script_cmd = format!("\"{}\"", script.display());

        let run = |flag: &str, vid: &str| {
            let store = store.clone();
            let options = ArchiveRunOptions {
                archive_dir: Some(archive.clone()),
                hook_cmd: Some(format!("{script_cmd} {flag}")),
                ..opts()
            };
            let job = store.create_job("u1", &req(vid)).unwrap();
            async move { run_archive_job(&store, job, &options).await }
        };

        let ok = run("--ok", "vidAAAAAAA1").await;
        assert_eq!(ok.status, TubeArchiveStatus::Completed, "{:?}", ok.detail);
        let out = PathBuf::from(ok.output_path.unwrap());
        assert!(out.ends_with("_Chan/vidAAAAAAA1.mp4"));
        let written = std::fs::read_to_string(&out).unwrap();
        assert!(written.starts_with("https://www.youtube.com/watch?v=vidAAAAAAA1 vidAAAAAAA1"));

        let escaped = run("--escape", "vidAAAAAAA2").await;
        assert_eq!(escaped.status, TubeArchiveStatus::Completed);
        let out = PathBuf::from(escaped.output_path.unwrap());
        assert!(
            out.ends_with("_Chan"),
            "untrusted path falls back to target dir"
        );

        let failed = run("--fail", "vidAAAAAAA3").await;
        assert_eq!(failed.status, TubeArchiveStatus::Failed);
        assert!(failed.detail.unwrap().contains("boom happened"));
    }
}
