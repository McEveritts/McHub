//! "For you": the personal page, autoplay picks and the "Popular on this server" list.
//!
//! [`super::signals`] stores what a person did, [`super::taste`] turns it into a ranking, and
//! this module gathers candidates, keeps short-lived results in memory and serves them.
//!
//! Learned weights are never written to disk. They live here for a few minutes and are dropped
//! as soon as the person clears history, resets, or changes their preferences.

use super::cache::FeedVideoRow as Row;
use super::feed::approx_published_from_text;
use super::filters::{filter_videos, CompiledTubeFilters};
use super::routes::{postprocess_videos, ListMode};
use super::service::{blocking, TubeAuthUser};
use super::signals::{is_learning, TasteHistory};
use super::taste::{Candidate, EventKind, Taste, VideoFacts};
use super::{demo, iso_to_unix, normalize_stored_img_url, now_unix};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::Json;
use mchub_models::{
    is_valid_yt_video_id, TubeForYouItem, TubeForYouResponse, TubePopularResponse, TubePrefs,
    TubeSignalKind, TubeSignalsRequest, TubeTasteStage, TubeTasteStatus, TubeVideoKind,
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
    last_used: Option<Instant>,
    taste: Option<(Instant, Arc<Taste>)>,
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
            last_used: Some(Instant::now()),
            backfilled: person.backfilled,
            ..Person::default()
        };
    }

    /// New evidence arrived: relearn next time, but let the open page finish.
    fn outdated(&self, user_id: &str) {
        if let Some(person) = self.lock().get_mut(user_id) {
            person.epoch += 1;
            person.taste = None;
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
            person.taste = Some((Instant::now(), Arc::clone(taste)));
            if let Some(page) = page {
                person.page = Some(Arc::clone(page));
                person.page_outdated = false;
            }
        }
    }

    fn taste(&self, user_id: &str) -> Option<Arc<Taste>> {
        self.lock()
            .get(user_id)?
            .taste
            .as_ref()
            .filter(|(at, _)| at.elapsed() < REUSE_FOR)
            .map(|(_, taste)| Arc::clone(taste))
    }

    /// The page a cursor points into, or (without one) the current page if still good.
    fn page(&self, user_id: &str, id: Option<u64>) -> Option<Arc<Page>> {
        let people = self.lock();
        let person = people.get(user_id)?;
        let page = person.page.as_ref()?;
        let usable = match id {
            Some(id) => page.id == id,
            None => !person.page_outdated && page.built.elapsed() < REUSE_FOR,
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
    let history = state.tube.account.taste_history(user_id)?;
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
    let source_ids: Vec<String> = sources.iter().map(|(_, _, id)| id.to_string()).collect();
    let youtube = state.tube.cache.youtube_facts(&source_ids)?;
    let taste = Taste::learn(events, &history.subscriptions, &youtube, now);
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

/// Videos worth ranking: recent uploads from followed and favourite channels, videos YouTube
/// relates to what this person enjoyed, and others from the channels it relates to those.
fn candidates(state: &AppState, learned: &Learned) -> ApiResult<Vec<Row>> {
    let cache = &state.tube.cache;
    let followed: Vec<String> = learned.history.subscriptions.keys().cloned().collect();
    let favourites = learned.taste.favourite_channels(60);
    let neighbours = learned.taste.similar_channels(60);
    let mut rows = Vec::new();
    // Favourites get their own query so a busy feed cannot crowd them out.
    rows.extend(cache.feed_page(&favourites, None, 200)?.rows);
    rows.extend(cache.feed_page(&followed, None, 200)?.rows);
    rows.extend(cache.known_channel_videos(&favourites, 200)?);
    rows.extend(cache.known_channel_videos(&followed, 100)?);
    rows.extend(cache.known_channel_videos(&neighbours, 200)?);
    rows.extend(
        cache
            .describe_videos(&learned.taste.similar_ids(500))?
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
    rows.retain(|r| {
        !history.is_settled(&r.video_id) && history.passed_over(&r.video_id) < GIVE_UP_AFTER_SHOWN
    });
    let ids: Vec<String> = rows.iter().map(|r| r.video_id.clone()).collect();
    let watched = state.tube.account.get_watched_map(user_id, &ids)?;
    rows.retain(|r| !watched.contains_key(&r.video_id));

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
            video: videos[pick.index].clone(),
            reason: pick.reason,
        })
        .collect();
    Ok(Page {
        id,
        built: Instant::now(),
        items,
    })
}

/// This person's taste, from memory or worked out now.
async fn current_taste(state: &Arc<AppState>, user_id: &str) -> ApiResult<Arc<Taste>> {
    if let Some(taste) = state.tube.for_you.taste(user_id) {
        return Ok(taste);
    }
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    blocking(move || {
        let epoch = st.tube.for_you.begin(&uid);
        let taste = Arc::new(learn(&st, &uid)?.taste);
        st.tube.for_you.keep(&uid, epoch, &taste, None);
        Ok(taste)
    })
    .await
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

fn row_from_summary(video: &TubeVideoSummary, now: i64) -> Row {
    let published_at = video
        .published_at
        .as_deref()
        .and_then(iso_to_unix)
        .or_else(|| approx_published_from_text(video.published_text.as_deref()?, now));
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

/// Notes that this person opened a video and stores what YouTube says about it: its related
/// list and tags. Runs in the background: playback never waits for it, and a failure only
/// costs one hint.
pub fn remember_opened(
    state: &Arc<AppState>,
    user_id: &str,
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
            let facts = VideoFacts::from(&source);
            st.tube.account.note_opened(&uid, &facts, now)?;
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
/// next. Leaves the list as it is when anything fails.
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

    let taste = match current_taste(state, user_id).await {
        Ok(taste) => taste,
        Err(err) => {
            tracing::debug!(error = %err, "No autoplay pick");
            return (related, None);
        }
    };
    if !taste.report.up_next {
        return (related, None);
    }
    let now = now_unix();
    let mut playable: Vec<VideoFacts> = related
        .iter()
        .filter(|v| !v.completed && v.kind != TubeVideoKind::Upcoming)
        .map(|v| VideoFacts::from(&row_from_summary(v, now)))
        .collect();
    let st = Arc::clone(state);
    let pick = blocking(move || {
        add_usual_views(&st, playable.iter_mut())?;
        Ok(taste.up_next(&playable))
    })
    .await
    .unwrap_or_default();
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
    tokio::spawn(async move {
        match backfill(&st, recent).await {
            Ok(0) => {}
            Ok(stored) => {
                tracing::debug!(stored, "Fetched related lists for earlier videos");
                st.tube.for_you.outdated(&uid);
            }
            Err(err) => tracing::debug!(error = %err, "Related list backfill stopped"),
        }
        st.tube
            .for_you
            .backfill_running
            .store(false, Ordering::Release);
    });
}

async fn backfill(state: &Arc<AppState>, recent: Vec<String>) -> ApiResult<usize> {
    let st = Arc::clone(state);
    let missing = blocking(move || st.tube.cache.without_related(&recent)).await?;
    let mut stored = 0;
    for id in missing.into_iter().take(BACKFILL_PER_RUN) {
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
        stored += usize::from(!related.is_empty());
        let st = Arc::clone(state);
        blocking(move || {
            let now = now_unix();
            let rows: Vec<Row> = related.iter().map(|v| row_from_summary(v, now)).collect();
            let ids: Vec<String> = rows.iter().map(|r| r.video_id.clone()).collect();
            st.tube.cache.store_related(&id, &ids, &[], &rows, now)
        })
        .await?;
    }
    Ok(stored)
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

/// Adds branding and drops anything watched or rejected since the page was built.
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
    let rejected = blocking(move || st.tube.account.rejected_among(&uid, &ids)).await?;
    Ok(videos
        .into_iter()
        .filter(|v| !v.completed && v.watched_secs.is_none() && !rejected.contains(&v.video_id))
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
            .map(|row| row.to_summary(&st.crypto, now))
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
    if req
        .signals
        .iter()
        .any(|s| !is_valid_yt_video_id(&s.video_id))
    {
        return Err(ApiError::BadRequest("Invalid YouTube video id".into()));
    }
    let st = Arc::clone(&state);
    let uid = auth.user_id.clone();
    let (recorded, relearn) = blocking(move || record_signals(&st, &uid, &req)).await?;
    if relearn {
        state.tube.for_you.outdated(&auth.user_id);
    }
    Ok(Json(json!({ "recorded": recorded })))
}

fn record_signals(
    state: &AppState,
    user_id: &str,
    req: &TubeSignalsRequest,
) -> ApiResult<(usize, bool)> {
    let account = &state.tube.account;
    let prefs = account.get_prefs(user_id)?.prefs;
    if !prefs.personalize {
        return Ok((0, false));
    }
    let now = now_unix();
    let ids: Vec<String> = req.signals.iter().map(|s| s.video_id.clone()).collect();
    let known = state.tube.cache.describe_videos(&ids)?;
    let mut shown: HashMap<&str, VideoFacts> = HashMap::new();
    let (mut recorded, mut relearn) = (0, false);
    for signal in &req.signals {
        let facts = known.get(&signal.video_id).map(VideoFacts::from);
        match signal.kind {
            // Only videos McHub has listed itself; details never come from the client.
            TubeSignalKind::Shown => {
                if let Some(facts) = facts.filter(|_| is_learning(&prefs)) {
                    shown.insert(&signal.video_id, facts);
                }
            }
            TubeSignalKind::NotInterested | TubeSignalKind::UndoNotInterested => {
                let facts = facts.unwrap_or_else(|| VideoFacts {
                    video_id: signal.video_id.clone(),
                    ..VideoFacts::default()
                });
                let rejected = signal.kind == TubeSignalKind::NotInterested;
                account.set_not_interested(user_id, &facts, rejected, now)?;
                recorded += 1;
                relearn = true;
            }
        }
    }
    let shown: Vec<VideoFacts> = shown.into_values().collect();
    recorded += account.note_shown(user_id, &shown, now)?;
    Ok((recorded, relearn))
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
    blocking(move || st.tube.account.reset_taste(&uid, now_unix())).await?;
    state.tube.for_you.forget(&auth.user_id);
    Ok(Json(taste_status(&state, &auth.user_id).await?))
}

async fn taste_status(state: &Arc<AppState>, user_id: &str) -> ApiResult<TubeTasteStatus> {
    let prefs = prefs_of(state, user_id).await?;
    if !prefs.personalize {
        return Ok(TubeTasteStatus {
            stage: TubeTasteStage::Off,
            ..TubeTasteStatus::default()
        });
    }
    let taste = current_taste(state, user_id).await?;
    Ok(TubeTasteStatus {
        stage: stage(&prefs, Some(&taste)),
        examples: taste.report.examples,
        up_next: taste.report.up_next,
    })
}
