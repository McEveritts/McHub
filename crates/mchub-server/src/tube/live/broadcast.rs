//! One broadcast, however many people watch it: its URLs, its timeline and its segments.
//!
//! While somebody watches, a single task (the tracker) follows the broadcast. It asks for the
//! first bytes of the segment that does not exist yet, YouTube answers the moment it does, and
//! those bytes say where the segment starts and ends. That one small request per segment is all
//! the polling there is; viewers only ever read what the tracker published.

use super::origin::{Answer, Origin, Part, Representation, Source};
use crate::tube::hls::finished;
use crate::tube::lock;
use crate::tube::media_cache::{Intent, MediaCache, MediaFetchError, SharedBody, Upstream};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::stream::BoxStream;
use futures::StreamExt;
use mchub_youtube::live::{
    caption_segment_to_vtt, even_stretch, segment_timing, Appended, LiveClock, LiveManifest,
    LiveTimeline, SegmentTiming,
};
use mchub_youtube::{ClientProfile, MediaFormat, SingleFlight, YouTubeError};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{watch, Semaphore};
use tokio::task::AbortHandle;
use tokio::time::Instant;

/// How far viewers can rewind where the broadcaster allows it.
const REWIND_SECS: u64 = 4 * 3600;
/// The part of that whose exact segment lengths YouTube's HLS playlist lists.
const HLS_WINDOW_SECS: u64 = 3600;
/// How far back YouTube serves segments when the player does not say.
const SERVED_SECS: u64 = 12 * 3600;
/// Segments listed when the broadcaster switched rewinding off, as in YouTube's own playlist.
const NO_REWIND_SEGMENTS: u64 = 6;
const MIN_DELAY_MS: u64 = 5_000;
/// Shaka begins with the segment this far before the position it starts at.
const SHAKA_TOLERANCE_MS: u64 = 2_000;
/// The tracker stops this long after the last request of a viewer. Players in a background tab
/// may only get to run once a minute.
const IDLE: Duration = Duration::from_secs(120);
/// The same after a look at a broadcast that nobody opened yet, but may in a moment.
const GLANCE_IDLE: Duration = Duration::from_secs(20);
/// How long a manifest request waits for the first look at a broadcast.
const READY_TIMEOUT: Duration = Duration::from_secs(15);
const PROBE_TIMEOUT: Duration = Duration::from_secs(6);
/// The header of a segment ends well before this; some codecs need more.
const PROBE_BYTES: u64 = 1_500;
const MAX_PROBE_BYTES: u64 = 24 * 1024;
/// Lookups the first viewer waits for when the playlist is no help.
const QUICK_PROBES: u32 = 12;
/// Probes spent on finding irregular segments more than an hour back.
const BACKFILL_PROBES: u32 = 48;
/// The same for a recording, whose viewers read the manifest only once.
const RECORDING_PROBES: u32 = 64;
/// URLs are renewed this long before they expire.
const RENEW_BEFORE_SECS: i64 = 10 * 60;
/// After a failed renewal the player is not asked again for this long.
const RENEW_PAUSE: Duration = Duration::from_secs(30);
/// Renewals within [`REFUSED_SPAN`] because YouTube refused URLs before their time. The first
/// may bring a new session and the second another client; a third would change nothing.
const REFUSED_RENEWALS: usize = 2;
const REFUSED_SPAN: Duration = Duration::from_secs(60);
/// The tracker waits this long after YouTube refused it.
const REFUSED_PAUSE: Duration = Duration::from_secs(10);
/// Attempts at one segment before a viewer sees an error.
const SEGMENT_ATTEMPTS: u32 = 3;
/// The tracker looks at the broadcast anew when it is this many segments behind.
const FAR_BEHIND: u64 = 20;
const MAX_CAPTION_BYTES: usize = 512 * 1024;

pub const CAPTION_MIME: &str = "text/vtt; charset=utf-8";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Phase {
    /// Nobody is watching.
    Idle,
    /// The tracker is taking its first look.
    Starting,
    Ready,
    Failed(MediaFetchError),
}

/// What the tracker published.
struct View {
    phase: Phase,
    timeline: Option<LiveTimeline>,
    /// Length of an ordinary segment.
    segment_ms: u64,
    /// Wall clock at media time zero.
    epoch: DateTime<Utc>,
    /// When the newest segment was listed.
    listed_at: Instant,
    /// Nothing more will come.
    ended: bool,
    /// The timeline was begun while the broadcast was on air, so it may lack most of what the
    /// recording has.
    seen_on_air: bool,
    /// Somebody opened the broadcast since the tracker started.
    opened: bool,
    /// Unix time media time started over; players that joined earlier have to reload.
    restarted_at: i64,
}

struct Activity {
    last_seen: Instant,
    /// The tracker goes on until then.
    wanted_until: Instant,
    tracker: Option<AbortHandle>,
    /// Number of the newest tracker.
    trackers: u64,
}

pub struct Broadcast {
    pub video_id: String,
    /// See [`Source::run`].
    pub run: String,
    origin: Arc<dyn Origin>,
    media: MediaCache,
    /// The current URLs and how often they were renewed.
    source: RwLock<(u64, Arc<Source>)>,
    renewals: SingleFlight<u64, Result<(), MediaFetchError>>,
    renewal_failed: Mutex<Option<Instant>>,
    /// The latest renewals that a refusal caused.
    refused_renewals: Mutex<Vec<Instant>>,
    view: watch::Sender<View>,
    activity: Mutex<Activity>,
    probe_bytes: AtomicU64,
}

/// What a viewer is told about a broadcast that has been looked at.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Outlook {
    pub ended: bool,
    pub window_ms: u64,
    pub segment_ms: u64,
    pub epoch: DateTime<Utc>,
}

/// Clears the tracker's traces however it ends, unless a newer one has taken over: a stopped
/// task goes away a moment after it was told to.
struct Tracking<'a> {
    broadcast: &'a Broadcast,
    number: u64,
}

impl Drop for Tracking<'_> {
    fn drop(&mut self) {
        let mut activity = lock(&self.broadcast.activity);
        if activity.trackers != self.number {
            return;
        }
        activity.tracker = None;
        self.broadcast.view.send_if_modified(|view| {
            let stop = !matches!(view.phase, Phase::Failed(_)) && !view.ended;
            if stop {
                view.phase = Phase::Idle;
                view.timeline = None;
            }
            stop
        });
    }
}

/// How far behind the newest segment playback stays: three segments, so one that is late does not
/// stop anybody, and half a one more, so playback starts in the middle of a segment. On the edge
/// between two the player would have to load both before it shows anything.
pub fn delay_ms(segment_ms: u64) -> u64 {
    (segment_ms * 7 / 2).max(MIN_DELAY_MS)
}

/// How far back the manifest of a broadcast reaches.
pub fn window_ms(source: &Source, segment_ms: u64) -> u64 {
    let facts = &source.facts;
    if !facts.on_air {
        u64::MAX
    } else if facts.dvr {
        served_secs(source).min(REWIND_SECS) * 1000
    } else {
        // Half a segment more, so rounding cannot cost a whole one.
        segment_ms * NO_REWIND_SEGMENTS + segment_ms / 2
    }
}

fn served_secs(source: &Source) -> u64 {
    match source.facts.max_dvr_secs {
        0 => SERVED_SECS,
        secs => secs,
    }
}

impl Broadcast {
    pub fn new(
        video_id: &str,
        source: Source,
        origin: Arc<dyn Origin>,
        media: MediaCache,
    ) -> Arc<Self> {
        Arc::new(Self {
            video_id: video_id.to_string(),
            run: source.run.clone(),
            origin,
            media,
            renewals: SingleFlight::new(),
            renewal_failed: Mutex::new(None),
            refused_renewals: Mutex::default(),
            view: watch::Sender::new(View {
                phase: Phase::Idle,
                timeline: None,
                segment_ms: source.segment_ms(),
                epoch: Utc::now(),
                listed_at: Instant::now(),
                ended: false,
                seen_on_air: false,
                opened: false,
                restarted_at: 0,
            }),
            source: RwLock::new((0, Arc::new(source))),
            activity: Mutex::new(Activity {
                last_seen: Instant::now(),
                wanted_until: Instant::now(),
                tracker: None,
                trackers: 0,
            }),
            probe_bytes: AtomicU64::new(PROBE_BYTES),
        })
    }

    pub fn source(&self) -> Arc<Source> {
        self.current().1
    }

    fn current(&self) -> (u64, Arc<Source>) {
        let current = self.source.read().unwrap_or_else(|e| e.into_inner());
        (current.0, Arc::clone(&current.1))
    }

    /// Takes over the URLs of a newer extraction of the same run.
    pub fn offer(self: &Arc<Self>, source: Source) {
        let mut current = self.source.write().unwrap_or_else(|e| e.into_inner());
        if source.expires_at > current.1.expires_at {
            *current = (current.0 + 1, Arc::new(source));
            *lock(&self.renewal_failed) = None;
        }
        let finished = !current.1.facts.on_air;
        drop(current);
        if finished && self.view.borrow().seen_on_air {
            // The next viewer watches a recording, which has a longer timeline. The tracker may
            // have noticed the end before, with a source of its own.
            self.stop();
            self.view.send_modify(|view| {
                view.phase = Phase::Idle;
                view.ended = false;
                view.seen_on_air = false;
            });
        }
    }

    pub fn stop(&self) {
        let mut activity = lock(&self.activity);
        if let Some(tracker) = activity.tracker.take() {
            tracker.abort();
            // It must not clear what the next one builds on.
            activity.trackers += 1;
        }
    }

    /// Time since a viewer last asked for anything.
    pub fn idle_for(&self) -> Duration {
        lock(&self.activity).last_seen.elapsed()
    }

    /// Notes that somebody watches and makes sure the broadcast is being followed.
    pub fn watch(self: &Arc<Self>) {
        self.follow_for(IDLE);
        self.view
            .send_if_modified(|view| !std::mem::replace(&mut view.opened, true));
    }

    /// Looks at a broadcast that somebody may open in a moment. Whoever does then gets the
    /// manifest at once. Its segments are not worth fetching for a guess.
    pub async fn glance(self: &Arc<Self>) {
        self.follow_for(GLANCE_IDLE);
        let _ = self.ready().await;
    }

    fn follow_for(self: &Arc<Self>, time: Duration) {
        let mut activity = lock(&self.activity);
        activity.last_seen = Instant::now();
        activity.wanted_until = activity.wanted_until.max(activity.last_seen + time);
        let settled = {
            let view = self.view.borrow();
            view.ended && view.phase == Phase::Ready
        };
        if activity.tracker.is_some() || settled {
            return;
        }
        self.view.send_modify(|view| {
            view.phase = Phase::Starting;
            view.opened = false;
        });
        activity.trackers += 1;
        let number = activity.trackers;
        let me = Arc::clone(self);
        let task = tokio::spawn(async move {
            let _tracking = Tracking {
                broadcast: &me,
                number,
            };
            me.track().await;
        });
        activity.tracker = Some(task.abort_handle());
    }

    /// Waits until there is a timeline.
    async fn ready(&self) -> Result<(), MediaFetchError> {
        let mut view = self.view.subscribe();
        let settled = async {
            let settled = |v: &View| matches!(v.phase, Phase::Ready | Phase::Failed(_));
            match view.wait_for(settled).await.map(|v| v.phase.clone()) {
                Ok(Phase::Failed(err)) => Err(err),
                _ => Ok(()),
            }
        };
        tokio::time::timeout(READY_TIMEOUT, settled)
            .await
            .unwrap_or_else(|_| {
                Err(MediaFetchError::Upstream(
                    "YouTube did not describe the broadcast in time".into(),
                ))
            })
    }

    /// `None` until the broadcast has been looked at.
    pub fn outlook(&self) -> Option<Outlook> {
        let view = self.view.borrow();
        let timeline = view.timeline.as_ref()?;
        let first = timeline.window_start(window_ms(&self.source(), view.segment_ms));
        Some(Outlook {
            ended: view.ended,
            window_ms: timeline.end_ms() - timeline.start_of(first)?,
            segment_ms: view.segment_ms,
            epoch: view.epoch,
        })
    }

    /// The DASH manifest for a viewer who joined at `joined_at` (Unix time). A `recording`
    /// starts at zero; whoever saw the broadcast live keeps its clock. `from_ms`: a player that
    /// has loaded it asks again, see [`LiveManifest::from_ms`].
    pub async fn manifest(
        self: &Arc<Self>,
        joined_at: i64,
        recording: bool,
        from_ms: Option<u64>,
    ) -> Result<String, MediaFetchError> {
        self.watch();
        self.ready().await?;
        let source = self.source();
        let view = self.view.borrow();
        if view.restarted_at > joined_at {
            return Err(MediaFetchError::Expired);
        }
        let Some(timeline) = view.timeline.as_ref() else {
            return Err(MediaFetchError::Upstream("the broadcast is idle".into()));
        };
        let mut window_ms = window_ms(&source, view.segment_ms);
        let clock = if view.ended {
            let zero_ms = if recording { timeline.start_ms() } else { 0 };
            LiveClock::Ended {
                zero_ms: from_ms.unwrap_or(zero_ms),
            }
        } else {
            // The player may know of the end a moment before the tracker does.
            window_ms = window_ms.min(REWIND_SECS * 1000);
            LiveClock::OnAir {
                epoch: view.epoch,
                now: Utc::now(),
                delay_ms: delay_ms(view.segment_ms),
                refresh_ms: refresh_ms(view.segment_ms, view.listed_at.elapsed()),
            }
        };
        Ok(LiveManifest {
            timeline,
            window_ms,
            from_ms,
            video: &source.formats.video,
            audio: &source.formats.audio,
            captions: &source.facts.captions,
            clock,
        }
        .to_xml())
    }

    // -----------------------------------------------------------------------------------------
    // Segments
    // -----------------------------------------------------------------------------------------

    /// One segment for a viewer, and the next one on its way.
    pub async fn segment(
        self: &Arc<Self>,
        representation: &str,
        seq: u64,
    ) -> Result<Arc<SharedBody>, MediaFetchError> {
        self.watch();
        self.ready().await?;
        let (newest, reach) = {
            let view = self.view.borrow();
            let newest = view.timeline.as_ref().map_or(0, LiveTimeline::newest_seq);
            // One that is about to exist is held by YouTube until it does.
            (newest, if view.ended { newest } else { newest + 1 })
        };
        let source = self.source();
        let served = served_secs(&source) * 1000 / source.segment_ms();
        if seq > reach + 1 || seq + served < newest {
            return Err(MediaFetchError::NotFound);
        }
        let body = self.open(representation, seq, Intent::Play).await?;
        let next = seq + 1;
        if next <= reach && self.media.peek(&self.key(representation, next)).is_none() {
            let me = Arc::clone(self);
            let representation = representation.to_string();
            tokio::spawn(async move { me.open(&representation, next, Intent::Warm).await });
        }
        Ok(body)
    }

    fn key(&self, representation: &str, seq: u64) -> String {
        format!("live:{}:{}:{representation}:{seq}", self.video_id, self.run)
    }

    async fn open(
        self: &Arc<Self>,
        representation: &str,
        seq: u64,
        intent: Intent,
    ) -> Result<Arc<SharedBody>, MediaFetchError> {
        let me = Arc::clone(self);
        let id = representation.to_string();
        self.media
            .open(&self.key(representation, seq), intent, move || async move {
                me.fetch(&id, seq).await
            })
            .await
    }

    /// Fetches what a player that opens the broadcast now asks for first, as far as there are
    /// free `slots` for it.
    pub async fn warm(self: &Arc<Self>, slots: &Semaphore) {
        self.watch();
        if self.ready().await.is_err() {
            return;
        }
        let first = {
            let view = self.view.borrow();
            let Some(timeline) = view.timeline.as_ref() else {
                return;
            };
            if view.ended {
                timeline.first_seq()
            } else {
                let behind = delay_ms(view.segment_ms) + SHAKA_TOLERANCE_MS;
                timeline.seq_at(timeline.end_ms().saturating_sub(behind))
            }
        };
        let source = self.source();
        let segments = first_representations(&source)
            .into_iter()
            .flat_map(|id| [(id.clone(), first), (id, first + 1)]);
        let opened = segments.map(|(id, seq)| async move {
            let Ok(_slot) = slots.try_acquire() else {
                return;
            };
            let fetched = async {
                let body = self.open(&id, seq, Intent::Warm).await?;
                finished(&body).await
            };
            if let Err(err) = fetched.await {
                tracing::debug!(video_id = %self.video_id, seq, error = %err, "live warm-up failed");
            }
        });
        futures::future::join_all(opened).await;
    }

    async fn fetch(self: Arc<Self>, id: &str, seq: u64) -> Result<Upstream, MediaFetchError> {
        let is_caption = matches!(
            self.source().representation(id),
            Some(Representation::Caption(_))
        );
        let mut attempt = 1;
        let answer = loop {
            match self.request(id, seq, Part::From(0)).await {
                Err(MediaFetchError::Upstream(_)) if attempt < SEGMENT_ATTEMPTS => {
                    tokio::time::sleep(Duration::from_millis(250) * attempt).await;
                    attempt += 1;
                }
                other => break other?,
            }
        };
        if answer.len == Some(0) {
            return Err(MediaFetchError::NotFound);
        }
        let len = answer.len;
        let body = Resumable {
            broadcast: self,
            id: id.to_string(),
            seq,
            len,
            received: 0,
            attempts: 1,
            body: answer.body,
        }
        .into_stream();
        if !is_caption {
            return Ok(Upstream {
                len,
                content_type: None,
                body,
            });
        }
        let segment = collect(body, MAX_CAPTION_BYTES).await?;
        let vtt = caption_segment_to_vtt(&segment)
            .ok_or_else(|| MediaFetchError::Upstream("unreadable caption segment".into()))?;
        let vtt = Bytes::from(vtt);
        Ok(Upstream {
            len: Some(vtt.len() as u64),
            content_type: None,
            body: futures::stream::iter([Ok(vtt)]).boxed(),
        })
    }

    /// Asks for part of a segment, renewing the URLs once when YouTube refuses them.
    async fn request(
        self: &Arc<Self>,
        id: &str,
        seq: u64,
        part: Part,
    ) -> Result<Answer, MediaFetchError> {
        self.with_renewal(|source| {
            let url = match source.representation(id)? {
                Representation::Media(format) => format.url.clone(),
                Representation::Caption(caption) => caption.url.clone(),
            };
            Some((url, Some(seq), part))
        })
        .await
    }

    async fn with_renewal(
        self: &Arc<Self>,
        wanted: impl Fn(&Source) -> Option<(String, Option<u64>, Part)>,
    ) -> Result<Answer, MediaFetchError> {
        let mut renewed = false;
        loop {
            let (generation, source) = self.current();
            let (url, seq, part) = wanted(&source).ok_or(MediaFetchError::NotFound)?;
            let profile: &ClientProfile = &source.profile;
            let answer = self.origin.get(&url, profile, seq, part).await?;
            return match answer.status {
                204 | 404 | 416 => Err(MediaFetchError::NotFound),
                200..=299 => Ok(answer),
                403 | 410 if !renewed => {
                    renewed = true;
                    self.origin.refused(&self.video_id, &source, &url);
                    self.renew(generation, true).await?;
                    continue;
                }
                403 | 410 => Err(MediaFetchError::Expired),
                429 => Err(MediaFetchError::RateLimited),
                status => Err(MediaFetchError::Upstream(format!(
                    "live segment request failed (HTTP {status})"
                ))),
            };
        }
    }

    // -----------------------------------------------------------------------------------------
    // Renewal
    // -----------------------------------------------------------------------------------------

    /// Replaces the URLs of `generation`. Everybody who runs into the same expired URLs shares
    /// one player call. `refused`: YouTube would not have the old ones.
    async fn renew(
        self: &Arc<Self>,
        generation: u64,
        refused: bool,
    ) -> Result<(), MediaFetchError> {
        let me = Arc::clone(self);
        self.renewals
            .run(generation, move || async move {
                if me.current().0 != generation {
                    return Ok(());
                }
                let paused = lock(&me.renewal_failed).is_some_and(|at| at.elapsed() < RENEW_PAUSE);
                if paused || refused && !me.may_renew_refused() {
                    return Err(MediaFetchError::Expired);
                }
                let failure = match me.origin.refresh(&me.video_id, refused).await {
                    Ok(refreshed) => {
                        if me.install(refreshed.source) {
                            return Ok(());
                        }
                        MediaFetchError::Expired
                    }
                    Err(err) => {
                        tracing::warn!(video_id = %me.video_id, error = %err, "live URLs could not be renewed");
                        if err.is_bot_or_rate_limit() {
                            MediaFetchError::RateLimited
                        } else {
                            MediaFetchError::Expired
                        }
                    }
                };
                *lock(&me.renewal_failed) = Some(Instant::now());
                Err(failure)
            })
            .await
    }

    /// Whether new URLs may still help against refusals. Counts the attempt.
    fn may_renew_refused(&self) -> bool {
        let mut recent = lock(&self.refused_renewals);
        recent.retain(|at| at.elapsed() < REFUSED_SPAN);
        let may = recent.len() < REFUSED_RENEWALS;
        if may {
            recent.push(Instant::now());
        }
        may
    }

    /// `false` when there are no URLs for this run of the broadcast.
    fn install(&self, source: Option<Source>) -> bool {
        let Some(source) = source.filter(|s| s.run == self.run) else {
            return false;
        };
        let mut current = self.source.write().unwrap_or_else(|e| e.into_inner());
        *current = (current.0 + 1, Arc::new(source));
        drop(current);
        *lock(&self.renewal_failed) = None;
        true
    }

    /// Asks the player whether a broadcast that went quiet is over.
    async fn is_over(&self) -> bool {
        match self.origin.refresh(&self.video_id, false).await {
            Ok(refreshed) => {
                let other_run = refreshed.source.as_ref().is_some_and(|s| s.run != self.run);
                let over = !refreshed.on_air || other_run;
                self.install(refreshed.source);
                over
            }
            Err(err @ YouTubeError::Playability { .. }) => {
                !err.is_live_offline() && !err.is_client_refusal()
            }
            Err(err) => matches!(err, YouTubeError::NotFound(_)),
        }
    }

    // -----------------------------------------------------------------------------------------
    // Tracker
    // -----------------------------------------------------------------------------------------

    async fn track(self: &Arc<Self>) {
        let source = self.source();
        if let Err(err) = self.look(&source).await {
            tracing::debug!(video_id = %self.video_id, error = %err, "broadcast could not be read");
            self.view.send_modify(|view| {
                if view.timeline.is_some() && !source.facts.on_air {
                    // What was seen on air still plays. The next viewer may have more luck.
                    view.seen_on_air = true;
                    view.ended = true;
                    view.phase = Phase::Ready;
                } else {
                    view.phase = Phase::Failed(err);
                }
            });
            return;
        }
        if !source.facts.on_air {
            self.view.send_modify(|view| {
                view.ended = true;
                view.phase = Phase::Ready;
            });
            return;
        }
        self.view.send_modify(|view| {
            view.seen_on_air = true;
            view.phase = Phase::Ready;
        });
        let backfill = async {
            // Nobody rewinds a broadcast that was not opened.
            let _ = self.view.subscribe().wait_for(|view| view.opened).await;
            if source.facts.dvr {
                self.reach_back(window_ms(&source, 0) / 1000, BACKFILL_PROBES)
                    .await;
            }
            std::future::pending::<()>().await;
        };
        tokio::select! {
            () = self.follow() => {}
            () = backfill => {}
        }
    }

    /// Lists segments as they appear, until nobody watches or the broadcast is over.
    async fn follow(self: &Arc<Self>) {
        let mut asked = 0u32;
        let mut ask_after = Duration::ZERO;
        let mut renew_after = Instant::now();
        let wanted = || Instant::now() < lock(&self.activity).wanted_until;
        while wanted() {
            let (generation, source) = self.current();
            if source.expires_at - Utc::now().timestamp() < RENEW_BEFORE_SECS
                && Instant::now() >= renew_after
            {
                renew_after = Instant::now() + 4 * RENEW_PAUSE;
                // The old URLs still work, so a failure is only worth another try later.
                let _ = self.renew(generation, false).await;
            }

            let (next, segment_ms) = {
                let view = self.view.borrow();
                let newest = view.timeline.as_ref().map_or(0, LiveTimeline::newest_seq);
                (newest + 1, view.segment_ms)
            };
            let segment = Duration::from_millis(segment_ms);
            match self.probe(next, 2 * segment + PROBE_TIMEOUT).await {
                Ok((timing, head)) => {
                    asked = 0;
                    if head.is_some_and(|head| head > next + FAR_BEHIND) {
                        // The server slept or lost its connection for minutes.
                        if self.look(&source).await.is_ok() {
                            continue;
                        }
                    }
                    self.list(next, timing, source.facts.low_latency);
                    continue;
                }
                Err(err) => {
                    tracing::trace!(video_id = %self.video_id, next, error = %err, "no new live segment");
                    if matches!(err, MediaFetchError::RateLimited | MediaFetchError::Expired) {
                        tokio::time::sleep(REFUSED_PAUSE).await;
                    }
                }
            }
            if asked == 0 {
                ask_after = (4 * segment).max(Duration::from_secs(20));
            }
            // YouTube holds a request for a segment that does not exist yet for several seconds.
            let quiet = self.view.borrow().listed_at.elapsed();
            if quiet >= ask_after && wanted() {
                asked += 1;
                ask_after = quiet + Duration::from_secs(20) * 3u32.pow(asked.min(3));
                if self.is_over().await {
                    tracing::debug!(video_id = %self.video_id, "broadcast ended");
                    self.view.send_modify(|view| view.ended = true);
                    return;
                }
            }
            let pause = (segment / 2).clamp(Duration::from_secs(1), Duration::from_secs(3));
            tokio::time::sleep(pause).await;
        }
    }

    fn list(&self, seq: u64, timing: SegmentTiming, low_latency: bool) {
        self.view.send_modify(|view| {
            let usual = view.segment_ms;
            // The header of a low-latency segment only covers the part that is recorded.
            let duration = timing
                .duration_ms
                .filter(|d| !low_latency && *d <= 3 * usual)
                .unwrap_or(usual);
            view.listed_at = Instant::now();
            let Some(timeline) = view.timeline.as_mut() else {
                return;
            };
            match timeline.append(seq, timing.start_ms, duration) {
                Appended::Listed | Appended::Known => {}
                Appended::Jumped => {
                    tracing::debug!(video_id = %self.video_id, seq, "hole in the broadcast");
                }
                Appended::Restarted => {
                    tracing::info!(video_id = %self.video_id, seq, "broadcast clock started over");
                    *timeline = LiveTimeline::new(seq, timing.start_ms, duration);
                    view.epoch = epoch_of(timeline);
                    view.restarted_at = Utc::now().timestamp();
                }
            }
            timeline.trim((REWIND_SECS + 600) * 1000);
        });
    }

    /// Finds the newest segment and as much of what came before it as can be verified quickly.
    async fn look(self: &Arc<Self>, source: &Source) -> Result<(), MediaFetchError> {
        let head = tokio::time::timeout(
            PROBE_TIMEOUT,
            self.with_renewal(|s| Some((s.clock_format().url.clone(), None, Part::Head))),
        )
        .await
        .map_err(|_| MediaFetchError::Upstream("YouTube did not answer in time".into()))??;
        let head_seq = head.head_seq.ok_or_else(|| {
            MediaFetchError::Upstream("YouTube did not say which segment is the newest".into())
        })?;

        let target_ms = source.segment_ms();
        let back = |secs: u64| head_seq.saturating_sub(secs * 1000 / target_ms);
        let rewind_secs = window_ms(source, target_ms).min(served_secs(source) * 1000) / 1000;
        let marks = if source.facts.on_air && !source.facts.dvr {
            vec![head_seq.saturating_sub(NO_REWIND_SEGMENTS - 1)]
        } else {
            vec![back(HLS_WINDOW_SECS.min(rewind_secs)), back(rewind_secs)]
        };
        let near = head_seq.saturating_sub(2);
        let mut wanted = vec![head_seq, near];
        wanted.extend(&marks);
        wanted.dedup();
        let probes = wanted.into_iter().map(|seq| async move {
            let timing = self.probe(seq, PROBE_TIMEOUT).await.ok()?.0;
            Some((seq, timing))
        });
        let probed: Vec<Option<(u64, SegmentTiming)>> = futures::future::join_all(probes).await;
        let start_of = |seq: u64| {
            let found = probed.iter().flatten().find(|(s, _)| *s == seq);
            found.map(|(_, timing)| timing.start_ms)
        };

        let head_ms = start_of(head_seq).or(head.head_ms).ok_or_else(|| {
            MediaFetchError::Upstream("YouTube did not say where the broadcast is".into())
        })?;
        let durations = probed.iter().flatten().filter_map(|(_, t)| t.duration_ms);
        let segment_ms = usual_duration(durations)
            .filter(|_| !source.facts.low_latency)
            .or_else(|| Some((head_ms.checked_sub(start_of(near)?)? / 2).max(1)))
            .filter(|ms| ms.abs_diff(target_ms) <= target_ms / 2)
            .unwrap_or(target_ms);
        let newest_ms = probed
            .iter()
            .flatten()
            .find(|(seq, _)| *seq == head_seq)
            .and_then(|(_, t)| t.duration_ms)
            .filter(|ms| !source.facts.low_latency && *ms <= 3 * segment_ms)
            .unwrap_or(segment_ms);

        let timeline = LiveTimeline::new(head_seq, head_ms, newest_ms);
        self.view.send_modify(|view| {
            view.epoch = epoch_of(&timeline);
            view.timeline = Some(timeline);
            view.segment_ms = segment_ms;
            view.listed_at = Instant::now();
        });

        if let Some(near_ms) = start_of(near) {
            self.extend((near, near_ms), 1).await;
        }
        if source.facts.on_air && !source.facts.dvr {
            if let Some(mark_ms) = start_of(marks[0]) {
                self.extend((marks[0], mark_ms), NO_REWIND_SEGMENTS as u32)
                    .await;
            }
            return Ok(());
        }
        for (i, mark) in marks.iter().enumerate() {
            let Some(mark_ms) = start_of(*mark) else {
                break;
            };
            if self.extend((*mark, mark_ms), 0).await {
                continue;
            }
            if i == 0 && !self.extend_from_playlist(source).await {
                self.extend((*mark, mark_ms), QUICK_PROBES).await;
            }
            break;
        }
        if start_of(marks[0]).is_none() {
            // A young broadcast: its first segment is the one the playlist begins with.
            self.extend_from_playlist(source).await;
        }
        if !source.facts.on_air {
            self.reach_back(rewind_secs, RECORDING_PROBES).await;
        }
        Ok(())
    }

    /// The oldest listed segment and its start.
    fn oldest(&self) -> Option<(u64, u64)> {
        let view = self.view.borrow();
        let timeline = view.timeline.as_ref()?;
        Some((timeline.first_seq(), timeline.start_ms()))
    }

    /// Lists segments back to `secs` before the newest one, spending at most `budget` probes on
    /// irregular ones.
    async fn reach_back(self: &Arc<Self>, secs: u64, budget: u32) {
        let (first, wanted) = {
            let view = self.view.borrow();
            let Some(timeline) = view.timeline.as_ref() else {
                return;
            };
            let listed = (timeline.end_ms() - timeline.start_ms()) / view.segment_ms;
            let missing = (secs * 1000 / view.segment_ms).saturating_sub(listed);
            (timeline.first_seq(), missing)
        };
        let target = first.saturating_sub(wanted);
        if target >= first {
            return;
        }
        if let Ok((timing, _)) = self.probe(target, PROBE_TIMEOUT).await {
            self.extend((target, timing.start_ms), budget).await;
        }
    }

    /// Lists the segments from `older` up to the oldest listed one. Between two known starts
    /// that fit the usual segment length nothing has to be asked; otherwise the middle is
    /// looked up and both halves are tried. `false` when `budget` lookups were not enough;
    /// what was verified by then stays listed.
    async fn extend(self: &Arc<Self>, older: (u64, u64), mut budget: u32) -> bool {
        let segment_ms = self.view.borrow().segment_ms;
        let mut known = vec![older];
        while let Some(&older) = known.last() {
            let Some(oldest) = self.oldest() else {
                return false;
            };
            if older.0 >= oldest.0 {
                known.pop();
                continue;
            }
            let adjacent = older.0 + 1 == oldest.0;
            if adjacent && oldest.1.saturating_sub(older.1) > (3 * segment_ms).max(10_000) {
                // The broadcast was interrupted here.
                return false;
            }
            if adjacent {
                if !self.prepend(oldest.0, std::iter::once(older.1)) {
                    return false;
                }
            } else if let Some(starts) = even_stretch(older, oldest, segment_ms) {
                if !self.prepend(oldest.0, starts.rev()) {
                    return false;
                }
            } else {
                if budget == 0 {
                    return false;
                }
                budget -= 1;
                let middle = older.0 + (oldest.0 - older.0) / 2;
                match self.probe(middle, PROBE_TIMEOUT).await {
                    Ok((timing, _)) => known.push((middle, timing.start_ms)),
                    Err(_) => return false,
                }
            }
        }
        true
    }

    /// Adds segment starts, newest first, before segment `first`. `false` when the timeline
    /// changed in the meantime or a start does not lie before the one after it.
    fn prepend(&self, first: u64, starts: impl Iterator<Item = u64>) -> bool {
        let mut fits = true;
        self.view.send_modify(|view| {
            fits = match view.timeline.as_mut() {
                Some(timeline) if timeline.first_seq() == first => {
                    let mut starts = starts;
                    starts.all(|start| timeline.prepend(start))
                }
                _ => false,
            };
        });
        fits
    }

    /// Lists what YouTube's HLS playlist says about the last hour. The lengths in it have to add
    /// up to the start of its first segment: it does not say how long an interruption was.
    async fn extend_from_playlist(self: &Arc<Self>, source: &Source) -> bool {
        let durations = self.origin.durations(source);
        let Ok(Some((first, durations))) = tokio::time::timeout(2 * PROBE_TIMEOUT, durations).await
        else {
            return false;
        };
        let Ok((timing, _)) = self.probe(first, PROBE_TIMEOUT).await else {
            return false;
        };
        let Some((oldest, mut start)) = self.oldest() else {
            return false;
        };
        let count = usize::try_from(oldest.saturating_sub(first)).unwrap_or(usize::MAX);
        let Some(before) = durations.get(..count) else {
            return false;
        };
        let mut starts = Vec::with_capacity(count);
        for duration in before.iter().rev() {
            start = start.saturating_sub(*duration);
            starts.push(start);
        }
        if start.abs_diff(timing.start_ms) > 500 {
            tracing::debug!(video_id = %self.video_id, "HLS lengths do not match the broadcast");
            return false;
        }
        self.prepend(oldest, starts.into_iter())
    }

    /// Where a segment sits, and which one was the newest when it was asked for.
    async fn probe(
        self: &Arc<Self>,
        seq: u64,
        patience: Duration,
    ) -> Result<(SegmentTiming, Option<u64>), MediaFetchError> {
        let ask = async {
            loop {
                let wanted = self.probe_bytes.load(Ordering::Relaxed);
                let answer = self
                    .with_renewal(|source| {
                        let url = source.clock_format().url.clone();
                        Some((url, Some(seq), Part::Start(wanted)))
                    })
                    .await?;
                if answer.seq.is_some_and(|got| got != seq) {
                    return Err(MediaFetchError::NotFound);
                }
                let head = answer.head_seq;
                let bytes = collect(answer.body, 2 * MAX_PROBE_BYTES as usize).await?;
                if let Some(timing) = segment_timing(&bytes) {
                    return Ok((timing, head));
                }
                if wanted >= MAX_PROBE_BYTES || (bytes.len() as u64) < wanted {
                    return Err(MediaFetchError::Upstream(
                        "unreadable segment header".into(),
                    ));
                }
                self.probe_bytes
                    .store((wanted * 4).min(MAX_PROBE_BYTES), Ordering::Relaxed);
            }
        };
        tokio::time::timeout(patience, ask)
            .await
            .unwrap_or_else(|_| Err(MediaFetchError::Upstream("no answer in time".into())))
    }
}

/// When a player should ask for the manifest again: shortly after the next segment is due.
fn refresh_ms(segment_ms: u64, since_listed: Duration) -> u64 {
    let since = u64::try_from(since_listed.as_millis()).unwrap_or(u64::MAX);
    let due = segment_ms + (segment_ms / 5).max(250);
    due.saturating_sub(since)
        .clamp((segment_ms / 2).max(1_000), due.max(1_000))
}

fn epoch_of(timeline: &LiveTimeline) -> DateTime<Utc> {
    let age = i64::try_from(timeline.end_ms()).unwrap_or(0);
    Utc::now() - chrono::Duration::milliseconds(age)
}

/// The most frequent value, so one odd segment does not decide.
fn usual_duration(durations: impl Iterator<Item = u64>) -> Option<u64> {
    let mut seen: Vec<(u64, u32)> = Vec::new();
    for duration in durations {
        match seen.iter_mut().find(|(d, _)| *d == duration) {
            Some((_, count)) => *count += 1,
            None => seen.push((duration, 1)),
        }
    }
    seen.iter().rev().max_by_key(|(_, n)| *n).map(|(d, _)| *d)
}

/// What players start with: the default sound, and per codec the best picture for a connection
/// nobody has measured yet (Shaka assumes 1 Mbit/s) and for one the browser says is fast.
fn first_representations(source: &Source) -> Vec<String> {
    let mut chosen: Vec<&MediaFormat> = Vec::from_iter(source.formats.audio.first());
    for format in &source.formats.video {
        let taken = |fits: fn(&MediaFormat) -> bool| {
            let mut same_codec = chosen
                .iter()
                .filter(|f| f.codec_family == format.codec_family);
            !fits(format) || same_codec.any(|f| fits(f))
        };
        if !taken(|f| f.quality_height() <= Some(1080)) || !taken(|f| f.bitrate <= 950_000) {
            chosen.push(format);
        }
    }
    chosen.iter().map(|f| f.representation_id()).collect()
}

async fn collect(
    mut body: BoxStream<'static, Result<Bytes, MediaFetchError>>,
    limit: usize,
) -> Result<Vec<u8>, MediaFetchError> {
    let mut out = Vec::new();
    while let Some(chunk) = body.next().await {
        let chunk = chunk?;
        if out.len() + chunk.len() > limit {
            return Err(MediaFetchError::Upstream("answer is too large".into()));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

/// A segment body that picks up where a broken connection left off.
struct Resumable {
    broadcast: Arc<Broadcast>,
    id: String,
    seq: u64,
    len: Option<u64>,
    received: u64,
    attempts: u32,
    body: BoxStream<'static, Result<Bytes, MediaFetchError>>,
}

impl Resumable {
    fn into_stream(self) -> BoxStream<'static, Result<Bytes, MediaFetchError>> {
        futures::stream::try_unfold(self, |mut this| async move {
            loop {
                let failure = match this.body.next().await {
                    Some(Ok(chunk)) => {
                        this.received += chunk.len() as u64;
                        return Ok(Some((chunk, this)));
                    }
                    None if this.len.is_none_or(|len| this.received >= len) => return Ok(None),
                    None => MediaFetchError::Upstream("upstream stopped early".into()),
                    Some(Err(err)) => err,
                };
                if this.attempts >= SEGMENT_ATTEMPTS {
                    return Err(failure);
                }
                this.attempts += 1;
                let rest = this
                    .broadcast
                    .request(&this.id, this.seq, Part::From(this.received))
                    .await?;
                if this.received > 0 && rest.status != 206 {
                    return Err(failure);
                }
                this.body = rest.body;
            }
        })
        .boxed()
    }
}
