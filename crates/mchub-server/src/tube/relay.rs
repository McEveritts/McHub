//! Serves byte ranges of a video through the shared cache and stays ahead of every viewer.
//!
//! Players ask for exact, repeatable ranges: the index of a format, then one segment after the
//! other. Each is one cache entry, so a watch party shares a transfer and a rewind costs nothing.
//! The index says where the segments are, so the next ones are fetched before they are asked for.

use super::media_cache::{Intent, MediaCache, MediaFetchError, SharedBody, Upstream};
use super::ranges::{open_range, MediaFile, Patience, RangeUpstream};
use super::segments::SegmentMap;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt};
use mchub_youtube::formats::CodecFamily;
use mchub_youtube::util::TtlCache;
use mchub_youtube::{MediaFormat, LIMITED_SESSION_BYTES};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Semaphore};

/// Largest segment kept as one entry (five seconds of 2160p60 are about 20 MiB).
const MAX_ENTRY_BYTES: u64 = 32 * 1024 * 1024;
/// Entry size for requests without a useful end (`<audio>`, progressive MP4).
const GRID_BYTES: u64 = 1024 * 1024;
/// How much of such a response goes through the cache: enough for opening a file again and for
/// returning to a spot. The rest is passed on without being kept.
const STREAM_KEPT_BYTES: u64 = 4 * GRID_BYTES;
/// Largest plausible initialisation data plus index.
const MAX_HEAD_BYTES: u64 = 1024 * 1024;
/// Segments fetched ahead while a player fills its buffer. One is enough once it is full.
const MAX_DEPTH: usize = 3;
/// Bytes fetched ahead per viewer and track beyond the next segment.
const AHEAD_BYTES: u64 = 12 * 1024 * 1024;
/// Background transfers running at once, for all viewers together.
const AHEAD_RUNNING: usize = 12;
/// Background transfers waiting or running. Beyond that nothing is fetched ahead.
const AHEAD_QUEUED: usize = 64;
/// A viewer who asked for nothing this long has paused or left.
const VIEWER_IDLE: Duration = Duration::from_secs(45);
const MAX_VIEWERS: usize = 512;
/// No read-ahead for this long after YouTube asked to slow down (`429`, `503`) or read-ahead
/// failed. One such answer means little, so the first rest is short. Each request to slow down
/// that follows soon doubles it; failures don't, since they may concern a single file.
const FIRST_REST: Duration = Duration::from_secs(2);
const LONGEST_REST: Duration = Duration::from_secs(64);
const INDEX_TTL: Duration = Duration::from_secs(6 * 3_600);
const START_TTL: Duration = Duration::from_secs(10 * 60);
/// First choices of players remembered for [`Relay::start_picks`].
const PICKS_KEPT: usize = 16;

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// The bytes a request asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Wanted {
    pub start: u64,
    /// Inclusive.
    pub end: u64,
    /// The request named no end: `end` is only where this response stops.
    pub open_ended: bool,
}

/// The video format a player opened first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoPick {
    pub family: CodecFamily,
    pub height: u32,
    pub hdr: bool,
}

/// What players here open first, most frequent choice first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartPicks {
    pub video: Vec<VideoPick>,
    pub audio_itags: Vec<u32>,
}

#[derive(Default)]
struct RecentPicks {
    video: VecDeque<VideoPick>,
    audio_itags: VecDeque<u32>,
}

fn remember<T>(recent: &mut VecDeque<T>, pick: T) {
    recent.push_back(pick);
    if recent.len() > PICKS_KEPT {
        recent.pop_front();
    }
}

/// Most frequent first; the newer one wins a tie.
fn ranked<T: Copy + PartialEq>(recent: &VecDeque<T>) -> Vec<T> {
    let mut counts: Vec<(T, usize)> = Vec::new();
    for pick in recent.iter().rev() {
        match counts.iter_mut().find(|(known, _)| known == pick) {
            Some((_, n)) => *n += 1,
            None => counts.push((*pick, 1)),
        }
    }
    counts.sort_by_key(|(_, n)| std::cmp::Reverse(*n));
    counts.into_iter().map(|(pick, _)| pick).collect()
}

/// A file to fetch the start of.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WarmFile {
    pub file: MediaFile,
    /// The first segment too, not only the index.
    pub segment: bool,
}

struct Index {
    /// Last byte of the index; everything up to it is one cache entry.
    head_end: u64,
    map: SegmentMap,
}

/// Where one viewer is in one kind of track (video or audio).
struct Track {
    file: String,
    segment: usize,
    asked_at: Instant,
    /// When the segment after it starts.
    next_at: f64,
    /// Segments taken one after the other.
    streak: usize,
    /// The way to the viewer is the bottleneck, not the way from YouTube.
    slow_link: bool,
}

struct Viewer {
    tracks: [Option<Track>; 2],
    seen: Instant,
}

/// A pause in read-ahead.
#[derive(Clone, Copy)]
struct Rest {
    until: Instant,
    /// How long YouTube's last request to slow down counted for.
    length: Duration,
}

/// Why a segment is fetched ahead.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Because {
    /// The viewer is taking the ones before it.
    Following,
    /// The viewer has just opened the file.
    Opening,
}

struct Inner {
    cache: MediaCache,
    upstream: Arc<dyn RangeUpstream>,
    /// Largest single upstream request.
    chunk: u64,
    indexes: TtlCache<String, Arc<Index>>,
    viewers: Mutex<HashMap<(String, String), Viewer>>,
    /// Where the players that open a video soon will start.
    starts: TtlCache<String, f64>,
    picks: Mutex<RecentPicks>,
    queue: Arc<Semaphore>,
    running: Arc<Semaphore>,
    rest: Mutex<Option<Rest>>,
    proving: AtomicBool,
    shutdown: watch::Receiver<bool>,
}

/// Cheap to clone.
#[derive(Clone)]
pub struct Relay {
    inner: Arc<Inner>,
}

/// How a response is put together.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Layout {
    /// From the entry that holds the initialisation data and the index, up to this byte.
    Head(u64),
    /// From an entry with exactly the wanted bytes.
    Exact,
    /// From entries of [`GRID_BYTES`] at first, then passed on without being kept.
    Grid,
}

/// Part of a response: a cache entry, or bytes passed straight on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Piece {
    start: u64,
    end: u64,
    kept: bool,
}

impl Relay {
    pub fn new(
        cache: MediaCache,
        upstream: Arc<dyn RangeUpstream>,
        chunk: u64,
        shutdown: watch::Receiver<bool>,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                cache,
                upstream,
                chunk,
                indexes: TtlCache::new(1024),
                viewers: Mutex::new(HashMap::new()),
                starts: TtlCache::new(256),
                picks: Mutex::new(RecentPicks::default()),
                queue: Arc::new(Semaphore::new(AHEAD_QUEUED)),
                running: Arc::new(Semaphore::new(AHEAD_RUNNING)),
                rest: Mutex::new(None),
                proving: AtomicBool::new(false),
                shutdown,
            }),
        }
    }

    /// Largest single upstream request, and largest answer to a request without an end.
    pub fn chunk_bytes(&self) -> u64 {
        self.inner.chunk
    }

    /// Last byte of the segment that starts at `start`, when the index of the file is known.
    pub fn segment_end(&self, file: &MediaFile, start: u64) -> Option<u64> {
        let index = self.inner.indexes.get(&file.id())?;
        let segment = index.map.starting_at(start)?;
        index.map.range(segment).map(|(_, end)| end)
    }

    /// Opens a viewer's request. Returns once the first bytes are on their way (or already
    /// here); an error is final and nothing has been sent yet.
    pub async fn open(
        &self,
        session: &str,
        file: &MediaFile,
        wanted: Wanted,
    ) -> Result<impl Stream<Item = Result<Bytes, MediaFetchError>> + Send + 'static, MediaFetchError>
    {
        let began = Instant::now();
        let layout = self.layout(file, wanted);
        let piece = self.piece_at(file, wanted, layout, wanted.start);
        // The viewer's own request goes out first, read-ahead right behind it.
        let (opened, segment) = tokio::join!(self.open_piece(file, piece, wanted.start), async {
            self.follow(session, file, wanted, layout)
        });
        let (body, joined) = opened?;
        let delivery = Delivery {
            relay: self.clone(),
            file: file.clone(),
            wanted,
            layout,
            pos: wanted.start,
            piece,
            body,
            joined,
            began,
            segment: segment.map(|secs| (session.to_string(), secs)),
        };
        Ok(futures::stream::unfold(
            Some(delivery),
            |delivery| async move {
                let mut delivery = delivery?;
                match delivery.next().await? {
                    Ok(bytes) => Some((Ok(bytes), Some(delivery))),
                    Err(err) => Some((Err(err), None)),
                }
            },
        ))
    }

    /// What the players here open first.
    pub fn start_picks(&self) -> StartPicks {
        let picks = lock(&self.inner.picks);
        StartPicks {
            video: ranked(&picks.video),
            audio_itags: ranked(&picks.audio_itags),
        }
    }

    /// Fetches the indexes of `files` and, where wanted, the segment at `start_secs`, in the
    /// background. Also finds out early whether YouTube limits the session: the URLs are then
    /// renewed before the player gets that far.
    pub fn warm_start(&self, files: Vec<WarmFile>, start_secs: f64) {
        let inner = &self.inner;
        if inner.cache.max_bytes() == 0 || inner.is_resting() {
            return;
        }
        let Some(first) = files.first() else {
            return;
        };
        inner
            .starts
            .insert(first.file.video_id.clone(), start_secs, START_TTL);
        let beyond_limit = LIMITED_SESSION_BYTES + GRID_BYTES / 4;
        if let Some(probe) = files.iter().find(|f| f.file.len > beyond_limit) {
            self.prove_session(probe.file.clone(), beyond_limit);
        }
        for WarmFile { file, segment } in files {
            let relay = self.clone();
            self.in_background(async move {
                let Some(index) = relay.learn(&file).await else {
                    return;
                };
                if segment {
                    let at = index.map.at_time(start_secs);
                    relay.fetch_ahead(&file, index.map.range(at)).await;
                }
            });
        }
    }

    fn prove_session(&self, file: MediaFile, at: u64) {
        let inner = Arc::clone(&self.inner);
        if !inner.upstream.may_be_limited() || inner.proving.swap(true, Ordering::AcqRel) {
            return;
        }
        struct Done(Arc<Inner>);
        impl Drop for Done {
            fn drop(&mut self) {
                self.0.proving.store(false, Ordering::Release);
            }
        }
        let done = Done(inner);
        self.in_background(async move {
            let upstream = Arc::clone(&done.0.upstream);
            if let Ok(probe) = open_range(upstream, file, (at, at), 1, Patience::AHEAD).await {
                probe.body.for_each(|_| async {}).await;
            }
        });
    }

    /// Runs `task` when a slot is free, unless too many are waiting already.
    fn in_background(&self, task: impl Future<Output = ()> + Send + 'static) {
        let Ok(ticket) = Arc::clone(&self.inner.queue).try_acquire_owned() else {
            return;
        };
        if *self.inner.shutdown.borrow() {
            return;
        }
        let running = Arc::clone(&self.inner.running);
        tokio::spawn(async move {
            let _ticket = ticket;
            if let Ok(_slot) = running.acquire_owned().await {
                task.await;
            }
        });
    }

    /// Last byte of the initialisation data and index, when a request up to `end` may lie inside.
    fn head_end(&self, file: &MediaFile, end: u64) -> Option<u64> {
        if end >= MAX_HEAD_BYTES {
            return None;
        }
        let head_end = match self.inner.indexes.get(&file.id()) {
            Some(index) => index.head_end,
            None => index_range(&self.inner.upstream.known_url(file, &[])?.format)?.1,
        };
        (end <= head_end).then_some(head_end)
    }

    fn layout(&self, file: &MediaFile, wanted: Wanted) -> Layout {
        if let Some(head_end) = self.head_end(file, wanted.end) {
            return Layout::Head(head_end);
        }
        let len = wanted.end - wanted.start + 1;
        // Some players ask for a whole file this way: only segments may be large.
        let fits =
            len <= STREAM_KEPT_BYTES || self.segment_end(file, wanted.start) == Some(wanted.end);
        if !wanted.open_ended && fits && len <= self.inner.max_entry() {
            Layout::Exact
        } else {
            Layout::Grid
        }
    }

    fn piece_at(&self, file: &MediaFile, wanted: Wanted, layout: Layout, pos: u64) -> Piece {
        let entry = |start, end| Piece {
            start,
            end,
            kept: true,
        };
        match layout {
            Layout::Head(end) => entry(0, end),
            Layout::Exact => entry(wanted.start, wanted.end),
            Layout::Grid if pos - wanted.start >= STREAM_KEPT_BYTES => Piece {
                start: pos,
                end: wanted.end,
                kept: false,
            },
            Layout::Grid => {
                let cell = pos - pos % GRID_BYTES;
                let end = (cell + GRID_BYTES).min(file.len) - 1;
                let known = cell != pos && self.inner.cache.peek(&file.key(cell, end)).is_some();
                entry(if known { cell } else { pos }, end)
            }
        }
    }

    /// The bytes of `piece` from `pos` on, and whether they come from a transfer that was running
    /// already.
    async fn open_piece(
        &self,
        file: &MediaFile,
        piece: Piece,
        pos: u64,
    ) -> Result<(BoxStream<'static, Result<Bytes, MediaFetchError>>, bool), MediaFetchError> {
        let inner = &self.inner;
        if !piece.kept {
            let opened = inner
                .open_upstream(file.clone(), (pos, piece.end), Patience::VIEWER)
                .await?;
            return Ok((opened.body, false));
        }
        let key = file.key(piece.start, piece.end);
        let before = inner.cache.peek(&key).map(|body| body.is_done());
        let mut joined = before == Some(false);
        let began = Instant::now();
        let mut opened = self
            .fetch(file, piece, Intent::Play, Patience::VIEWER)
            .await;
        if joined && opened.as_ref().is_err_and(worth_an_own_attempt) {
            joined = false;
            opened = self
                .fetch(file, piece, Intent::Play, Patience::VIEWER)
                .await;
        }
        tracing::debug!(
            video_id = %file.video_id,
            itag = file.itag,
            start = piece.start,
            end = piece.end,
            source = match before {
                Some(true) => "memory",
                Some(false) => "joined",
                None => "upstream",
            },
            waited_ms = began.elapsed().as_millis() as u64,
            "media range"
        );
        Ok((opened?.read(pos - piece.start, None).boxed(), joined))
    }

    async fn fetch(
        &self,
        file: &MediaFile,
        piece: Piece,
        intent: Intent,
        patience: Patience,
    ) -> Result<Arc<SharedBody>, MediaFetchError> {
        let inner = Arc::clone(&self.inner);
        let range = (piece.start, piece.end);
        let wanted = file.clone();
        self.inner
            .cache
            .open(&file.key(range.0, range.1), intent, move || async move {
                inner.open_upstream(wanted, range, patience).await
            })
            .await
    }

    /// Brings a range into the cache and waits until all of it is there. During a rest only what
    /// has been asked for already is used.
    async fn fetch_ahead(
        &self,
        file: &MediaFile,
        range: Option<(u64, u64)>,
    ) -> Option<Arc<SharedBody>> {
        let inner = &self.inner;
        let (start, end) = range.filter(|(start, end)| end - start < inner.max_entry())?;
        if inner.is_resting() && inner.cache.peek(&file.key(start, end)).is_none() {
            return None;
        }
        let piece = Piece {
            start,
            end,
            kept: true,
        };
        let fetched = async {
            let body = self
                .fetch(file, piece, Intent::Warm, Patience::AHEAD)
                .await?;
            let mut rest = std::pin::pin!(body.read(0, None));
            while let Some(chunk) = rest.next().await {
                chunk?;
            }
            Ok::<_, MediaFetchError>(body)
        };
        fetched.await.inspect_err(|err| inner.rest_after(err)).ok()
    }

    /// The index of `file`, fetched unless it is known.
    async fn learn(&self, file: &MediaFile) -> Option<Arc<Index>> {
        let id = file.id();
        if let Some(known) = self.inner.indexes.get(&id) {
            return Some(known);
        }
        let format = self.inner.upstream.known_url(file, &[])?.format;
        let (index_start, head_end) = index_range(&format)?;
        let head = self
            .fetch_ahead(file, Some((0, head_end)))
            .await?
            .bytes()
            .await
            .ok()?;
        let Some(map) = SegmentMap::parse(&head, index_start, file.len) else {
            tracing::debug!(video_id = %file.video_id, itag = file.itag, "unreadable segment index");
            return None;
        };
        let index = Arc::new(Index { head_end, map });
        self.inner.indexes.insert(id, Arc::clone(&index), INDEX_TTL);
        Some(index)
    }

    /// Fetches what `session` will ask for after `wanted`. Returns the duration of the segment
    /// that is being asked for, when it is one.
    fn follow(
        &self,
        session: &str,
        file: &MediaFile,
        wanted: Wanted,
        layout: Layout,
    ) -> Option<f64> {
        if wanted.open_ended || self.inner.cache.max_bytes() == 0 {
            return None;
        }
        if let Layout::Head(_) = layout {
            // The initialisation data (at 0) is asked for as well, the index only once.
            if wanted.start > 0 {
                self.opening(session, file);
            }
            return None;
        }
        if let Some(index) = self.inner.indexes.get(&file.id()) {
            let segment = index.map.starting_at(wanted.start)?;
            self.advance(session, file, &index, segment);
            return Some(index.map.duration(segment));
        }
        // After a restart players go on with an index that this server has not seen.
        let (relay, session, file) = (self.clone(), session.to_string(), file.clone());
        self.in_background(async move {
            if let Some(index) = relay.learn(&file).await {
                if let Some(segment) = index.map.starting_at(wanted.start) {
                    relay.advance(&session, &file, &index, segment);
                }
            }
        });
        None
    }

    /// A player reads the index of `file`: it is about to start there, or to switch to it.
    fn opening(&self, session: &str, file: &MediaFile) {
        let id = file.id();
        let now = Instant::now();
        let switched_at = {
            let mut viewers = lock(&self.inner.viewers);
            let viewer = viewer_entry(&mut viewers, session, &file.video_id, now);
            match &viewer.tracks[usize::from(file.is_video)] {
                Some(track) if track.file != id => Some(track.next_at),
                _ => None,
            }
        };
        if switched_at.is_none() {
            self.note_pick(file);
        }
        let at = switched_at
            .or_else(|| self.inner.starts.get(&file.video_id))
            .unwrap_or(0.0);
        let (relay, session, file) = (self.clone(), session.to_string(), file.clone());
        self.in_background(async move {
            if let Some(index) = relay.learn(&file).await {
                let segment = index.map.at_time(at);
                relay.queue_segment(&session, &file, &index, segment, Because::Opening);
            }
        });
    }

    fn note_pick(&self, file: &MediaFile) {
        let Some(url) = self.inner.upstream.known_url(file, &[]) else {
            return;
        };
        let mut picks = lock(&self.inner.picks);
        if !file.is_video {
            remember(&mut picks.audio_itags, file.itag);
        } else if let Some(height) = url.format.quality_height() {
            remember(
                &mut picks.video,
                VideoPick {
                    family: url.format.codec_family,
                    height,
                    hdr: url.format.is_hdr,
                },
            );
        }
    }

    /// `session` takes `segment`: remembers where it is and fetches the next ones.
    fn advance(&self, session: &str, file: &MediaFile, index: &Arc<Index>, segment: usize) {
        let id = file.id();
        let depth = {
            let mut viewers = lock(&self.inner.viewers);
            let viewer = viewer_entry(&mut viewers, session, &file.video_id, Instant::now());
            let track = &mut viewer.tracks[usize::from(file.is_video)];
            let slow_link = track.as_ref().is_some_and(|t| t.slow_link);
            // Faster than it plays: the buffer is being filled.
            let filling = track.as_ref().is_some_and(|t| {
                t.asked_at.elapsed().as_secs_f64() * 2.0 < index.map.duration(segment)
            });
            let streak = match track {
                Some(t) if t.file == id && segment == t.segment + 1 => t.streak + 1,
                Some(t) if t.file == id && segment == t.segment => t.streak,
                _ => 0,
            };
            *track = Some(Track {
                file: id,
                segment,
                asked_at: Instant::now(),
                next_at: index.map.end_time(segment),
                streak,
                slow_link,
            });
            if filling && !slow_link {
                (streak + 1).min(MAX_DEPTH)
            } else {
                1
            }
        };
        let mut room = AHEAD_BYTES.min(self.inner.cache.max_bytes() / 8);
        for next in segment + 1..=segment + depth {
            let Some((start, end)) = index.map.range(next) else {
                break;
            };
            let size = end - start + 1;
            // The very next one is worth it at any size.
            if next > segment + 1 && size > room {
                break;
            }
            room = room.saturating_sub(size);
            self.queue_segment(session, file, index, next, Because::Following);
        }
    }

    fn queue_segment(
        &self,
        session: &str,
        file: &MediaFile,
        index: &Arc<Index>,
        segment: usize,
        because: Because,
    ) {
        let Some((start, end)) = index.map.range(segment) else {
            return;
        };
        if self.inner.cache.peek(&file.key(start, end)).is_some() {
            return;
        }
        let (relay, session, file) = (self.clone(), session.to_string(), file.clone());
        self.in_background(async move {
            // The viewer may have moved on, or asked for it, while this was waiting.
            let taken = relay.inner.cache.peek(&file.key(start, end)).is_some();
            if !taken && relay.is_still_ahead(&session, &file, segment, because) {
                relay.fetch_ahead(&file, Some((start, end))).await;
            }
        });
    }

    fn is_still_ahead(
        &self,
        session: &str,
        file: &MediaFile,
        segment: usize,
        because: Because,
    ) -> bool {
        if self.inner.is_resting() || *self.inner.shutdown.borrow() {
            return false;
        }
        let viewers = lock(&self.inner.viewers);
        let key = (session.to_string(), file.video_id.clone());
        let Some(viewer) = viewers.get(&key).filter(|v| v.seen.elapsed() < VIEWER_IDLE) else {
            return false;
        };
        because == Because::Opening
            || viewer.tracks[usize::from(file.is_video)]
                .as_ref()
                .is_some_and(|t| {
                    t.file == file.id()
                        && (t.segment + 1..=t.segment + MAX_DEPTH).contains(&segment)
                })
    }

    /// A segment of `secs` seconds took `elapsed` to reach the viewer.
    fn delivered(&self, session: &str, file: &MediaFile, secs: f64, elapsed: Duration) {
        let mut viewers = lock(&self.inner.viewers);
        let key = (session.to_string(), file.video_id.clone());
        if let Some(track) = viewers
            .get_mut(&key)
            .and_then(|v| v.tracks[usize::from(file.is_video)].as_mut())
        {
            track.slow_link = elapsed.as_secs_f64() * 2.0 > secs;
        }
    }
}

/// `(first, last)` byte of the index of a format that has one.
fn index_range(format: &MediaFormat) -> Option<(u64, u64)> {
    let index = format
        .index_range
        .filter(|_| format.has_valid_segment_base())?;
    (index.end < MAX_HEAD_BYTES).then_some((index.start, index.end))
}

fn viewer_entry<'a>(
    viewers: &'a mut HashMap<(String, String), Viewer>,
    session: &str,
    video_id: &str,
    now: Instant,
) -> &'a mut Viewer {
    let key = (session.to_string(), video_id.to_string());
    if viewers.len() >= MAX_VIEWERS && !viewers.contains_key(&key) {
        viewers.retain(|_, v| now.duration_since(v.seen) < VIEWER_IDLE);
        if viewers.len() >= MAX_VIEWERS {
            let oldest = viewers.iter().min_by_key(|(_, v)| v.seen);
            if let Some(oldest) = oldest.map(|(k, _)| k.clone()) {
                viewers.remove(&oldest);
            }
        }
    }
    let viewer = viewers.entry(key).or_insert_with(|| Viewer {
        tracks: [None, None],
        seen: now,
    });
    // Back after a long break: the player has started over.
    if now.duration_since(viewer.seen) >= VIEWER_IDLE {
        viewer.tracks = [None, None];
    }
    viewer.seen = now;
    viewer
}

impl Inner {
    fn max_entry(&self) -> u64 {
        match self.cache.max_bytes() {
            0 => MAX_ENTRY_BYTES,
            max => MAX_ENTRY_BYTES.min(max / 4),
        }
    }

    fn is_resting(&self) -> bool {
        lock(&self.rest).is_some_and(|rest| Instant::now() < rest.until)
    }

    /// Pauses read-ahead when `err` says that googlevideo has trouble.
    fn rest_after(&self, err: &MediaFetchError) {
        let now = Instant::now();
        let mut rest = lock(&self.rest);
        let length = match *rest {
            // Answers to requests from before the rest say nothing new.
            Some(last) if now < last.until => return,
            Some(last) if now < last.until + LONGEST_REST => last.length,
            _ => Duration::ZERO,
        };
        let (pause, length) = match err {
            MediaFetchError::RateLimited => {
                let longer = (length * 2).clamp(FIRST_REST, LONGEST_REST);
                (longer, longer)
            }
            MediaFetchError::Upstream(_) => (FIRST_REST, length),
            MediaFetchError::Expired | MediaFetchError::NotFound => return,
        };
        *rest = Some(Rest {
            until: now + pause,
            length,
        });
    }

    async fn open_upstream(
        &self,
        file: MediaFile,
        range: (u64, u64),
        patience: Patience,
    ) -> Result<Upstream, MediaFetchError> {
        let upstream = Arc::clone(&self.upstream);
        let opened = open_range(upstream, file, range, self.chunk, patience).await;
        if let Err(err @ MediaFetchError::RateLimited) = &opened {
            self.rest_after(err);
        }
        opened
    }
}

/// Whether a viewer tries on his own after `err` ended a transfer he had joined: read-ahead gives
/// up early, and an abandoned transfer may be stopped just then.
fn worth_an_own_attempt(err: &MediaFetchError) -> bool {
    *err != MediaFetchError::RateLimited
}

/// One response on its way to a viewer.
struct Delivery {
    relay: Relay,
    file: MediaFile,
    wanted: Wanted,
    layout: Layout,
    /// Next byte the viewer gets.
    pos: u64,
    piece: Piece,
    body: BoxStream<'static, Result<Bytes, MediaFetchError>>,
    /// `body` comes from a transfer that somebody else had started.
    joined: bool,
    began: Instant,
    /// Session and duration when this is a segment.
    segment: Option<(String, f64)>,
}

impl Delivery {
    async fn next(&mut self) -> Option<Result<Bytes, MediaFetchError>> {
        while self.pos <= self.wanted.end {
            if self.pos > self.piece.end {
                self.piece = self
                    .relay
                    .piece_at(&self.file, self.wanted, self.layout, self.pos);
                match self
                    .relay
                    .open_piece(&self.file, self.piece, self.pos)
                    .await
                {
                    Ok(opened) => (self.body, self.joined) = opened,
                    Err(err) => return Some(Err(err)),
                }
            }
            let err = match self.body.next().await {
                Some(Ok(mut bytes)) => {
                    let room = self.wanted.end + 1 - self.pos;
                    bytes.truncate(usize::try_from(room).unwrap_or(usize::MAX));
                    self.pos += bytes.len() as u64;
                    if self.pos > self.wanted.end {
                        if let Some((session, secs)) = &self.segment {
                            let elapsed = self.began.elapsed();
                            self.relay.delivered(session, &self.file, *secs, elapsed);
                        }
                    }
                    return Some(Ok(bytes));
                }
                Some(Err(err)) => err,
                None => MediaFetchError::Upstream("media ended early".into()),
            };
            // The viewer's own transfer has tried again already. From here on it is the player's
            // turn, or a googlevideo in trouble gets a multiple of the requests.
            if !self.joined || !worth_an_own_attempt(&err) {
                return Some(Err(err));
            }
            self.piece = Piece {
                start: self.pos,
                end: self.piece.end.min(self.wanted.end),
                kept: false,
            };
            match self
                .relay
                .open_piece(&self.file, self.piece, self.pos)
                .await
            {
                Ok(opened) => (self.body, self.joined) = opened,
                Err(err) => return Some(Err(err)),
            }
        }
        None
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::super::ranges::fake::{FakeFile, FakeUpstream, Step};
    use super::*;

    const VIDEO: u32 = 298;
    const BETTER: u32 = 299;
    const AUDIO: u32 = 140;
    const MOVIE: u32 = 18;
    const MIB: u64 = 1024 * 1024;

    /// A 100 second video in 5 second segments.
    pub(in crate::tube) fn upstream() -> FakeUpstream {
        FakeUpstream::new(vec![
            FakeFile::new(VIDEO, Some(720), &[(100_000, 5_000); 20]),
            FakeFile::new(BETTER, Some(1080), &[(200_000, 5_000); 20]),
            FakeFile::new(AUDIO, None, &[(80_000, 10_000); 10]),
            FakeFile::new(MOVIE, Some(360), &[(6 * MIB as u32, 100_000)]),
        ])
    }

    fn relay_over(upstream: &Arc<FakeUpstream>, cache: u64) -> Relay {
        let (_, shutdown) = watch::channel(false);
        let source: Arc<dyn RangeUpstream> = Arc::clone(upstream) as _;
        Relay::new(MediaCache::new(cache), source, 10 * MIB, shutdown)
    }

    pub(in crate::tube) fn setup(upstream: FakeUpstream) -> (Arc<FakeUpstream>, Relay) {
        let upstream = Arc::new(upstream);
        let relay = relay_over(&upstream, 64 * MIB);
        (upstream, relay)
    }

    fn exact((start, end): (u64, u64)) -> Wanted {
        Wanted {
            start,
            end,
            open_ended: false,
        }
    }

    fn segment(up: &FakeUpstream, itag: u32, n: usize) -> (u64, u64) {
        let file = up.file(itag);
        let head_end = file.index().1;
        let head = file.bytes(0, head_end);
        let map = SegmentMap::parse(&head, file.index().0, file.file.len).expect("map");
        map.range(n).expect("segment")
    }

    /// Takes a range the way a player does and checks every byte.
    async fn try_take(
        relay: &Relay,
        up: &FakeUpstream,
        session: &str,
        itag: u32,
        wanted: Wanted,
    ) -> Result<(), MediaFetchError> {
        let file = up.file(itag);
        let mut body = std::pin::pin!(relay.open(session, &file.file, wanted).await?);
        let mut got = Vec::new();
        while let Some(bytes) = body.next().await {
            got.extend_from_slice(&bytes?);
        }
        assert!(
            got == file.bytes(wanted.start, wanted.end),
            "wrong bytes ({}) for {wanted:?}",
            got.len()
        );
        Ok(())
    }

    async fn take(relay: &Relay, up: &FakeUpstream, session: &str, itag: u32, wanted: Wanted) {
        let taken = try_take(relay, up, session, itag, wanted).await;
        taken.expect("arrives");
    }

    async fn take_segment(relay: &Relay, up: &FakeUpstream, itag: u32, n: usize) {
        take(relay, up, "s", itag, exact(segment(up, itag, n))).await;
    }

    /// Everything the background is doing has been done.
    async fn settled(relay: &Relay) {
        let all = relay.inner.queue.acquire_many(AHEAD_QUEUED as u32);
        let all = tokio::time::timeout(Duration::from_secs(5), all).await;
        drop(all.expect("read-ahead finishes").expect("open"));
    }

    fn segments(
        up: &FakeUpstream,
        itag: u32,
        numbers: std::ops::RangeInclusive<usize>,
    ) -> Vec<(u64, u64)> {
        numbers.map(|n| segment(up, itag, n)).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn viewers_share_a_transfer_and_a_rewind_needs_none() {
        let (up, gate) = upstream().gated();
        let (up, relay) = setup(up);
        // Not at the start of a segment: nothing is fetched ahead of it.
        let wanted = exact((200_000, 280_000));
        let file = &up.file(VIDEO).file;
        let mut first = Box::pin(relay.open("a", file, wanted).await.expect("opens"));
        let mut second = Box::pin(relay.open("b", file, wanted).await.expect("opens"));
        for body in [&mut first, &mut second] {
            let bytes = body.next().await.expect("bytes").expect("ok");
            assert_eq!(bytes.len(), 1_000, "before the rest has arrived");
        }
        gate.add_permits(100);
        for body in [first, second] {
            let rest: Vec<_> = body.collect().await;
            let len: usize = rest.iter().map(|b| b.as_ref().expect("ok").len()).sum();
            assert_eq!(len, 79_001);
        }
        take(&relay, &up, "a", VIDEO, wanted).await;
        let same = up
            .ranges(VIDEO)
            .into_iter()
            .filter(|r| *r == (200_000, 280_000));
        assert_eq!(same.count(), 1);
    }

    #[tokio::test]
    async fn index_and_init_come_from_one_request() {
        let (up, relay) = setup(upstream());
        let (index_start, index_end) = up.file(AUDIO).index();
        take(&relay, &up, "s", AUDIO, exact((index_start, index_end))).await;
        take(&relay, &up, "s", AUDIO, exact((0, 699))).await;
        settled(&relay).await;
        assert_eq!(
            up.ranges(AUDIO),
            [(0, index_end), segment(&up, AUDIO, 0)],
            "and the first segment is on its way"
        );
    }

    #[tokio::test]
    async fn stays_ahead_of_a_steady_viewer() {
        let (up, relay) = setup(upstream());
        take(&relay, &up, "s", VIDEO, exact(up.file(VIDEO).index())).await;
        settled(&relay).await;
        for (n, ahead) in [(0, 1), (1, 3), (2, 5), (3, 6), (4, 7)] {
            let before = up.ranges(VIDEO);
            assert!(
                before.contains(&segment(&up, VIDEO, n)),
                "{n} is there already"
            );
            take_segment(&relay, &up, VIDEO, n).await;
            settled(&relay).await;
            assert_eq!(
                up.ranges(VIDEO)[1..],
                segments(&up, VIDEO, 0..=ahead),
                "after {n}"
            );
        }
        // The end of the file ends it.
        for n in 5..20 {
            take_segment(&relay, &up, VIDEO, n).await;
            settled(&relay).await;
        }
        assert_eq!(up.ranges(VIDEO)[1..], segments(&up, VIDEO, 0..=19));
    }

    #[tokio::test]
    async fn one_segment_ahead_is_enough_once_the_buffer_is_full() {
        let (up, relay) = setup(upstream());
        for n in 0..6 {
            take_segment(&relay, &up, VIDEO, n).await;
            settled(&relay).await;
            for viewer in lock(&relay.inner.viewers).values_mut() {
                let track = viewer.tracks[1].as_mut().expect("video");
                track.asked_at -= Duration::from_secs(5);
            }
        }
        assert_eq!(up.ranges(VIDEO).last(), Some(&segment(&up, VIDEO, 6)));
    }

    #[tokio::test]
    async fn after_a_jump_or_on_a_slow_link_only_the_next_segment_is_fetched() {
        let (up, relay) = setup(upstream());
        for n in 0..4 {
            take_segment(&relay, &up, VIDEO, n).await;
            settled(&relay).await;
        }
        take_segment(&relay, &up, VIDEO, 12).await;
        settled(&relay).await;
        assert_eq!(up.ranges(VIDEO).last(), Some(&segment(&up, VIDEO, 13)));
        assert!(!up.ranges(VIDEO).contains(&segment(&up, VIDEO, 14)));

        for n in 13..15 {
            let file = &up.file(VIDEO).file;
            relay.delivered("s", file, 5.0, Duration::from_secs(4));
            take_segment(&relay, &up, VIDEO, n).await;
            settled(&relay).await;
        }
        assert_eq!(up.ranges(VIDEO).last(), Some(&segment(&up, VIDEO, 15)));
    }

    #[tokio::test]
    async fn large_segments_are_not_piled_up() {
        let up = FakeUpstream::new(vec![FakeFile::new(
            VIDEO,
            Some(720),
            &[(3_000_000, 5_000); 8],
        )]);
        // An eighth of the cache per track.
        let up = Arc::new(up);
        let relay = relay_over(&up, 32 * MIB);
        for n in 0..3 {
            take_segment(&relay, &up, VIDEO, n).await;
            settled(&relay).await;
        }
        assert_eq!(up.ranges(VIDEO).last(), Some(&segment(&up, VIDEO, 3)));
    }

    #[tokio::test]
    async fn a_viewer_who_moved_on_or_left_gets_nothing_fetched() {
        let (up, relay) = setup(upstream());
        take_segment(&relay, &up, VIDEO, 0).await;
        settled(&relay).await;
        // All slots are taken while the viewer jumps.
        let slots = relay.inner.running.acquire_many(AHEAD_RUNNING as u32).await;
        take_segment(&relay, &up, VIDEO, 5).await;
        take_segment(&relay, &up, VIDEO, 15).await;
        drop(slots);
        settled(&relay).await;
        assert!(!up.ranges(VIDEO).contains(&segment(&up, VIDEO, 6)));
        assert!(up.ranges(VIDEO).contains(&segment(&up, VIDEO, 16)));

        let file = &up.file(VIDEO).file;
        assert!(relay.is_still_ahead("s", file, 16, Because::Following));
        for viewer in lock(&relay.inner.viewers).values_mut() {
            viewer.seen -= VIEWER_IDLE;
        }
        for because in [Because::Following, Because::Opening] {
            assert!(!relay.is_still_ahead("s", file, 16, because));
        }
    }

    #[tokio::test]
    async fn viewers_do_not_wait_for_a_full_queue() {
        let (up, relay) = setup(upstream());
        take_segment(&relay, &up, VIDEO, 0).await;
        settled(&relay).await;
        let _all = relay.inner.queue.acquire_many(AHEAD_QUEUED as u32).await;
        take_segment(&relay, &up, VIDEO, 5).await;
        assert_eq!(up.ranges(VIDEO).last(), Some(&segment(&up, VIDEO, 5)));
    }

    #[tokio::test]
    async fn read_ahead_rests_when_googlevideo_has_trouble() {
        for trouble in [Step::Status(429), Step::Status(500), Step::Close(10)] {
            let (up, relay) = setup(upstream());
            take_segment(&relay, &up, VIDEO, 0).await;
            settled(&relay).await;
            up.script([Step::Serve, trouble]);
            take_segment(&relay, &up, VIDEO, 5).await;
            settled(&relay).await;
            assert!(relay.inner.is_resting(), "{trouble:?}");
            let before = up.asked().len();
            take_segment(&relay, &up, VIDEO, 6).await;
            settled(&relay).await;
            assert_eq!(
                up.asked().len(),
                before + 1,
                "only what the viewer asked for"
            );

            end_rest(&relay, Duration::ZERO);
            take_segment(&relay, &up, VIDEO, 7).await;
            settled(&relay).await;
            assert!(up.ranges(VIDEO).contains(&segment(&up, VIDEO, 8)));
        }
    }

    #[tokio::test]
    async fn an_unknown_index_is_not_asked_for_during_a_rest() {
        let (up, relay) = setup(upstream());
        relay.inner.rest_after(&MediaFetchError::RateLimited);
        take_segment(&relay, &up, VIDEO, 7).await;
        settled(&relay).await;
        assert_eq!(up.ranges(VIDEO), [segment(&up, VIDEO, 7)]);

        // What the player reads itself is used.
        take(&relay, &up, "s", VIDEO, exact(up.file(VIDEO).index())).await;
        settled(&relay).await;
        assert_eq!(up.asked().len(), 2);
        let (start, end) = segment(&up, VIDEO, 7);
        assert_eq!(relay.segment_end(&up.file(VIDEO).file, start), Some(end));
    }

    /// The rest is over since `ago`.
    fn end_rest(relay: &Relay, ago: Duration) {
        let mut rest = lock(&relay.inner.rest);
        rest.as_mut().expect("a rest").until = Instant::now() - ago;
    }

    #[tokio::test]
    async fn rests_grow_only_while_youtube_keeps_asking() {
        let (_, relay) = setup(upstream());
        let slow_down = MediaFetchError::RateLimited;
        let failed = MediaFetchError::Upstream("HTTP 500".into());
        let rest_after = |err| {
            relay.inner.rest_after(err);
            let until = lock(&relay.inner.rest).expect("a rest").until;
            (until - Instant::now()).as_secs_f64().ceil() as u64
        };
        assert_eq!(rest_after(&slow_down), 2);
        assert_eq!(
            rest_after(&slow_down),
            2,
            "the second answer came during the rest"
        );
        for (err, secs) in [
            (&slow_down, 4),
            (&slow_down, 8),
            (&failed, 2),
            (&failed, 2),
            (&slow_down, 16),
            (&slow_down, 32),
            (&slow_down, 64),
            (&slow_down, 64),
        ] {
            end_rest(&relay, Duration::ZERO);
            assert_eq!(rest_after(err), secs);
        }
        for err in [&slow_down, &failed] {
            end_rest(&relay, LONGEST_REST);
            assert_eq!(rest_after(err), 2);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_googlevideo_gets_few_requests_however_often_the_player_asks() {
        for (trouble, most) in [
            (Step::Status(429), 1),
            (Step::Status(503), 1),
            (Step::Status(500), 2),
            (Step::Silent, 2),
            (Step::Close(1_000), 2),
        ] {
            let (up, relay) = setup(upstream());
            up.script([trouble; 200]);
            let range = segment(&up, VIDEO, 3);
            for _ in 0..4 {
                let taken = try_take(&relay, &up, "s", VIDEO, exact(range)).await;
                assert!(taken.is_err());
                settled(&relay).await;
            }
            let all = up.ranges(VIDEO);
            let same = all.iter().filter(|(_, end)| *end == range.1).count();
            assert_eq!(same, 4 * most, "{trouble:?}");
            // The index and the next segment, once.
            assert!(all.len() <= same + 2, "{trouble:?}: {all:?}");
        }
    }

    #[tokio::test]
    async fn a_viewer_outlasts_a_transfer_that_was_only_read_ahead() {
        let (up, relay) = setup(upstream());
        let file = up.file(VIDEO).file.clone();
        relay.learn(&file).await.expect("index");
        let range = (200_000, 250_000);
        let wanted = exact(range);
        // The read-ahead gives up at once, the viewer who joined it does not.
        up.script([Step::Unreachable, Step::Status(500)]);
        let ahead = relay.fetch_ahead(&file, Some(range));
        let (ahead, ()) = tokio::join!(ahead, take(&relay, &up, "s", VIDEO, wanted));
        assert!(ahead.is_none());
        assert_eq!(up.ranges(VIDEO)[1..], [range; 3]);

        // Unless YouTube asks to slow down: then the player is told.
        end_rest(&relay, Duration::ZERO);
        let range = (300_000, 350_000);
        let wanted = exact(range);
        up.script([Step::Status(429)]);
        let ahead = relay.fetch_ahead(&file, Some(range));
        let viewer = try_take(&relay, &up, "s", VIDEO, wanted);
        let (ahead, viewer) = tokio::join!(ahead, viewer);
        assert!(ahead.is_none());
        assert_eq!(viewer, Err(MediaFetchError::RateLimited));
        assert_eq!(up.ranges(VIDEO)[4..], [range]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_shared_transfer_that_breaks_for_good_is_finished_for_the_viewer() {
        let (up, gate) = upstream().gated();
        let (up, relay) = setup(up);
        let file = up.file(VIDEO).file.clone();
        relay.learn(&file).await.expect("index");
        let range = segment(&up, VIDEO, 19);
        up.script([Step::Close(30_000), Step::Status(500)]);
        let ahead = relay.fetch_ahead(&file, Some(range));
        let viewer = async {
            let body = relay.open("s", &file, exact(range)).await;
            gate.add_permits(100);
            body.expect("opens").collect::<Vec<_>>().await
        };
        let (ahead, viewer) = tokio::join!(ahead, viewer);
        assert!(ahead.is_none());
        let got = viewer.into_iter().flat_map(|bytes| bytes.expect("bytes"));
        assert!(got.eq(up.file(VIDEO).bytes(range.0, range.1)));
        let missing = (range.0 + 30_000, range.1);
        assert_eq!(up.ranges(VIDEO)[1..], [range, missing, missing]);

        // The viewer's own transfer has tried twice. After that the player has to know.
        up.script([Step::Close(30_000), Step::Status(500)]);
        let range = (50_000, 99_999);
        let taken = try_take(&relay, &up, "s", VIDEO, exact(range)).await;
        assert!(matches!(taken, Err(MediaFetchError::Upstream(_))));
        assert_eq!(up.ranges(VIDEO)[4..], [range, (80_000, range.1)]);
    }

    #[tokio::test]
    async fn a_quality_switch_goes_on_where_the_viewer_is() {
        let (up, relay) = setup(upstream());
        take(&relay, &up, "s", VIDEO, exact(up.file(VIDEO).index())).await;
        for n in 0..3 {
            take_segment(&relay, &up, VIDEO, n).await;
        }
        take(&relay, &up, "s", BETTER, exact(up.file(BETTER).index())).await;
        settled(&relay).await;
        assert_eq!(
            up.ranges(BETTER),
            [(0, up.file(BETTER).index().1), segment(&up, BETTER, 3)]
        );
        let picks = relay.start_picks();
        assert_eq!(picks.video.len(), 1, "a switch is not a first choice");
        assert_eq!(picks.video[0].height, 720);
    }

    #[tokio::test]
    async fn an_index_this_server_never_saw_is_read_first() {
        let (up, relay) = setup(upstream());
        take_segment(&relay, &up, VIDEO, 7).await;
        settled(&relay).await;
        let head = (0, up.file(VIDEO).index().1);
        let expected = [segment(&up, VIDEO, 7), head, segment(&up, VIDEO, 8)];
        assert_eq!(up.ranges(VIDEO), expected);
    }

    #[tokio::test]
    async fn requests_without_an_end_keep_only_their_start() {
        let (up, relay) = setup(upstream());
        let len = up.file(MOVIE).file.len;
        let from = |start| Wanted {
            start,
            end: len - 1,
            open_ended: true,
        };
        take(&relay, &up, "s", MOVIE, from(0)).await;
        let cells = [0, 1, 2, 3].map(|n| (n * MIB, (n + 1) * MIB - 1));
        let direct = (4 * MIB, len - 1);
        assert_eq!(up.ranges(MOVIE), [&cells[..], &[direct]].concat());
        assert_eq!(relay.inner.cache.stats().bytes, 4 * MIB);

        // Opened again: the start is there. Then from the middle of a known part.
        take(&relay, &up, "s", MOVIE, from(0)).await;
        assert_eq!(up.ranges(MOVIE)[5..], [direct]);
        take(&relay, &up, "s", MOVIE, from(3 * MIB + 5)).await;
        let new = &up.ranges(MOVIE)[6..];
        assert_eq!(new[0].0, 4 * MIB, "{new:?}");

        // A whole file asked for with its end is not kept either.
        take(&relay, &up, "s", MOVIE, exact((0, len - 1))).await;
        assert!(relay.inner.cache.stats().bytes <= 7 * MIB);
    }

    fn warm(up: &FakeUpstream, itag: u32, segment: bool) -> WarmFile {
        WarmFile {
            file: up.file(itag).file.clone(),
            segment,
        }
    }

    #[tokio::test]
    async fn a_warm_start_leaves_nothing_to_wait_for() {
        let (up, relay) = setup(upstream());
        let files = vec![
            warm(&up, VIDEO, true),
            warm(&up, BETTER, false),
            warm(&up, AUDIO, true),
        ];
        relay.warm_start(files, 31.0);
        settled(&relay).await;
        let head = |itag| (0, up.file(itag).index().1);
        let probe = (MIB + MIB / 4, MIB + MIB / 4);
        let sorted = |itag| {
            let mut ranges = up.ranges(itag);
            ranges.sort_unstable();
            ranges
        };
        assert_eq!(sorted(VIDEO), [head(VIDEO), segment(&up, VIDEO, 6), probe]);
        assert_eq!(sorted(BETTER), [head(BETTER)]);
        assert_eq!(sorted(AUDIO), [head(AUDIO), segment(&up, AUDIO, 3)]);

        // The player opens the video there.
        let asked = up.asked().len();
        for itag in [VIDEO, AUDIO] {
            take(&relay, &up, "s", itag, exact(up.file(itag).index())).await;
            take(&relay, &up, "s", itag, exact((0, 699))).await;
        }
        settled(&relay).await;
        assert_eq!(
            up.asked().len(),
            asked,
            "no request, and no guess at another place"
        );
        take_segment(&relay, &up, VIDEO, 6).await;
        settled(&relay).await;
        assert_eq!(up.ranges(VIDEO)[3..], [segment(&up, VIDEO, 7)]);

        // The session is known to be good now.
        relay.warm_start(vec![warm(&up, BETTER, false)], 0.0);
        settled(&relay).await;
        assert_eq!(up.ranges(BETTER), [head(BETTER)]);
    }

    #[tokio::test]
    async fn a_limited_session_is_found_before_the_viewer_gets_there() {
        let (up, relay) = setup(upstream());
        up.limited(&[1]);
        relay.warm_start(vec![warm(&up, VIDEO, true)], 0.0);
        settled(&relay).await;
        assert_eq!((up.refused(), up.renewals()), (vec![1], 1));
        for n in 0..20 {
            take_segment(&relay, &up, VIDEO, n).await;
        }
        settled(&relay).await;
        assert_eq!(up.refused(), [1], "nobody was refused again");
    }

    #[tokio::test]
    async fn without_a_cache_nothing_is_fetched_ahead() {
        let up = Arc::new(upstream());
        let relay = relay_over(&up, 0);
        relay.warm_start(vec![warm(&up, VIDEO, true)], 0.0);
        take(&relay, &up, "s", VIDEO, exact(up.file(VIDEO).index())).await;
        take_segment(&relay, &up, VIDEO, 0).await;
        settled(&relay).await;
        assert_eq!(up.asked().len(), 2);
    }

    #[tokio::test]
    async fn nothing_starts_during_shutdown() {
        let up = Arc::new(upstream());
        let (stop, shutdown) = watch::channel(false);
        let source: Arc<dyn RangeUpstream> = Arc::clone(&up) as _;
        let relay = Relay::new(MediaCache::new(64 * MIB), source, MIB, shutdown);
        stop.send_replace(true);
        relay.warm_start(vec![warm(&up, VIDEO, true)], 0.0);
        settled(&relay).await;
        assert_eq!(up.asked(), []);
    }

    #[tokio::test]
    async fn the_number_of_remembered_viewers_is_bounded() {
        let (up, relay) = setup(upstream());
        let file = &up.file(VIDEO).file;
        for n in 0..MAX_VIEWERS + 10 {
            let mut viewers = lock(&relay.inner.viewers);
            viewer_entry(&mut viewers, &n.to_string(), &file.video_id, Instant::now());
        }
        let viewers = lock(&relay.inner.viewers);
        assert_eq!(viewers.len(), MAX_VIEWERS);
        assert!(!viewers.contains_key(&("0".into(), file.video_id.clone())));
    }

    #[test]
    fn first_choices_are_ranked_by_how_often_they_were_made() {
        let mut recent = VecDeque::new();
        for pick in [1, 2, 2, 3, 1, 4] {
            remember(&mut recent, pick);
        }
        assert_eq!(ranked(&recent), [1, 2, 4, 3]);
        for _ in 0..PICKS_KEPT {
            remember(&mut recent, 9);
        }
        assert_eq!(ranked(&recent), [9]);
    }
}
