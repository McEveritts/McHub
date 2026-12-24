//! Background official-artist lookups for pending subscription import reviews.

use super::cache::TubeCache;
use super::import_review::ReviewLookup;
use super::service::blocking;
use super::{demo, now_unix};
use crate::error::ApiResult;
use crate::state::AppState;
use crate::supervisor::contain;
use mchub_models::{is_yt_topic_channel_name, TubeChannelSummary, TubeImportKind, WsServerEvent};
use mchub_youtube::{Lane, YouTubeError};
use std::collections::{BTreeSet, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Notify};

/// Lookups between two re-reads of the pending reviews (about a minute at 0.2 requests/s).
const BATCH: usize = 12;
/// Demo lookups are instant, so batches are larger and paced to keep progress visible.
const DEMO_BATCH: usize = 25;
const DEMO_BATCH_PAUSE: Duration = Duration::from_secs(1);
/// How long to sleep with nothing to do, unless woken.
const IDLE_WAIT: Duration = Duration::from_secs(60);
/// How long to leave YouTube alone after it rate-limits or bot-checks a lookup.
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(5 * 60);

/// Wakes the classifier when a review appears, so it does not have to poll quickly.
#[derive(Debug, Default)]
pub struct ImportClassifier {
    wake: Notify,
    paused_until: Mutex<Option<Instant>>,
}

impl ImportClassifier {
    /// Call after a review is created or replaced.
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    pub async fn woken(&self) {
        self.wake.notified().await;
    }

    fn pause_for(&self, duration: Duration) {
        *self.paused_until.lock().unwrap_or_else(|e| e.into_inner()) =
            Some(Instant::now() + duration);
    }

    fn rate_limit_paused(&self) -> bool {
        self.paused_until
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|until| until > Instant::now())
    }
}

/// What one lookup says about its channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Decided(TubeImportKind),
    /// Says nothing about the channel, so it does not count as an attempt.
    RateLimited,
    Failed,
}

fn outcome_of(lookup: Result<TubeChannelSummary, YouTubeError>) -> Outcome {
    match lookup {
        Ok(channel) if is_yt_topic_channel_name(&channel.name) => {
            Outcome::Decided(TubeImportKind::Topic)
        }
        Ok(channel) if channel.is_artist => Outcome::Decided(TubeImportKind::Artist),
        Ok(_) => Outcome::Decided(TubeImportKind::Other),
        Err(YouTubeError::NotFound(_)) => Outcome::Decided(TubeImportKind::Unavailable),
        Err(err) if err.is_bot_or_rate_limit() => Outcome::RateLimited,
        Err(_) => Outcome::Failed,
    }
}

/// The next channels to look up. A channel in several reviews is listed once.
fn next_batch(
    cache: &TubeCache,
    lookups: &[ReviewLookup],
    now: i64,
    limit: usize,
) -> ApiResult<Vec<String>> {
    let ids: Vec<String> = lookups.iter().map(|l| l.channel_id.clone()).collect();
    cache.due_channel_kind_lookups(&ids, now, limit)
}

/// Users whose review contains one of `channel_ids`.
fn affected_users<'a>(lookups: &'a [ReviewLookup], channel_ids: &[String]) -> BTreeSet<&'a str> {
    let ids: HashSet<&str> = channel_ids.iter().map(String::as_str).collect();
    lookups
        .iter()
        .filter(|l| ids.contains(l.channel_id.as_str()))
        .map(|l| l.user_id.as_str())
        .collect()
}

#[derive(Debug, Default)]
struct BatchReport {
    /// Channels whose lookup was recorded, successful or not.
    recorded: Vec<String>,
    rate_limited: bool,
    /// Stopped early by `held_back` or a failed write.
    stopped: bool,
}

/// Looks `batch` up one channel at a time, recording each answer as it arrives.
async fn classify_batch<F, Fut>(
    cache: &TubeCache,
    batch: Vec<String>,
    held_back: impl Fn() -> bool,
    lookup: F,
) -> BatchReport
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Outcome>,
{
    let mut report = BatchReport::default();
    for channel_id in batch {
        if held_back() {
            report.stopped = true;
            break;
        }
        let outcome = lookup(channel_id.clone()).await;
        report.rate_limited = outcome == Outcome::RateLimited;
        let cache = cache.clone();
        let id = channel_id.clone();
        let written = blocking(move || match outcome {
            Outcome::Decided(kind) => cache.record_channel_kind(&id, kind, now_unix()),
            Outcome::Failed => cache.record_channel_kind_failure(&id, now_unix()),
            Outcome::RateLimited => cache.defer_channel_kind_lookup(&id, now_unix()),
        })
        .await;
        if let Err(err) = written {
            tracing::warn!(error = %err, "Failed to record a Tube channel lookup");
            report.stopped = true;
            break;
        }
        if report.rate_limited {
            break;
        }
        report.recorded.push(channel_id);
    }
    report
}

/// What the worker does after an iteration.
#[derive(Debug, PartialEq, Eq)]
enum Step {
    Continue(Duration),
    Idle,
    RateLimited,
}

/// True while background traffic has to stay off YouTube to protect playback.
fn under_pressure(state: &AppState) -> bool {
    !state.config.demo_mode && state.tube.engine.player_under_pressure()
}

async fn classify_once(state: &Arc<AppState>) -> Step {
    if !state.config.tube.enabled || under_pressure(state) {
        return Step::Idle;
    }
    let demo_mode = state.config.demo_mode;
    let limit = if demo_mode { DEMO_BATCH } else { BATCH };
    let st = Arc::clone(state);
    let pending = blocking(move || {
        let lookups = st.tube.account.list_review_lookups()?;
        let batch = next_batch(&st.tube.cache, &lookups, now_unix(), limit)?;
        Ok((lookups, batch))
    })
    .await;
    let (lookups, batch) = match pending {
        Ok(pending) => pending,
        Err(err) => {
            tracing::warn!(error = %err, "Failed to list Tube import lookups");
            return Step::Idle;
        }
    };
    if batch.is_empty() {
        return Step::Idle;
    }
    let report = classify_batch(
        &state.tube.cache,
        batch,
        || under_pressure(state),
        |channel_id| async move {
            if demo_mode {
                return Outcome::Decided(demo::demo_channel_kind(&channel_id));
            }
            let detail =
                state
                    .tube
                    .engine
                    .channel_with_lane(&channel_id, "videos", None, Lane::Background);
            // A crash counts as a failed attempt; the same channel must not hold up the rest.
            contain("import channel lookup", detail)
                .await
                .map_or(Outcome::Failed, |detail| {
                    outcome_of(detail.map(|d| d.channel))
                })
        },
    )
    .await;
    // A pause concerns everyone waiting. Set it before the event, so the status it prompts
    // clients to read already says so.
    let notify = if report.rate_limited {
        state.tube.import_classifier.pause_for(RATE_LIMIT_PAUSE);
        lookups.iter().map(|l| l.user_id.as_str()).collect()
    } else {
        affected_users(&lookups, &report.recorded)
    };
    for user_id in notify {
        state
            .chat
            .send_to_user(user_id, WsServerEvent::TubeImportReviewChanged);
    }
    if report.rate_limited {
        Step::RateLimited
    } else if report.stopped {
        Step::Idle
    } else if demo_mode {
        Step::Continue(DEMO_BATCH_PAUSE)
    } else {
        Step::Continue(Duration::ZERO)
    }
}

async fn run(state: &Arc<AppState>) {
    loop {
        match classify_once(state).await {
            Step::Continue(pause) => tokio::time::sleep(pause).await,
            Step::Idle => {
                tokio::select! {
                    _ = state.tube.import_classifier.woken() => {}
                    _ = tokio::time::sleep(IDLE_WAIT) => {}
                }
            }
            // A new review must not cut this short.
            Step::RateLimited => tokio::time::sleep(RATE_LIMIT_PAUSE).await,
        }
    }
}

/// Runs the classifier until `shutdown_rx` turns `true`.
pub async fn run_import_classifier(state: Arc<AppState>, mut shutdown_rx: watch::Receiver<bool>) {
    // Dropping `run` abandons whatever it is waiting on, the rate limiter included.
    tokio::select! {
        _ = run(&state) => {}
        _ = shutdown_rx.wait_for(|v| *v) => {}
    }
    tracing::debug!("Tube import classifier stopped");
}

/// True while lookups are held back by upstream rate limits or bot checks.
pub fn check_paused(state: &AppState) -> bool {
    state.tube.import_classifier.rate_limit_paused() || under_pressure(state)
}

#[cfg(test)]
mod tests {
    use super::super::channel_kinds::ChannelKindState;
    use super::*;

    fn lookup(user: &str, channel: &str) -> ReviewLookup {
        ReviewLookup {
            user_id: user.into(),
            channel_id: channel.into(),
        }
    }

    fn temp_cache() -> (tempfile::TempDir, TubeCache) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = TubeCache::open(dir.path()).expect("open cache");
        (dir, cache)
    }

    #[test]
    fn lookups_map_to_outcomes() {
        let channel = |name: &str, is_artist: bool| {
            Ok(TubeChannelSummary {
                name: name.into(),
                is_artist,
                ..Default::default()
            })
        };
        let decided = Outcome::Decided;
        assert_eq!(
            outcome_of(channel("Paper Lanterns - Topic", true)),
            decided(TubeImportKind::Topic)
        );
        assert_eq!(
            outcome_of(channel("Paper Lanterns", true)),
            decided(TubeImportKind::Artist)
        );
        assert_eq!(
            outcome_of(channel("Paper Lanterns", false)),
            decided(TubeImportKind::Other)
        );
        assert_eq!(
            outcome_of(Err(YouTubeError::NotFound("gone".into()))),
            decided(TubeImportKind::Unavailable)
        );
        for err in [
            YouTubeError::RateLimited("429".into()),
            YouTubeError::BotCheck("403".into()),
        ] {
            assert_eq!(outcome_of(Err(err)), Outcome::RateLimited);
        }
        assert_eq!(
            outcome_of(Err(YouTubeError::Network("down".into()))),
            Outcome::Failed
        );
    }

    #[test]
    fn batches_dedupe_shared_channels_and_name_their_users() {
        let (_dir, cache) = temp_cache();
        cache
            .record_channel_kind("done", TubeImportKind::Other, 0)
            .unwrap();
        let lookups = [
            lookup("ann", "done"),
            lookup("ann", "shared"),
            lookup("ann", "a"),
            lookup("bo", "shared"),
            lookup("bo", "b"),
            lookup("cy", "c"),
        ];
        let batch = next_batch(&cache, &lookups, 100, 3).unwrap();
        assert_eq!(batch, ["shared", "a", "b"]);
        assert_eq!(
            affected_users(&lookups, &batch)
                .into_iter()
                .collect::<Vec<_>>(),
            ["ann", "bo"]
        );
        assert!(affected_users(&lookups, &[]).is_empty());
    }

    #[tokio::test]
    async fn batch_records_answers_and_stops_at_a_rate_limit() {
        let (_dir, cache) = temp_cache();
        let batch: Vec<String> = ["ok", "bad", "limited", "later"].map(String::from).to_vec();
        let report = classify_batch(
            &cache,
            batch.clone(),
            || false,
            |id| async move {
                match id.as_str() {
                    "ok" => Outcome::Decided(TubeImportKind::Artist),
                    "bad" => Outcome::Failed,
                    "limited" => Outcome::RateLimited,
                    _ => panic!("looked up past the rate limit"),
                }
            },
        )
        .await;
        assert!(report.rate_limited);
        assert_eq!(report.recorded, ["ok", "bad"]);
        let kinds = cache.get_channel_kinds(&batch).unwrap();
        assert_eq!(kinds.len(), 1);
        assert_eq!(
            kinds["ok"],
            ChannelKindState::Decided(TubeImportKind::Artist)
        );
        // The failure waits out its backoff and the rate-limited channel lets others go first.
        assert_eq!(
            cache
                .due_channel_kind_lookups(&batch, now_unix(), 10)
                .unwrap(),
            ["later"]
        );

        let report = classify_batch(
            &cache,
            batch,
            || true,
            |_| async { panic!("looked up while held back") },
        )
        .await;
        assert!(report.stopped && report.recorded.is_empty());
    }
}
