//! Bounded in-memory cache of upstream media that can be read while it is still arriving.
//!
//! Every googlevideo transfer runs once, on its own task, whoever asks for it: the first viewer
//! gets bytes as soon as YouTube sends them, a second viewer of the same segment joins the same
//! transfer, and a rewind is answered from memory. Read-ahead uses the same door, so a segment
//! fetched early is simply already there when the player asks.

use bytes::Bytes;
use futures::stream::BoxStream;
use futures::{Stream, StreamExt};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tokio::sync::watch;

/// A finished body nobody has read for this long is dropped even when there is room.
pub const IDLE_TTL: Duration = Duration::from_secs(15 * 60);
/// A transfer everybody walked away from is given this long before it is stopped.
pub const ABANDON_GRACE: Duration = Duration::from_millis(if cfg!(test) { 60 } else { 3_000 });
/// An abandoned transfer with less than this left to go is finished anyway.
pub const ABANDON_FINISH_BYTES: u64 = 1024 * 1024;
const SWEEP_EVERY: Duration = Duration::from_secs(60);
/// What an entry counts on top of its bytes. It costs memory and time to look after even when it
/// holds a single byte, so the limit also has to bound their number.
const ENTRY_BYTES: u64 = 4096;

/// Why a transfer could not start or did not finish.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MediaFetchError {
    /// The upstream URL was refused and could not be renewed (`403` / `410`).
    Expired,
    /// YouTube is rate limiting (`429`) or every client is cooling down.
    RateLimited,
    /// Upstream has no such range or segment (`404` / `416`).
    NotFound,
    Upstream(String),
}

impl std::fmt::Display for MediaFetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Expired => f.write_str("stream URL expired"),
            Self::RateLimited => f.write_str("rate limited by YouTube"),
            Self::NotFound => f.write_str("no such range or segment"),
            Self::Upstream(msg) => f.write_str(msg),
        }
    }
}

impl std::error::Error for MediaFetchError {}

/// An upstream response whose headers have arrived.
pub struct Upstream {
    /// Exact body length when upstream declared one.
    pub len: Option<u64>,
    pub content_type: Option<String>,
    pub body: BoxStream<'static, Result<Bytes, MediaFetchError>>,
}

/// Who a transfer is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    /// A viewer is waiting. Stopped when every reader has left (see [`ABANDON_GRACE`]).
    Play,
    /// Read-ahead. Always finished.
    Warm,
}

#[derive(Clone, Debug)]
enum Phase {
    /// Waiting for the response headers.
    Opening,
    Streaming,
    Done,
    Failed(MediaFetchError),
}

#[derive(Clone, Debug)]
struct Progress {
    received: u64,
    phase: Phase,
}

#[derive(Default)]
struct Head {
    len: Option<u64>,
    content_type: Option<String>,
}

/// One upstream body, shared by everybody reading it.
pub struct SharedBody {
    head: Mutex<Head>,
    /// Chunks in order, each with the offset of its first byte.
    chunks: Mutex<Vec<(u64, Bytes)>>,
    progress: watch::Sender<Progress>,
    readers: AtomicUsize,
    /// Set once a `Play` reader joins a `Warm` transfer or the other way round.
    keep: std::sync::atomic::AtomicBool,
    last_used: Mutex<Instant>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl SharedBody {
    fn new(intent: Intent) -> Self {
        Self {
            head: Mutex::new(Head::default()),
            chunks: Mutex::new(Vec::new()),
            progress: watch::Sender::new(Progress {
                received: 0,
                phase: Phase::Opening,
            }),
            readers: AtomicUsize::new(0),
            keep: std::sync::atomic::AtomicBool::new(intent == Intent::Warm),
            last_used: Mutex::new(Instant::now()),
        }
    }

    /// A finished body made of bytes already in hand.
    pub fn ready(content_type: Option<String>, bytes: Bytes) -> Self {
        let len = bytes.len() as u64;
        let body = Self::new(Intent::Warm);
        *lock(&body.head) = Head {
            len: Some(len),
            content_type,
        };
        if len > 0 {
            lock(&body.chunks).push((0, bytes));
        }
        body.progress.send_replace(Progress {
            received: len,
            phase: Phase::Done,
        });
        body
    }

    fn touch(&self) {
        *lock(&self.last_used) = Instant::now();
    }

    /// Declared or final length.
    pub fn len(&self) -> Option<u64> {
        let progress = self.progress.borrow();
        match progress.phase {
            Phase::Done => Some(progress.received),
            _ => {
                drop(progress);
                lock(&self.head).len
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == Some(0)
    }

    pub fn content_type(&self) -> Option<String> {
        lock(&self.head).content_type.clone()
    }

    /// Bytes received so far.
    pub fn received(&self) -> u64 {
        self.progress.borrow().received
    }

    /// What the body takes up of the cache.
    fn size(&self) -> u64 {
        self.received() + ENTRY_BYTES
    }

    pub fn is_done(&self) -> bool {
        matches!(self.progress.borrow().phase, Phase::Done)
    }

    fn is_finished(&self) -> bool {
        matches!(self.progress.borrow().phase, Phase::Done | Phase::Failed(_))
    }

    fn append(&self, chunk: &[u8]) {
        // Copied, because a chunk is a slice of a larger read buffer. Keeping the slice would
        // keep the whole buffer, and the cache would hold far more than it counts.
        let chunk = Bytes::copy_from_slice(chunk);
        let len = chunk.len() as u64;
        let mut chunks = lock(&self.chunks);
        let at = self.progress.borrow().received;
        chunks.push((at, chunk));
        drop(chunks);
        self.progress.send_modify(|p| p.received += len);
    }

    /// Bytes from `pos` on that already arrived (at most one chunk).
    fn chunk_at(&self, pos: u64) -> Option<Bytes> {
        let chunks = lock(&self.chunks);
        let idx = chunks
            .partition_point(|(at, _)| *at <= pos)
            .checked_sub(1)?;
        let (at, bytes) = &chunks[idx];
        let skip = usize::try_from(pos - at).ok()?;
        (skip < bytes.len()).then(|| bytes.slice(skip..))
    }

    /// Waits until the response headers are in.
    async fn opened(&self) -> Result<(), MediaFetchError> {
        let mut rx = self.progress.subscribe();
        let seen = rx
            .wait_for(|p| !matches!(p.phase, Phase::Opening))
            .await
            .map_err(|_| MediaFetchError::Upstream("transfer was dropped".into()))?;
        match &seen.phase {
            Phase::Failed(err) => Err(err.clone()),
            _ => Ok(()),
        }
    }

    /// Streams `start..=end` (to the end of the body when `end` is `None`), waiting for bytes
    /// that have not arrived yet.
    pub fn read(
        self: &Arc<Self>,
        start: u64,
        end: Option<u64>,
    ) -> impl Stream<Item = Result<Bytes, MediaFetchError>> + Send + 'static {
        let reader = Reader::join(self);
        let rx = self.progress.subscribe();
        futures::stream::unfold(
            (reader, rx, start, false),
            move |(reader, mut rx, pos, stop)| async move {
                if stop || end.is_some_and(|end| pos > end) {
                    return None;
                }
                loop {
                    if let Some(mut bytes) = reader.body.chunk_at(pos) {
                        if let Some(end) = end {
                            let room = usize::try_from(end - pos + 1).unwrap_or(usize::MAX);
                            bytes.truncate(room);
                        }
                        let next = pos + bytes.len() as u64;
                        return Some((Ok(bytes), (reader, rx, next, false)));
                    }
                    let state = rx.borrow_and_update().clone();
                    if state.received > pos {
                        continue;
                    }
                    match state.phase {
                        Phase::Done => return None,
                        Phase::Failed(err) => return Some((Err(err), (reader, rx, pos, true))),
                        Phase::Opening | Phase::Streaming => {
                            if rx.changed().await.is_err() {
                                let err = MediaFetchError::Upstream("transfer was dropped".into());
                                return Some((Err(err), (reader, rx, pos, true)));
                            }
                        }
                    }
                }
            },
        )
    }

    /// The whole body in one piece.
    pub async fn bytes(self: &Arc<Self>) -> Result<Bytes, MediaFetchError> {
        let mut parts = Vec::new();
        let mut body = std::pin::pin!(self.read(0, None));
        while let Some(part) = body.next().await {
            parts.push(part?);
        }
        if parts.len() == 1 {
            return Ok(parts.swap_remove(0));
        }
        let mut out = Vec::with_capacity(parts.iter().map(Bytes::len).sum());
        for part in parts {
            out.extend_from_slice(&part);
        }
        Ok(out.into())
    }
}

/// Keeps a transfer alive while somebody reads it.
struct Reader {
    body: Arc<SharedBody>,
}

impl Reader {
    fn join(body: &Arc<SharedBody>) -> Self {
        body.readers.fetch_add(1, Ordering::AcqRel);
        body.touch();
        Self {
            body: Arc::clone(body),
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.body.touch();
        self.body.readers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Counters for the admin health card and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MediaCacheStats {
    pub entries: usize,
    pub bytes: u64,
    pub max_bytes: u64,
    /// Opens answered by a finished or running transfer.
    pub hits: u64,
    pub misses: u64,
}

struct Inner {
    max_bytes: u64,
    entries: Mutex<HashMap<String, Arc<SharedBody>>>,
    hits: AtomicU64,
    misses: AtomicU64,
    sweeping: std::sync::atomic::AtomicBool,
}

impl Inner {
    fn remove_exact(&self, key: &str, body: &Arc<SharedBody>) {
        let mut entries = lock(&self.entries);
        if entries.get(key).is_some_and(|b| Arc::ptr_eq(b, body)) {
            entries.remove(key);
        }
    }

    /// Drops idle bodies, then the least recently used ones until the rest fits.
    fn evict(&self) {
        let mut entries = lock(&self.entries);
        let now = Instant::now();
        let idle = |b: &SharedBody| b.is_finished() && b.readers.load(Ordering::Acquire) == 0;
        entries.retain(|_, b| {
            !(idle(b) && now.saturating_duration_since(*lock(&b.last_used)) > IDLE_TTL)
        });
        let mut total: u64 = entries.values().map(|b| b.size()).sum();
        if total <= self.max_bytes {
            return;
        }
        let mut candidates: Vec<(Instant, u64, String)> = entries
            .iter()
            .filter(|(_, b)| idle(b))
            .map(|(k, b)| (*lock(&b.last_used), b.size(), k.clone()))
            .collect();
        candidates.sort_by_key(|(at, _, _)| *at);
        for (_, size, key) in candidates {
            if total <= self.max_bytes {
                break;
            }
            entries.remove(&key);
            total -= size;
        }
    }
}

/// The cache. Cheap to clone.
#[derive(Clone)]
pub struct MediaCache {
    inner: Arc<Inner>,
}

impl MediaCache {
    /// `max_bytes == 0` keeps nothing once it was read, but concurrent readers still share one
    /// transfer.
    pub fn new(max_bytes: u64) -> Self {
        Self {
            inner: Arc::new(Inner {
                max_bytes,
                entries: Mutex::new(HashMap::new()),
                hits: AtomicU64::new(0),
                misses: AtomicU64::new(0),
                sweeping: std::sync::atomic::AtomicBool::new(false),
            }),
        }
    }

    pub fn max_bytes(&self) -> u64 {
        self.inner.max_bytes
    }

    pub fn stats(&self) -> MediaCacheStats {
        let entries = lock(&self.inner.entries);
        MediaCacheStats {
            entries: entries.len(),
            bytes: entries.values().map(|b| b.received()).sum(),
            max_bytes: self.inner.max_bytes,
            hits: self.inner.hits.load(Ordering::Relaxed),
            misses: self.inner.misses.load(Ordering::Relaxed),
        }
    }

    /// A body that is finished or on its way, without starting anything.
    pub fn peek(&self, key: &str) -> Option<Arc<SharedBody>> {
        lock(&self.inner.entries)
            .get(key)
            .filter(|b| !matches!(b.progress.borrow().phase, Phase::Failed(_)))
            .cloned()
    }

    /// Stores bytes that arrived some other way.
    pub fn put(&self, key: &str, content_type: Option<String>, bytes: Bytes) -> Arc<SharedBody> {
        let body = Arc::new(SharedBody::ready(content_type, bytes));
        lock(&self.inner.entries).insert(key.to_string(), Arc::clone(&body));
        self.inner.evict();
        self.start_sweeper();
        body
    }

    /// Joins the transfer for `key`, or starts it with `fetch`. Returns once the response
    /// headers are in, or with the error that prevented them. Failures are not remembered: the
    /// next call tries again.
    pub async fn open<F, Fut>(
        &self,
        key: &str,
        intent: Intent,
        fetch: F,
    ) -> Result<Arc<SharedBody>, MediaFetchError>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<Upstream, MediaFetchError>> + Send + 'static,
    {
        let (body, started) = {
            let mut entries = lock(&self.inner.entries);
            match entries
                .get(key)
                .filter(|b| !matches!(b.progress.borrow().phase, Phase::Failed(_)))
            {
                Some(found) => (Arc::clone(found), false),
                None => {
                    let body = Arc::new(SharedBody::new(intent));
                    entries.insert(key.to_string(), Arc::clone(&body));
                    (body, true)
                }
            }
        };
        if intent == Intent::Warm {
            body.keep.store(true, Ordering::Release);
        }
        // Counted as a reader until the caller has its stream, so the transfer is not stopped
        // in between.
        let _hold = Reader::join(&body);
        if started {
            self.inner.misses.fetch_add(1, Ordering::Relaxed);
            let inner = Arc::clone(&self.inner);
            tokio::spawn(transfer(inner, key.to_string(), Arc::clone(&body), fetch()));
            self.start_sweeper();
        } else {
            self.inner.hits.fetch_add(1, Ordering::Relaxed);
        }
        body.opened().await?;
        Ok(body)
    }

    /// Runs while there is something to sweep, so an idle server gives the memory back.
    fn start_sweeper(&self) {
        if self.inner.sweeping.swap(true, Ordering::AcqRel) {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.inner.sweeping.store(false, Ordering::Release);
            return;
        };
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        handle.spawn(async move {
            loop {
                tokio::time::sleep(SWEEP_EVERY).await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                inner.evict();
                let entries = lock(&inner.entries);
                if entries.is_empty() {
                    inner.sweeping.store(false, Ordering::Release);
                    return;
                }
            }
        });
    }
}

/// Resolves once nobody has read `body` for [`ABANDON_GRACE`] and it is not worth finishing.
async fn abandoned(body: &SharedBody) {
    loop {
        tokio::time::sleep(ABANDON_GRACE / 3).await;
        if body.keep.load(Ordering::Acquire) || body.readers.load(Ordering::Acquire) > 0 {
            continue;
        }
        if lock(&body.last_used).elapsed() < ABANDON_GRACE {
            continue;
        }
        let nearly_done = lock(&body.head)
            .len
            .is_some_and(|len| len.saturating_sub(body.received()) <= ABANDON_FINISH_BYTES);
        if !nearly_done {
            return;
        }
    }
}

async fn transfer<Fut>(inner: Arc<Inner>, key: String, body: Arc<SharedBody>, fetch: Fut)
where
    Fut: Future<Output = Result<Upstream, MediaFetchError>> + Send + 'static,
{
    // A panicking or cancelled transfer must not leave readers waiting.
    struct FailOnDrop<'a>(&'a Inner, &'a str, &'a Arc<SharedBody>);
    impl Drop for FailOnDrop<'_> {
        fn drop(&mut self) {
            if !self.2.is_finished() {
                fail(
                    self.0,
                    self.1,
                    self.2,
                    MediaFetchError::Upstream("transfer stopped".into()),
                );
            }
        }
    }
    let _guard = FailOnDrop(&inner, &key, &body);
    let run = async {
        let mut upstream = fetch.await?;
        *lock(&body.head) = Head {
            len: upstream.len,
            content_type: upstream.content_type.take(),
        };
        body.progress.send_modify(|p| p.phase = Phase::Streaming);
        while let Some(chunk) = upstream.body.next().await {
            let mut chunk = chunk?;
            if let Some(len) = upstream.len {
                let room = usize::try_from(len - body.received()).unwrap_or(usize::MAX);
                chunk.truncate(room);
            }
            if !chunk.is_empty() {
                body.append(&chunk);
            }
            if upstream.len == Some(body.received()) {
                return Ok(());
            }
        }
        match upstream.len {
            Some(len) if body.received() < len => Err(MediaFetchError::Upstream(format!(
                "upstream stopped after {} of {len} bytes",
                body.received()
            ))),
            _ => Ok(()),
        }
    };
    let outcome = tokio::select! {
        biased;
        res = run => res,
        () = abandoned(&body) => Err(MediaFetchError::Upstream("nobody is watching".into())),
    };
    match outcome {
        Ok(()) => {
            body.touch();
            body.progress.send_modify(|p| p.phase = Phase::Done);
            inner.evict();
        }
        Err(err) => fail(&inner, &key, &body, err),
    }
}

fn fail(inner: &Inner, key: &str, body: &Arc<SharedBody>, err: MediaFetchError) {
    inner.remove_exact(key, body);
    body.progress
        .send_modify(|p| p.phase = Phase::Failed(err.clone()));
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    fn upstream(
        len: Option<u64>,
        rx: mpsc::UnboundedReceiver<Result<Bytes, MediaFetchError>>,
    ) -> Upstream {
        Upstream {
            len,
            content_type: Some("video/mp4".into()),
            body: futures::stream::unfold(rx, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            })
            .boxed(),
        }
    }

    async fn collect(
        stream: impl Stream<Item = Result<Bytes, MediaFetchError>>,
    ) -> Result<Vec<u8>, MediaFetchError> {
        let mut stream = std::pin::pin!(stream);
        let mut out = Vec::new();
        while let Some(item) = stream.next().await {
            out.extend_from_slice(&item?);
        }
        Ok(out)
    }

    fn whole(bytes: &'static [u8]) -> Upstream {
        Upstream {
            len: Some(bytes.len() as u64),
            content_type: None,
            body: futures::stream::iter([Ok(Bytes::from_static(bytes))]).boxed(),
        }
    }

    #[tokio::test]
    async fn readers_share_one_transfer_and_see_bytes_as_they_arrive() {
        let cache = MediaCache::new(1024);
        let (tx, rx) = mpsc::unbounded_channel();
        let first = cache
            .open("k", Intent::Play, move || async move {
                Ok(upstream(Some(6), rx))
            })
            .await
            .expect("opens on headers, before any byte");
        let second = cache
            .open("k", Intent::Play, || async {
                panic!("a second transfer was started")
            })
            .await
            .expect("joins");
        assert_eq!(first.len(), Some(6));
        assert_eq!(first.content_type().as_deref(), Some("video/mp4"));

        let mut early = Box::pin(first.read(0, None));
        tx.send(Ok(Bytes::from_static(b"abc"))).unwrap();
        assert_eq!(early.next().await.unwrap().unwrap(), "abc");

        let tail = tokio::spawn(collect(second.read(2, Some(4))));
        tx.send(Ok(Bytes::from_static(b"def"))).unwrap();
        assert_eq!(tail.await.unwrap().unwrap(), b"cde");
        assert_eq!(early.next().await.unwrap().unwrap(), "def");
        assert!(early.next().await.is_none());
        assert!(first.is_done());
        let stats = cache.stats();
        assert_eq!((stats.hits, stats.misses, stats.bytes), (1, 1, 6));
    }

    #[tokio::test]
    async fn failures_reach_every_reader_and_are_not_remembered() {
        let cache = MediaCache::new(1024);
        let err = cache
            .open("k", Intent::Play, || async {
                Err(MediaFetchError::Expired)
            })
            .await
            .err();
        assert_eq!(err, Some(MediaFetchError::Expired));
        assert!(cache.peek("k").is_none());

        let (tx, rx) = mpsc::unbounded_channel();
        let body = cache
            .open("k", Intent::Play, move || async move {
                Ok(upstream(Some(6), rx))
            })
            .await
            .unwrap();
        tx.send(Ok(Bytes::from_static(b"abc"))).unwrap();
        drop(tx);
        let err = collect(body.read(0, None)).await.unwrap_err();
        assert!(matches!(err, MediaFetchError::Upstream(m) if m.contains("3 of 6")));

        let body = cache
            .open("k", Intent::Play, || async { Ok(whole(b"fresh")) })
            .await
            .unwrap();
        assert_eq!(body.bytes().await.unwrap(), "fresh");
    }

    #[tokio::test]
    async fn a_panicking_fetch_does_not_leave_anybody_waiting() {
        let cache = MediaCache::new(1024);
        let res = cache
            .open("k", Intent::Play, || async {
                tokio::task::yield_now().await;
                panic!("boom")
            })
            .await;
        assert!(matches!(res.err(), Some(MediaFetchError::Upstream(_))));
        assert!(cache.peek("k").is_none());
    }

    #[tokio::test]
    async fn evicts_the_least_recently_used_but_never_what_is_being_read() {
        // Room for two of them.
        let cache = MediaCache::new(2 * ENTRY_BYTES + 10);
        cache.put("a", None, Bytes::from_static(b"aaaa"));
        tokio::time::sleep(Duration::from_millis(5)).await;
        let b = cache.put("b", None, Bytes::from_static(b"bbbb"));
        let mut reading = Box::pin(cache.peek("a").unwrap().read(0, None));
        tokio::time::sleep(Duration::from_millis(5)).await;
        drop(b);
        cache.put("c", None, Bytes::from_static(b"cccc"));
        assert!(cache.peek("a").is_some(), "being read");
        assert!(cache.peek("b").is_none(), "oldest idle body goes first");
        assert!(cache.peek("c").is_some());
        assert_eq!(reading.next().await.unwrap().unwrap(), "aaaa");
        assert_eq!(cache.stats().bytes, 8);
    }

    #[tokio::test]
    async fn the_number_of_tiny_entries_is_limited_too() {
        let cache = MediaCache::new(10 * ENTRY_BYTES);
        for n in 0..50 {
            cache.put(&n.to_string(), None, Bytes::from_static(b"a"));
        }
        assert_eq!(cache.stats().entries, 9);
        assert!(cache.peek("49").is_some(), "the newest one stays");
    }

    #[tokio::test]
    async fn keeps_what_arrived_and_not_the_buffer_it_arrived_in() {
        struct ReadBuffer(Arc<Vec<u8>>);
        impl AsRef<[u8]> for ReadBuffer {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
        let buffer = Arc::new(vec![7; 64 * 1024]);
        let read = Bytes::from_owner(ReadBuffer(Arc::clone(&buffer)));
        let arrived = Upstream {
            len: Some(3),
            content_type: None,
            body: futures::stream::iter([Ok(read.slice(10..13))]).boxed(),
        };
        drop(read);
        let cache = MediaCache::new(1024 * 1024);
        let body = cache
            .open("k", Intent::Play, || async { Ok(arrived) })
            .await
            .unwrap();
        assert_eq!(body.bytes().await.unwrap(), vec![7; 3]);
        assert!(cache.peek("k").is_some());
        assert_eq!(Arc::strong_count(&buffer), 1, "nothing holds the buffer");
    }

    #[tokio::test]
    async fn a_disabled_cache_still_shares_and_then_forgets() {
        let cache = MediaCache::new(0);
        let body = cache
            .open("k", Intent::Play, || async { Ok(whole(b"data")) })
            .await
            .unwrap();
        assert_eq!(body.bytes().await.unwrap(), "data");
        cache.inner.evict();
        assert_eq!(cache.stats().entries, 0);
    }

    #[tokio::test]
    async fn transfers_nobody_watches_are_stopped_unless_they_are_read_ahead() {
        let cache = MediaCache::new(u64::MAX);
        for (key, intent, kept) in [("play", Intent::Play, false), ("warm", Intent::Warm, true)] {
            let (tx, rx) = mpsc::unbounded_channel();
            let body = cache
                .open(key, intent, move || async move {
                    Ok(upstream(Some(64 * 1024 * 1024), rx))
                })
                .await
                .unwrap();
            tx.send(Ok(Bytes::from_static(b"abc"))).unwrap();
            drop(body);
            tokio::time::sleep(ABANDON_GRACE * 4).await;
            assert_eq!(cache.peek(key).is_some(), kept, "{key}");
            assert_eq!(tx.is_closed(), !kept, "{key}");
        }
    }

    #[tokio::test]
    async fn never_serves_more_than_upstream_declared() {
        let cache = MediaCache::new(1024);
        let body = cache
            .open("k", Intent::Play, || async {
                Ok(Upstream {
                    len: Some(3),
                    content_type: None,
                    body: futures::stream::iter([Ok(Bytes::from_static(b"abcdef"))]).boxed(),
                })
            })
            .await
            .unwrap();
        assert_eq!(body.bytes().await.unwrap(), "abc");
        assert_eq!(body.len(), Some(3));
    }
}
