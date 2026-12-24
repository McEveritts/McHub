//! "For you": the personal page, autoplay picks and the "Popular on this server" list.
//!
//! [`super::signals`] stores what a person did, [`super::taste`] turns it into a ranking, and
//! this module gathers candidates, keeps short-lived results in memory and serves them.
//!
//! Learned weights are never written to disk. They live here and are dropped as soon as the
//! person clears history, resets, or turns learning off or on.
//!
//! The cached YouTube metadata is shared, so it can hint at what others here watched. Pages
//! therefore only offer what follows from the person's own history and subscriptions, and
//! never pass on when something entered the cache.

use super::cache::FeedVideoRow as Row;
use super::feed::approx_published_from_text;
use super::filters::{filter_videos, CompiledTubeFilters};
use super::routes::{postprocess_videos, ListMode};
use super::service::{blocking, TubeAuthUser};
use super::signals::{is_learning, ShownCard, TasteHistory};
use super::taste::{Candidate, EventKind, Taste, VideoFacts};
use super::{demo, iso_to_unix, normalize_stored_img_url, now_unix};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::supervisor::contain;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::Json;
use mchub_models::{
    is_valid_yt_video_id, TubeForYouItem, TubeForYouResponse, TubePopularResponse, TubePrefs,
    TubeSignal, TubeSignalKind, TubeSignalsRequest, TubeTasteStage, TubeTasteStatus, TubeVideoKind,
    TubeVideoSummary, TubeWatchResponse, TUBE_MAX_SIGNALS_PER_BATCH,
};
use mchub_youtube::YouTubeError;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub const FOR_YOU_PAGE_SIZE: usize = 24;
/// Videos ranked for one visit; "Load more" walks through these.
const MAX_PICKS: usize = 120;
const POPULAR_LIMIT: usize = 48;
const MAX_SIGNALS_BODY_BYTES: usize = 16 * 1024;

/// How long a page or a learned taste is reused before it is worked out again.
const REUSE_FOR: Duration = Duration::from_secs(10 * 60);
/// People kept in memory before idle ones are dropped.
const MAX_PEOPLE: usize = 256;

/// Most recent choices whose related lists are read.
const MAX_SOURCES: usize = 400;
/// Shown this often without being opened: stop suggesting it.
const GIVE_UP_AFTER_SHOWN: u32 = 8;

/// Related lists fetched per run for videos watched before McHub stored them.
const BACKFILL_PER_RUN: usize = 8;
const BACKFILL_FROM_LATEST: usize = 40;

// ---------------------------------------------------------------------------------------------
// In-memory results
// ---------------------------------------------------------------------------------------------

struct Page {
    id: u64,
    built: Instant,
    items: Vec<TubeForYouItem>,
}

#[derive(Default)]
struct Person {
    /// Bumped whenever results must be forgotten, so work already running cannot restore them.
    epoch: u64,
    /// How often [`ForYouCache::forget`] was called.
    forgets: u64,
    last_used: Option<Instant>,
    taste: Option<Arc<Taste>>,
    /// When `taste` was learned. `None`: new evidence has arrived since.
    learned: Option<Instant>,
    /// A background run is learning this person's taste.
    learning: bool,
    page: Option<Arc<Page>>,
    /// The page may still be paged through, but the next visit builds a new one.
    page_outdated: bool,
    backfilled: Option<Instant>,
}

#[derive(Default)]
pub struct ForYouCache {
    people: Mutex<HashMap<String, Person>>,
    next_page: AtomicU64,
    backfill_running: AtomicBool,
}

impl ForYouCache {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Person>> {
        self.people.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forgets everything held for this person.
    pub fn forget(&self, user_id: &str) {
        let mut people = self.lock();
        let person = people.entry(user_id.to_string()).or_default();
        *person = Person {
            epoch: person.epoch + 1,
            forgets: person.forgets + 1,
            last_used: Some(Instant::now()),
            learning: person.learning,
            backfilled: person.backfilled,
            ..Person::default()
        };
    }

    /// Runs something that makes this person's results or records obsolete: clearing, resetting,
    /// opting out. Forgets before it, so work already running finds out before it can write
    /// anything back, and after it, for what was read in between.
    pub fn forget_with<T>(&self, user_id: &str, change: impl FnOnce() -> T) -> T {
        self.forget(user_id);
        let result = change();
        self.forget(user_id);
        result
    }

    /// Changes when this person clears, resets or opts out, so work that started before can tell
    /// that it must not record anything.
    pub fn forgets(&self, user_id: &str) -> u64 {
        self.lock().get(user_id).map_or(0, |person| person.forgets)
    }

    /// Filters changed: build a new page next time, but let the open one finish.
    pub fn page_outdated(&self, user_id: &str) {
        if let Some(person) = self.lock().get_mut(user_id) {
            person.epoch += 1;
            person.page_outdated = true;
        }
    }

    /// New evidence arrived: relearn next time, but let the open page finish.
    fn outdated(&self, user_id: &str) {
        if let Some(person) = self.lock().get_mut(user_id) {
            person.epoch += 1;
            person.learned = None;
            person.page_outdated = true;
        }
    }

    /// Starts work for this person and returns the epoch it belongs to.
    fn begin(&self, user_id: &str) -> u64 {
        let mut people = self.lock();
        if people.len() >= MAX_PEOPLE && !people.contains_key(user_id) {
            people.retain(|_, p| p.last_used.is_some_and(|at| at.elapsed() < REUSE_FOR));
        }
        let person = people.entry(user_id.to_string()).or_default();
        person.last_used = Some(Instant::now());
        person.epoch
    }

    fn keep(&self, user_id: &str, epoch: u64, taste: &Arc<Taste>, page: Option<&Arc<Page>>) {
        if let Some(person) = self.lock().get_mut(user_id).filter(|p| p.epoch == epoch) {
            person.taste = Some(Arc::clone(taste));
            person.learned = Some(Instant::now());
            if let Some(page) = page {
                person.page = Some(Arc::clone(page));
                person.page_outdated = false;
            }
        }
    }

    /// The taste in memory and whether it is up to date.
    fn latest_taste(&self, user_id: &str) -> Option<(Arc<Taste>, bool)> {
        let people = self.lock();
        let person = people.get(user_id)?;
        let fresh = person.learned.is_some_and(|at| at.elapsed() < REUSE_FOR);
        Some((Arc::clone(person.taste.as_ref()?), fresh))
    }

    fn taste(&self, user_id: &str) -> Option<Arc<Taste>> {
        self.latest_taste(user_id)
            .and_then(|(taste, fresh)| fresh.then_some(taste))
    }

    /// Claims the background run for this person; false when one is already going.
    fn start_learning(&self, user_id: &str) -> bool {
        self.begin(user_id);
        self.lock()
            .get_mut(user_id)
            .is_some_and(|person| !std::mem::replace(&mut person.learning, true))
    }

    fn done_learning(&self, user_id: &str) {
        if let Some(person) = self.lock().get_mut(user_id) {
            person.learning = false;
        }
    }

    /// The page a cursor points into, or (without one) the current page if still good.
    fn page(&self, user_id: &str, id: Option<u64>) -> Option<Arc<Page>> {
        let people = self.lock();
        let person = people.get(user_id)?;
        let page = person.page.as_ref()?;
        let usable = match id {
            Some(id) => page.id == id,
            // An empty page is worth another look every time: they may have just started.
            None => {
                !person.page_outdated && !page.items.is_empty() && page.built.elapsed() < REUSE_FOR
            }
        };
        usable.then(|| Arc::clone(page))
    }

    /// True once per [`REUSE_FOR`] and person.
    fn may_backfill(&self, user_id: &str) -> bool {
        let mut people = self.lock();
        let Some(person) = people.get_mut(user_id) else {
            return false;
        };
        let due = person.backfilled.is_none_or(|at| at.elapsed() >= REUSE_FOR);
        if due {
            person.backfilled = Some(Instant::now());
        }
        due
    }
}

// ---------------------------------------------------------------------------------------------
// Learning and choosing
// ---------------------------------------------------------------------------------------------

struct Learned {
    taste: Taste,
    history: TasteHistory,
    /// Recently enjoyed videos, newest first.
    enjoyed: Vec<String>,
}

fn learn(state: &AppState, user_id: &str) -> ApiResult<Learned> {
    let now = now_unix();
    let history = state.tube.account.taste_history(user_id, now)?;
    let known = state.tube.cache.describe_videos(&history.video_ids())?;
    let mut events = history.events(&known, now);
    add_usual_views(state, events.iter_mut().map(|e| &mut e.facts))?;
    let mut sources: Vec<(i64, f64, &str)> = events
        .iter()
        .filter(|e| e.kind != EventKind::PassedOver)
        .map(|e| (e.at, e.enjoyed, e.facts.video_id.as_str()))
        .collect();
    sources.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.2.cmp(b.2)));
    sources.truncate(MAX_SOURCES);
    let enjoyed: Vec<String> = sources
        .iter()
        .filter(|(_, enjoyed, _)| *enjoyed >= 0.5)
        .map(|(_, _, id)| id.to_string())
        .collect();
    let source_ids: Vec<String> = sources
        .iter()
        .map(|(_, _, id)| id.to_string())
        .filter(|id| history.knows_related(id))
        .collect();
    let mut youtube = state.tube.cache.youtube_facts(&source_ids)?;
    // A lookup in the background brings no tags, so having them would tell that someone else
    // here opened the video.
    youtube.tags.retain(|id, _| history.opened(id));
    let taste = Taste::learn(
        events,
        &history.offers(),
        &history.subscriptions,
        &youtube,
        now,
    );
    Ok(Learned {
        taste,
        history,
        enjoyed,
    })
}

/// Fills in what each video's channel usually gets, so one that stands out can be noticed.
fn add_usual_views<'a>(
    state: &AppState,
    facts: impl Iterator<Item = &'a mut VideoFacts>,
) -> ApiResult<()> {
    let facts: Vec<&mut VideoFacts> = facts.filter(|f| !f.channel_id.is_empty()).collect();
    let channels: HashSet<String> = facts.iter().map(|f| f.channel_id.clone()).collect();
    let channels: Vec<String> = channels.into_iter().collect();
    let usual = state.tube.cache.usual_views(&channels)?;
    for f in facts {
        f.usual_views = usual.get(&f.channel_id).copied();
    }
    Ok(())
}

/// Videos worth ranking: recent uploads from followed channels, and videos YouTube relates to
/// what this person enjoyed. Nothing else in the cache, which others here fill too.
fn candidates(state: &AppState, learned: &Learned) -> ApiResult<Vec<Row>> {
    let cache = &state.tube.cache;
    let followed: Vec<String> = learned.history.subscriptions.keys().cloned().collect();
    let mut favourites = learned.taste.favourite_channels(200);
    favourites.retain(|c| learned.history.subscriptions.contains_key(c));
    favourites.truncate(60);
    let mut rows = Vec::new();
    // Favourites get their own query so a busy feed cannot crowd them out.
    rows.extend(cache.feed_page(&favourites, None, 200)?.rows);
    rows.extend(cache.feed_page(&followed, None, 200)?.rows);
    rows.extend(
        cache
            .describe_videos(&learned.taste.similar_ids(1_000))?
            .into_values(),
    );
    let mut seen = HashSet::new();
    rows.retain(|r| is_suggestible(r) && seen.insert(r.video_id.clone()));
    Ok(rows)
}

fn is_suggestible(row: &Row) -> bool {
    row.kind != TubeVideoKind::Upcoming && !row.is_members_only && !row.title.is_empty()
}

fn build_page(
    state: &AppState,
    user_id: &str,
    prefs: &TubePrefs,
    learned: &Learned,
    id: u64,
) -> ApiResult<Page> {
    let now = now_unix();
    let history = &learned.history;
    let mut rows = candidates(state, learned)?;
    rows.retain(|r| history.passed_over(&r.video_id) < GIVE_UP_AFTER_SHOWN);
    let ids: Vec<String> = rows.iter().map(|r| r.video_id.clone()).collect();
    let watched = state.tube.account.get_watched_map(user_id, &ids)?;
    let settled = state.tube.account.settled_among(user_id, &ids)?;
    rows.retain(|r| !watched.contains_key(&r.video_id) && !settled.contains(&r.video_id));

    let filters = CompiledTubeFilters::compile(&prefs.filters).unwrap_or_default();
    let mut facts: HashMap<String, VideoFacts> = rows
        .iter()
        .map(|r| (r.video_id.clone(), VideoFacts::from(r)))
        .collect();
    add_usual_views(state, facts.values_mut())?;
    let summaries = rows
        .iter()
        .map(|r| r.to_summary(&state.crypto, now))
        .collect();
    let (videos, _) = filter_videos(summaries, &watched, &filters);
    let pool: Vec<Candidate> = videos
        .iter()
        .map(|v| Candidate {
            facts: facts.remove(&v.video_id).unwrap_or_default(),
            passed_over: history.passed_over(&v.video_id),
        })
        .collect();
    let seed = id ^ now.unsigned_abs();
    let items = learned
        .taste
        .arrange(&pool, seed, MAX_PICKS)
        .into_iter()
        .map(|pick| TubeForYouItem {
            video: without_date(videos[pick.index].clone()),
            reason: pick.reason,
        })
        .collect();
    Ok(Page {
        id,
        built: Instant::now(),
        items,
    })
}

/// The exact date can depend on when someone here first came across the video. The rounded
/// text ("2 years ago") is all a card shows.
fn without_date(mut video: TubeVideoSummary) -> TubeVideoSummary {
    video.published_at = None;
    video
}

/// This person's taste, from memory or worked out now. `None`: they turned learning off.
fn current_taste(state: &AppState, user_id: &str) -> ApiResult<Option<Arc<Taste>>> {
    match state.tube.for_you.taste(user_id) {
        Some(taste) => Ok(Some(taste)),
        None => learn_and_keep(state, user_id),
    }
}

fn learn_and_keep(state: &AppState, user_id: &str) -> ApiResult<Option<Arc<Taste>>> {
    let epoch = state.tube.for_you.begin(user_id);
    // Read after `begin`: opting out from here on makes `keep` do nothing.
    if !state.tube.account.get_prefs(user_id)?.prefs.personalize {
        return Ok(None);
    }
    let taste = Arc::new(learn(state, user_id)?.taste);
    state.tube.for_you.keep(user_id, epoch, &taste, None);
    Ok(Some(taste))
}

/// Brings this person's taste up to date without anyone waiting for it.
fn spawn_learn(state: &Arc<AppState>, user_id: &str) {
    if !state.tube.for_you.start_learning(user_id) {
        return;
    }
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    tokio::spawn(async move {
        let (job_st, job_uid) = (Arc::clone(&st), uid.clone());
        let result = blocking(move || learn_and_keep(&job_st, &job_uid)).await;
        // Not inside the job: a crash there must not leave this person marked as being learned.
        st.tube.for_you.done_learning(&uid);
        if let Err(err) = result {
            tracing::debug!(error = %err, "Could not learn from history");
        }
    });
}

fn stage(prefs: &TubePrefs, taste: Option<&Taste>) -> TubeTasteStage {
    if !prefs.personalize {
        TubeTasteStage::Off
    } else if prefs.history_paused {
        TubeTasteStage::Paused
    } else if taste.is_some_and(|t| t.report.own_weights) {
        TubeTasteStage::Personal
    } else {
        TubeTasteStage::Starting
    }
}

async fn prefs_of(state: &Arc<AppState>, user_id: &str) -> ApiResult<TubePrefs> {
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    blocking(move || Ok(st.tube.account.get_prefs(&uid)?.prefs)).await
}

// ---------------------------------------------------------------------------------------------
// Watch page
// ---------------------------------------------------------------------------------------------

/// Date behind "3 weeks ago", rounded down to about the precision of the text. Without that it
/// would record the second at which someone here loaded the list.
fn rough_date(text: &str, now: i64) -> Option<i64> {
    const DAY: i64 = 86_400;
    let at = approx_published_from_text(text, now)?;
    let unit = match now - at {
        age if age < DAY => 3_600,
        age if age < 60 * DAY => DAY,
        age if age < 365 * DAY => 30 * DAY,
        _ => 365 * DAY,
    };
    Some(at - at.rem_euclid(unit))
}

fn row_from_summary(video: &TubeVideoSummary, now: i64) -> Row {
    let published_at = video
        .published_at
        .as_deref()
        .and_then(iso_to_unix)
        .or_else(|| rough_date(video.published_text.as_deref()?, now));
    Row {
        video_id: video.video_id.clone(),
        channel_id: video.channel_id.clone(),
        title: video.title.clone(),
        published_at: published_at.unwrap_or(0),
        duration_secs: video.duration_secs,
        kind: video.kind,
        views: video.views,
        is_members_only: video.is_members_only,
        channel_name: video.channel_name.clone(),
        channel_avatar_url: video
            .channel_avatar_url
            .as_deref()
            .and_then(normalize_stored_img_url),
        channel_verified: video.channel_verified,
    }
}

/// `2026-12-03` or a full timestamp.
fn upload_day(raw: &str) -> Option<i64> {
    iso_to_unix(raw).or_else(|| iso_to_unix(&format!("{}T00:00:00Z", raw.get(..10)?)))
}

/// How a video came to be opened.
#[derive(Clone, Copy, Debug)]
pub struct Opened {
    /// By this person, not by autoplay or a party.
    pub chosen: bool,
    /// [`ForYouCache::forgets`] when the request arrived.
    pub forgets: u64,
}

/// Notes that this person opened a video and stores what YouTube says about it: its related
/// list and tags. Runs in the background: playback never waits for it, and a failure only
/// costs one hint.
pub fn remember_opened(
    state: &Arc<AppState>,
    user_id: &str,
    opened: Opened,
    watch: &TubeWatchResponse,
    tags: Vec<String>,
) {
    let now = now_unix();
    let mut source = row_from_summary(&watch.video, now);
    if let Some(day) = watch.upload_date.as_deref().and_then(upload_day) {
        source.published_at = day;
    }
    let related: Vec<Row> = watch
        .related
        .iter()
        .map(|v| row_from_summary(v, now))
        .collect();
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    tokio::spawn(async move {
        let result = blocking(move || {
            // Loading the video took a while: they may have opted out or cleared their history.
            if is_learning(&st.tube.account.get_prefs(&uid)?.prefs) {
                let facts = VideoFacts::from(&source);
                let still = || st.tube.for_you.forgets(&uid) == opened.forgets;
                st.tube
                    .account
                    .note_opened(&uid, &facts, opened.chosen, now, still)?;
            }
            // An empty list usually means that part of the page failed to load. Leave it to a
            // later visit or the backfill.
            if related.is_empty() {
                return Ok(());
            }
            store_related(&st, source, related, &tags, now)
        })
        .await;
        if let Err(err) = result {
            tracing::debug!(error = %err, "Could not store what was opened");
        }
    });
}

fn store_related(
    state: &AppState,
    source: Row,
    related: Vec<Row>,
    tags: &[String],
    now: i64,
) -> ApiResult<()> {
    let source_id = source.video_id.clone();
    let ids: Vec<String> = related.iter().map(|r| r.video_id.clone()).collect();
    let mut videos = related;
    videos.push(source);
    state
        .tube
        .cache
        .store_related(&source_id, &ids, tags, &videos, now)?;
    Ok(())
}

/// Drops rejected videos from a watch page's related list and picks what autoplay should play
/// next. Playback waits for this answer, so it only uses a taste already in memory, however
/// old, and brings it up to date afterwards. Leaves the list as it is when anything fails.
pub async fn personalize_related(
    state: &Arc<AppState>,
    user_id: &str,
    related: Vec<TubeVideoSummary>,
) -> (Vec<TubeVideoSummary>, Option<String>) {
    if related.is_empty() {
        return (related, None);
    }
    let ids: Vec<String> = related.iter().map(|v| v.video_id.clone()).collect();
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let rejected = blocking(move || st.tube.account.rejected_among(&uid, &ids))
        .await
        .unwrap_or_default();
    let mut related = related;
    related.retain(|v| !rejected.contains(&v.video_id));

    let taste = state.tube.for_you.latest_taste(user_id);
    if !taste.as_ref().is_some_and(|(_, fresh)| *fresh) {
        spawn_learn(state, user_id);
    }
    let pick = taste
        .filter(|(taste, _)| taste.report.up_next)
        .and_then(|(taste, _)| {
            let now = now_unix();
            let playable: Vec<(usize, VideoFacts)> = related
                .iter()
                .enumerate()
                .filter(|(_, v)| !v.completed && v.kind != TubeVideoKind::Upcoming)
                .map(|(place, v)| (place, VideoFacts::from(&row_from_summary(v, now))))
                .collect();
            taste.up_next(&playable)
        });
    (related, pick)
}

// ---------------------------------------------------------------------------------------------
// Backfill
// ---------------------------------------------------------------------------------------------

/// Fetches related lists for a few recently enjoyed videos that have none yet, so people with
/// existing history get suggestions without having to watch everything again. One run at a
/// time for the whole server, in the paced background lane.
fn spawn_backfill(state: &Arc<AppState>, user_id: &str, enjoyed: &[String]) {
    let tube = &state.tube;
    if state.config.demo_mode
        || enjoyed.is_empty()
        || tube.engine.player_under_pressure()
        || !tube.for_you.may_backfill(user_id)
        || tube.for_you.backfill_running.swap(true, Ordering::AcqRel)
    {
        return;
    }
    let recent: Vec<String> = enjoyed.iter().take(BACKFILL_FROM_LATEST).cloned().collect();
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let forgets = tube.for_you.forgets(user_id);
    tokio::spawn(async move {
        // Contained, so a crash still clears `backfill_running` below.
        let run = backfill(&st, &uid, forgets, recent);
        match contain("related list backfill", run).await {
            None | Some(Ok(0)) => {}
            Some(Ok(lists)) => {
                tracing::debug!(lists, "Fetched related lists for earlier videos");
                st.tube.for_you.outdated(&uid);
            }
            Some(Err(err)) => tracing::debug!(error = %err, "Related list backfill stopped"),
        }
        st.tube
            .for_you
            .backfill_running
            .store(false, Ordering::Release);
    });
}

/// Returns how many videos this person now has a related list for.
async fn backfill(
    state: &Arc<AppState>,
    user_id: &str,
    forgets: u64,
    recent: Vec<String>,
) -> ApiResult<usize> {
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let missing = blocking(move || {
        let history = st.tube.account.taste_history(&uid, now_unix())?;
        let not_stored: HashSet<String> = st
            .tube
            .cache
            .without_related(&recent)?
            .into_iter()
            .collect();
        // Asks YouTube even when someone else's visit already brought the list in: otherwise how
        // soon it counts, or that it does while YouTube is refusing, would tell on them.
        Ok(recent
            .into_iter()
            .filter(|id| {
                if history.knows_related(id) {
                    not_stored.contains(id)
                } else {
                    !history.looked_up(id)
                }
            })
            .take(BACKFILL_PER_RUN)
            .collect::<Vec<_>>())
    })
    .await?;
    let mut lists = 0;
    for id in missing {
        if state.tube.is_shutting_down() || state.tube.engine.player_under_pressure() {
            break;
        }
        let related = match state.tube.engine.related_in_background(&id).await {
            Ok(related) => related,
            Err(
                YouTubeError::BotCheck(_) | YouTubeError::RateLimited(_) | YouTubeError::Network(_),
            ) => break,
            // Gone or private: store an empty list so it is not asked for again.
            Err(_) => Vec::new(),
        };
        let found = !related.is_empty();
        lists += usize::from(found);
        let st = Arc::clone(state);
        let uid = user_id.to_string();
        blocking(move || {
            let now = now_unix();
            let rows: Vec<Row> = related.iter().map(|v| row_from_summary(v, now)).collect();
            let ids: Vec<String> = rows.iter().map(|r| r.video_id.clone()).collect();
            st.tube.cache.store_related(&id, &ids, &[], &rows, now)?;
            let still = || st.tube.for_you.forgets(&uid) == forgets;
            st.tube.account.note_related(&uid, &id, found, now, still)
        })
        .await?;
    }
    Ok(lists)
}

/// Demo mode has no upstream: give the cache the demo catalogue and its related lists.
pub fn seed_demo(cache: &super::cache::TubeCache, crypto: &crate::crypto::Crypto) -> ApiResult<()> {
    let now = now_unix();
    let videos = demo::demo_videos(crypto);
    let rows: Vec<Row> = videos.iter().map(|v| row_from_summary(v, now)).collect();
    for video in &videos {
        let related: Vec<String> = demo::demo_related(crypto, &video.video_id)
            .into_iter()
            .map(|v| v.video_id)
            .collect();
        cache.store_related(&video.video_id, &related, &[], &rows, now)?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Deserialize)]
pub struct ForYouQuery {
    #[serde(default)]
    cursor: Option<String>,
    /// Any value: ignore the page in memory and choose again.
    #[serde(default)]
    refresh: Option<String>,
}

fn parse_cursor(raw: &str) -> ApiResult<(u64, usize)> {
    raw.split_once('.')
        .and_then(|(page, offset)| Some((page.parse().ok()?, offset.parse().ok()?)))
        .ok_or_else(|| ApiError::BadRequest("Invalid cursor".into()))
}

/// `GET /for-you`
pub async fn for_you_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    Query(query): Query<ForYouQuery>,
) -> ApiResult<Json<TubeForYouResponse>> {
    let cursor = query
        .cursor
        .as_deref()
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(parse_cursor)
        .transpose()?;
    let prefs = prefs_of(&state, &auth.user_id).await?;
    if !prefs.personalize {
        return Ok(Json(TubeForYouResponse {
            stage: TubeTasteStage::Off,
            ..TubeForYouResponse::default()
        }));
    }
    let reusable = if query.refresh.is_some() && cursor.is_none() {
        None
    } else {
        state
            .tube
            .for_you
            .page(&auth.user_id, cursor.map(|(id, _)| id))
    };
    let page = match reusable {
        Some(page) => page,
        // A cursor into a page we no longer hold continues in a new one; the client drops
        // anything it already has.
        None => new_page(&state, &auth.user_id, &prefs).await?,
    };

    let mut offset = cursor.map_or(0, |(_, offset)| offset).min(page.items.len());
    let mut items = Vec::new();
    // Skip ahead when a whole slice was watched or rejected since the page was built.
    while items.is_empty() && offset < page.items.len() {
        let end = (offset + FOR_YOU_PAGE_SIZE).min(page.items.len());
        items = still_wanted(
            &state,
            &auth.user_id,
            &prefs,
            page.items[offset..end].to_vec(),
        )
        .await?;
        offset = end;
    }
    let taste = state.tube.for_you.taste(&auth.user_id);
    Ok(Json(TubeForYouResponse {
        items,
        next_cursor: (offset < page.items.len()).then(|| format!("{}.{offset}", page.id)),
        stage: stage(&prefs, taste.as_deref()),
    }))
}

async fn new_page(state: &Arc<AppState>, user_id: &str, prefs: &TubePrefs) -> ApiResult<Arc<Page>> {
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let learning = is_learning(prefs);
    let prefs = prefs.clone();
    let (page, enjoyed) = blocking(move || {
        let for_you = &st.tube.for_you;
        let epoch = for_you.begin(&uid);
        let id = for_you.next_page.fetch_add(1, Ordering::Relaxed);
        // Read after `begin`, as in `learn_and_keep`.
        if !st.tube.account.get_prefs(&uid)?.prefs.personalize {
            let empty = Page {
                id,
                built: Instant::now(),
                items: Vec::new(),
            };
            return Ok((Arc::new(empty), Vec::new()));
        }
        let learned = learn(&st, &uid)?;
        let page = Arc::new(build_page(&st, &uid, &prefs, &learned, id)?);
        let taste = Arc::new(learned.taste);
        for_you.keep(&uid, epoch, &taste, Some(&page));
        Ok((page, learned.enjoyed))
    })
    .await?;
    if learning {
        spawn_backfill(state, user_id, &enjoyed);
    }
    Ok(page)
}

/// Adds branding and drops anything watched, saved or rejected since the page was built.
async fn still_wanted(
    state: &Arc<AppState>,
    user_id: &str,
    prefs: &TubePrefs,
    items: Vec<TubeForYouItem>,
) -> ApiResult<Vec<TubeForYouItem>> {
    let ids: Vec<String> = items.iter().map(|i| i.video.video_id.clone()).collect();
    let mut reasons = HashMap::new();
    let mut videos = Vec::with_capacity(items.len());
    for item in items {
        reasons.insert(item.video.video_id.clone(), item.reason);
        videos.push(item.video);
    }
    let (videos, _) =
        postprocess_videos(state, user_id, prefs, videos, ListMode::AnnotateOnly).await?;
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let settled = blocking(move || st.tube.account.settled_among(&uid, &ids)).await?;
    Ok(videos
        .into_iter()
        .filter(|v| !v.completed && v.watched_secs.is_none() && !settled.contains(&v.video_id))
        .map(|video| TubeForYouItem {
            reason: reasons.remove(&video.video_id).unwrap_or_default(),
            video,
        })
        .collect())
}

/// `GET /for-you/popular`: videos several other people here finished lately.
pub async fn popular_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
) -> ApiResult<Json<TubePopularResponse>> {
    let prefs = prefs_of(&state, &auth.user_id).await?;
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let videos = blocking(move || {
        let now = now_unix();
        let ids = st.tube.account.popular_ids(&uid, POPULAR_LIMIT, now)?;
        // Titles come from YouTube through the cache, never from another person's history.
        let mut known = st.tube.cache.describe_videos(&ids)?;
        let videos: Vec<TubeVideoSummary> = ids
            .iter()
            .filter_map(|id| known.remove(id))
            .filter(is_suggestible)
            .map(|row| without_date(row.to_summary(&st.crypto, now)))
            .collect();
        if videos.is_empty() && st.config.demo_mode {
            return Ok(demo::demo_trending(&st.crypto)
                .into_iter()
                .take(12)
                .collect());
        }
        Ok(videos)
    })
    .await?;
    let (items, _) =
        postprocess_videos(&state, &auth.user_id, &prefs, videos, ListMode::Filter).await?;
    Ok(Json(TubePopularResponse { items }))
}

/// `POST /for-you/signals`: what was on screen, and "Not interested". JSON, also accepted as
/// `text/plain` from `navigator.sendBeacon`.
pub async fn signals_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    body: Bytes,
) -> ApiResult<Json<Value>> {
    if body.len() > MAX_SIGNALS_BODY_BYTES {
        return Err(ApiError::PayloadTooLarge(
            "Signals body is too large".into(),
        ));
    }
    let req: TubeSignalsRequest = serde_json::from_slice(&body)
        .map_err(|e| ApiError::BadRequest(format!("Invalid signals body: {e}")))?;
    if req.signals.len() > TUBE_MAX_SIGNALS_PER_BATCH {
        return Err(ApiError::BadRequest(format!(
            "At most {TUBE_MAX_SIGNALS_PER_BATCH} signals per request"
        )));
    }
    if req.signals.iter().any(|s| {
        let ids = std::iter::once(&s.video_id).chain(&s.beside);
        ids.into_iter().any(|id| !is_valid_yt_video_id(id))
    }) {
        return Err(ApiError::BadRequest("Invalid YouTube video id".into()));
    }
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    blocking(move || record_signals(&st, &uid, &req)).await?;
    // Nothing about what was recorded: that would tell which videos the shared cache knows, and
    // so what other people here have come across.
    Ok(Json(json!({ "ok": true })))
}

fn record_signals(state: &AppState, user_id: &str, req: &TubeSignalsRequest) -> ApiResult<()> {
    let account = &state.tube.account;
    let forgets = state.tube.for_you.forgets(user_id);
    let prefs = account.get_prefs(user_id)?.prefs;
    let now = now_unix();
    let ids: Vec<String> = req.signals.iter().map(|s| s.video_id.clone()).collect();
    let known = state.tube.cache.describe_videos(&ids)?;
    let mut shown: Vec<(&TubeSignal, VideoFacts)> = Vec::new();
    let mut choices: Vec<(VideoFacts, bool)> = Vec::new();
    for signal in &req.signals {
        let facts = known.get(&signal.video_id).map(VideoFacts::from);
        match signal.kind {
            // Only videos McHub has listed itself; details never come from the client.
            TubeSignalKind::Shown => {
                if let Some(facts) = facts.filter(|_| is_learning(&prefs)) {
                    shown.push((signal, facts));
                }
            }
            // Taking something back is always allowed.
            TubeSignalKind::NotInterested if !prefs.personalize => {}
            TubeSignalKind::NotInterested | TubeSignalKind::UndoNotInterested => {
                let facts = facts.unwrap_or_else(|| VideoFacts {
                    video_id: signal.video_id.clone(),
                    ..VideoFacts::default()
                });
                choices.push((facts, signal.kind == TubeSignalKind::NotInterested));
            }
        }
    }
    let still = || state.tube.for_you.forgets(user_id) == forgets;
    // What they saw comes first: the predictions must not know what they made of it. Losing
    // that only costs a weak hint, so it never gets in the way of what they decided.
    if let Err(err) = record_shown(state, user_id, shown, now, still) {
        tracing::debug!(error = %err, "Could not note what was on screen");
    }
    for (facts, rejected) in &choices {
        account.set_not_interested(user_id, facts, *rejected, now, still)?;
    }
    if !choices.is_empty() {
        state.tube.for_you.outdated(user_id);
    }
    Ok(())
}

fn record_shown(
    state: &AppState,
    user_id: &str,
    mut shown: Vec<(&TubeSignal, VideoFacts)>,
    now: i64,
    still: impl Fn() -> bool,
) -> ApiResult<()> {
    if shown.is_empty() {
        return Ok(());
    }
    add_usual_views(state, shown.iter_mut().map(|(_, facts)| facts))?;
    let Some(taste) = current_taste(state, user_id)? else {
        return Ok(());
    };
    let cards: Vec<ShownCard> = shown
        .into_iter()
        .map(|(signal, facts)| {
            let beside = signal.beside.clone();
            let place = beside
                .as_ref()
                .map(|_| usize::from(signal.place.unwrap_or(0)));
            ShownCard {
                prediction: taste.predict(&facts, place),
                facts,
                beside: beside.unwrap_or_default(),
            }
        })
        .collect();
    state
        .tube
        .account
        .note_shown(user_id, &cards, taste.learned_at(), now, still)?;
    Ok(())
}

/// `GET /for-you/taste`
pub async fn taste_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
) -> ApiResult<Json<TubeTasteStatus>> {
    Ok(Json(taste_status(&state, &auth.user_id).await?))
}

/// `DELETE /for-you/taste`: "Reset my taste".
pub async fn reset_taste_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
) -> ApiResult<Json<TubeTasteStatus>> {
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    blocking(move || {
        st.tube
            .for_you
            .forget_with(&uid, || st.tube.account.reset_taste(&uid, now_unix()))
    })
    .await?;
    Ok(Json(taste_status(&state, &auth.user_id).await?))
}

async fn taste_status(state: &Arc<AppState>, user_id: &str) -> ApiResult<TubeTasteStatus> {
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    let (prefs, taste) = blocking(move || {
        let taste = current_taste(&st, &uid)?;
        Ok((st.tube.account.get_prefs(&uid)?.prefs, taste))
    })
    .await?;
    let report = taste.as_ref().map(|t| t.report).unwrap_or_default();
    Ok(TubeTasteStatus {
        stage: stage(&prefs, taste.as_deref()),
        examples: report.examples,
        up_next: report.up_next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn taste() -> Arc<Taste> {
        Arc::new(Taste::learn(
            Vec::new(),
            &[],
            &HashMap::new(),
            &Default::default(),
            1_800_000_000,
        ))
    }

    fn page(id: u64, videos: usize) -> Arc<Page> {
        Arc::new(Page {
            id,
            built: Instant::now(),
            items: vec![TubeForYouItem::default(); videos],
        })
    }

    #[test]
    fn work_already_running_cannot_restore_what_was_forgotten() {
        let cache = ForYouCache::default();
        let epoch = cache.begin("u1");
        let before = cache.forgets("u1");
        cache.forget_with("u1", || assert_ne!(cache.forgets("u1"), before));
        cache.keep("u1", epoch, &taste(), Some(&page(1, 3)));
        assert!(cache.latest_taste("u1").is_none());
        assert!(cache.page("u1", None).is_none());
        assert!(cache.page("u1", Some(1)).is_none());

        let epoch = cache.begin("u1");
        cache.keep("u1", epoch, &taste(), Some(&page(2, 3)));
        assert!(cache.taste("u1").is_some());
        assert!(cache.page("u1", None).is_some());
        assert!(cache.taste("u2").is_none());
    }

    #[test]
    fn new_evidence_keeps_the_open_page_and_the_old_taste_usable() {
        let cache = ForYouCache::default();
        let epoch = cache.begin("u1");
        cache.keep("u1", epoch, &taste(), Some(&page(7, 3)));
        cache.outdated("u1");
        assert!(cache.taste("u1").is_none(), "learn again before showing it");
        assert!(matches!(cache.latest_taste("u1"), Some((_, false))));
        assert!(cache.page("u1", None).is_none(), "the next visit is new");
        assert!(cache.page("u1", Some(7)).is_some(), "\"Load more\" goes on");
    }

    #[test]
    fn an_empty_page_is_never_reused() {
        let cache = ForYouCache::default();
        let epoch = cache.begin("u1");
        cache.keep("u1", epoch, &taste(), Some(&page(1, 0)));
        assert!(cache.page("u1", None).is_none());
    }

    #[test]
    fn one_background_run_per_person() {
        let cache = ForYouCache::default();
        assert!(cache.start_learning("u1"));
        assert!(!cache.start_learning("u1"));
        cache.forget("u1");
        assert!(!cache.start_learning("u1"), "still running");
        assert!(cache.start_learning("u2"));
        cache.done_learning("u1");
        assert!(cache.start_learning("u1"));
    }

    #[test]
    fn rough_dates_do_not_record_when_the_list_was_loaded() {
        const DAY: i64 = 86_400;
        for (text, days, unit) in [
            ("2 years ago", 730, 365 * DAY),
            ("5 months ago", 150, 30 * DAY),
            ("3 days ago", 3, DAY),
            ("5 hours ago", 0, 3_600),
        ] {
            let now = 1_800_000_123;
            let at = rough_date(text, now).unwrap();
            assert_eq!(at % unit, 0, "{text}");
            assert!((now - at) / DAY >= days && now - at < (days + 1) * DAY + unit);
        }
        assert_eq!(rough_date("Streamed live", 1_800_000_123), None);
    }
}
