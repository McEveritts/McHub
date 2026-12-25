//! One byte range of a googlevideo file, kept going whatever happens upstream.
//!
//! A transfer that stalls or breaks continues from the missing byte, a refused URL is renewed,
//! and a short upstream hiccup is retried, so the reader only sees bytes or a final error. The
//! player asks again as well, and the attempts multiply: here they stay few.

use super::cache::TubeCache;
use super::media_cache::{MediaFetchError, Upstream};
use super::service::FormatRemintCache;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use futures::StreamExt;
use mchub_youtube::{
    classify_media_status, ClientProfile, DirectRangeStreamSource, MediaFormat, MediaStatus,
    RangeRequest, StreamSource, YouTubeEngine, YouTubeError, LIMITED_SESSION_BYTES,
    MAX_MEDIA_REMINTS,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Connections one transfer may use up before it is given up, however far it gets with each.
const MAX_RECONNECTS: u32 = 12;

const fn ms(millis: u64) -> Duration {
    Duration::from_millis(if cfg!(test) { millis / 50 } else { millis })
}

/// How hard a transfer tries.
#[derive(Clone, Copy, Debug)]
pub struct Patience {
    /// Longest wait for the response headers.
    open: Duration,
    /// Longest wait for the next bytes of a body.
    stall: Duration,
    /// Longest wait for either when there is no other attempt left.
    last: Duration,
    /// Pauses before another attempt after a failure.
    retry: &'static [Duration],
    /// The same when YouTube asks to slow down.
    slow_down: &'static [Duration],
    /// Whether any byte makes up for the failures before it, or only a complete response.
    lenient: bool,
}

impl Patience {
    /// Somebody is waiting. A cold file takes YouTube up to half a second, so silence is mostly
    /// a dead connection and a second one helps. That one gets the rest of the 8 seconds after
    /// which the player gives up. When YouTube asks to slow down, the player is told to wait.
    pub const VIEWER: Self = Self {
        open: ms(2_500),
        stall: ms(1_500),
        last: ms(5_000),
        retry: &[ms(100)],
        slow_down: &[],
        lenient: false,
    };
    /// Nobody is waiting yet: one attempt. A viewer who joins and sees it fail makes his own.
    pub const AHEAD: Self = Self {
        last: ms(2_500),
        retry: &[],
        ..Self::VIEWER
    };
    /// A download that may take its time.
    pub const ARCHIVE: Self = Self {
        open: ms(20_000),
        stall: ms(20_000),
        last: ms(20_000),
        retry: &[ms(1_000), ms(4_000), ms(10_000)],
        slow_down: &[ms(5_000), ms(10_000), ms(15_000), ms(20_000), ms(25_000)],
        lenient: true,
    };
}

/// One encoded file of a video.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MediaFile {
    pub video_id: String,
    /// Client whose extraction offered the file (where its URL is looked up).
    pub client: String,
    pub itag: u32,
    pub xtags_hash: String,
    pub len: u64,
    pub is_video: bool,
}

impl MediaFile {
    /// `None` when the length is unknown: such a file cannot be cut into ranges.
    pub fn of(video_id: &str, client: &str, format: &MediaFormat) -> Option<Self> {
        Some(Self {
            video_id: video_id.to_string(),
            client: client.to_string(),
            itag: format.itag,
            xtags_hash: format.xtags_hash(),
            len: format.effective_content_length().filter(|len| *len > 0)?,
            is_video: format.is_video(),
        })
    }

    /// Names the encoded file. Every client offers the same bytes, so the client is left out.
    pub fn id(&self) -> String {
        format!(
            "vod:{}:{}:{}:{}",
            self.video_id, self.itag, self.xtags_hash, self.len
        )
    }

    /// Cache key of an inclusive byte range.
    pub fn key(&self, start: u64, end: u64) -> String {
        format!("{}:{start}-{end}", self.id())
    }
}

/// A playable URL and the client identity it must be fetched with.
#[derive(Clone, Debug)]
pub struct StreamUrl {
    pub format: MediaFormat,
    pub profile: ClientProfile,
}

/// The response to one range request.
pub struct RangeReply {
    pub status: u16,
    pub len: Option<u64>,
    pub content_type: Option<String>,
    pub body: BoxStream<'static, Result<Bytes, String>>,
}

/// Where bytes come from: googlevideo, or a script in tests.
pub trait RangeUpstream: Send + Sync + 'static {
    /// A URL that should still work and is not one of `refused`, without asking YouTube.
    fn known_url(&self, file: &MediaFile, refused: &[String]) -> Option<StreamUrl>;

    /// Asks YouTube for a fresh URL.
    fn renew_url<'a>(
        &'a self,
        file: &'a MediaFile,
    ) -> BoxFuture<'a, Result<StreamUrl, MediaFetchError>>;

    /// `url` was refused. Called before anything replaces it.
    fn note_refused(&self, file: &MediaFile, url: &StreamUrl);

    /// Bytes past [`LIMITED_SESSION_BYTES`] were served from `url`.
    fn note_served(&self, file: &MediaFile, url: &StreamUrl);

    /// Whether this session may be one that YouTube limits to the start of every file.
    fn may_be_limited(&self) -> bool;

    fn request<'a>(
        &'a self,
        url: &'a StreamUrl,
        start: u64,
        end: u64,
    ) -> BoxFuture<'a, Result<RangeReply, String>>;
}

/// The real thing.
pub struct EngineUpstream {
    engine: YouTubeEngine,
    remints: FormatRemintCache,
    /// Holds the URLs of songs across restarts.
    songs: TubeCache,
}

impl EngineUpstream {
    pub fn new(engine: YouTubeEngine, songs: TubeCache) -> Self {
        Self {
            engine,
            remints: FormatRemintCache::default(),
            songs,
        }
    }

    /// Drops the remembered URL of a song, in memory and on disk.
    fn forget_song(&self, video_id: &str) {
        self.engine.evict_cached_audio(video_id);
        let (songs, video_id) = (self.songs.clone(), video_id.to_string());
        let forget = move || {
            if let Err(err) = songs.invalidate_player(&video_id) {
                tracing::debug!(error = %err, video_id, "Failed to forget a song URL");
            }
        };
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => drop(handle.spawn_blocking(forget)),
            Err(_) => forget(),
        }
    }
}

impl RangeUpstream for EngineUpstream {
    fn known_url(&self, file: &MediaFile, refused: &[String]) -> Option<StreamUrl> {
        let MediaFile {
            video_id,
            client,
            itag,
            xtags_hash,
            ..
        } = file;
        let from_engine = |client: &str| {
            self.engine
                .lookup_cached_format(video_id, client, *itag, xtags_hash)
        };
        // A renewed URL goes first: the original one may have been refused.
        [
            self.remints.get(video_id, client, *itag, xtags_hash),
            self.remints
                .stand_in(video_id, client)
                .and_then(|other| from_engine(&other)),
            from_engine(client),
        ]
        .into_iter()
        .flatten()
        .find(|(format, _)| {
            format.effective_content_length() == Some(file.len) && !refused.contains(&format.url)
        })
        .map(|(format, profile)| StreamUrl { format, profile })
    }

    fn renew_url<'a>(
        &'a self,
        file: &'a MediaFile,
    ) -> BoxFuture<'a, Result<StreamUrl, MediaFetchError>> {
        Box::pin(async move {
            let renewed = self
                .engine
                .remint_format(&file.video_id, &file.client, file.itag, &file.xtags_hash)
                .await;
            match renewed {
                Ok((format, profile)) => {
                    if format.effective_content_length() != Some(file.len) {
                        return Err(MediaFetchError::Expired);
                    }
                    self.remints.put(
                        &file.video_id,
                        &file.client,
                        file.itag,
                        &file.xtags_hash,
                        format.clone(),
                        profile.clone(),
                    );
                    Ok(StreamUrl { format, profile })
                }
                Err(err) if err.is_bot_or_rate_limit() => Err(MediaFetchError::RateLimited),
                Err(err) => {
                    tracing::debug!(error = %err, video_id = %file.video_id, "Format re-mint failed");
                    Err(MediaFetchError::Expired)
                }
            }
        })
    }

    fn note_refused(&self, file: &MediaFile, url: &StreamUrl) {
        self.engine
            .note_media_refused(&file.video_id, &url.profile.key, &url.format);
        if !file.is_video {
            self.forget_song(&file.video_id);
        }
    }

    fn note_served(&self, file: &MediaFile, url: &StreamUrl) {
        self.engine
            .note_media_served(&file.video_id, &url.profile.key, &url.format);
    }

    fn may_be_limited(&self) -> bool {
        !self.engine.visitor_session().is_media_proven()
    }

    fn request<'a>(
        &'a self,
        url: &'a StreamUrl,
        start: u64,
        end: u64,
    ) -> BoxFuture<'a, Result<RangeReply, String>> {
        Box::pin(async move {
            let range = RangeRequest {
                start,
                end_inclusive: Some(end),
            };
            let resp = DirectRangeStreamSource::default()
                .fetch_range(self.engine.media_http(), &url.format, &url.profile, range)
                .await
                .map_err(|e| e.to_string())?;
            Ok(RangeReply {
                status: resp.status().as_u16(),
                len: resp.content_length(),
                content_type: resp
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string),
                body: resp
                    .bytes_stream()
                    .map(|item| item.map_err(|e| YouTubeError::from(e).to_string()))
                    .boxed(),
            })
        })
    }
}

/// Starts fetching `start..=end` of `file`. Returns when the first response is in; the body then
/// yields exactly the range or ends with an error. `chunk` is the largest single request
/// (googlevideo slows down bigger ones).
pub async fn open_range(
    upstream: Arc<dyn RangeUpstream>,
    file: MediaFile,
    (start, end): (u64, u64),
    chunk: u64,
    patience: Patience,
) -> Result<Upstream, MediaFetchError> {
    let mut transfer = Transfer {
        upstream,
        file,
        patience,
        chunk: chunk.max(1),
        url: None,
        refused: Vec::new(),
        body: None,
        pos: start,
        end,
        chunk_end: start,
        remints: 0,
        proven: false,
        failures: 0,
        slow_downs: 0,
        reconnects: 0,
    };
    let content_type = transfer.fetch_chunk().await?;
    Ok(Upstream {
        len: Some(end - start + 1),
        content_type,
        body: futures::stream::unfold(Some(transfer), |transfer| async move {
            let mut transfer = transfer?;
            match transfer.next().await? {
                Ok(bytes) => Some((Ok(bytes), Some(transfer))),
                Err(err) => Some((Err(err), None)),
            }
        })
        .boxed(),
    })
}

struct Transfer {
    upstream: Arc<dyn RangeUpstream>,
    file: MediaFile,
    patience: Patience,
    chunk: u64,
    url: Option<StreamUrl>,
    /// URLs refused since a request last succeeded completely.
    refused: Vec<String>,
    body: Option<BoxStream<'static, Result<Bytes, String>>>,
    /// Next byte to deliver.
    pos: u64,
    end: u64,
    /// Last byte the running response covers.
    chunk_end: u64,
    /// Fresh URLs asked for since a request last succeeded completely.
    remints: u8,
    /// `note_served` was called.
    proven: bool,
    /// Failed attempts since the last progress (see [`Patience::lenient`]).
    failures: usize,
    slow_downs: usize,
    reconnects: u32,
}

impl Transfer {
    /// Opens the next upstream response at `pos` and returns its content type. A refused URL is
    /// re-minted up to [`MAX_MEDIA_REMINTS`] times.
    async fn fetch_chunk(&mut self) -> Result<Option<String>, MediaFetchError> {
        let chunk_end = self.end.min(self.pos.saturating_add(self.chunk - 1));
        loop {
            let url = match self.url.take() {
                Some(url) => url,
                None => match self.upstream.known_url(&self.file, &self.refused) {
                    // Another request may have renewed it already.
                    Some(url) => url,
                    None if self.remints >= MAX_MEDIA_REMINTS => {
                        return Err(MediaFetchError::Expired)
                    }
                    None => {
                        self.remints += 1;
                        self.upstream.renew_url(&self.file).await?
                    }
                },
            };
            let asked = Instant::now();
            let reply = tokio::time::timeout(
                self.wait(self.patience.open),
                self.upstream.request(&url, self.pos, chunk_end),
            )
            .await
            .unwrap_or_else(|_| Err("no response".into()));
            let reply = match reply {
                Ok(reply) => reply,
                Err(msg) => {
                    self.url = Some(url);
                    self.failed(&msg).await?;
                    continue;
                }
            };
            tracing::debug!(
                video_id = %self.file.video_id,
                itag = self.file.itag,
                start = self.pos,
                end = chunk_end,
                status = reply.status,
                ttfb_ms = asked.elapsed().as_millis() as u64,
                "upstream media response"
            );
            match judge(&reply, chunk_end - self.pos + 1) {
                Verdict::Good(len) => {
                    self.url = Some(url);
                    self.chunk_end = self.pos + len - 1;
                    self.body = Some(reply.body);
                    return Ok(reply.content_type);
                }
                Verdict::Refused => {
                    self.upstream.note_refused(&self.file, &url);
                    self.refused.push(url.format.url);
                }
                Verdict::SlowDown => {
                    let Some(pause) = self.patience.slow_down.get(self.slow_downs) else {
                        return Err(MediaFetchError::RateLimited);
                    };
                    self.slow_downs += 1;
                    self.url = Some(url);
                    tokio::time::sleep(*pause).await;
                }
                Verdict::OutOfRange => return Err(MediaFetchError::NotFound),
                Verdict::Broken(msg) => {
                    self.url = Some(url);
                    self.failed(&msg).await?;
                }
            }
        }
    }

    /// The pause before another attempt, unless this was the last one.
    fn next_pause(&self) -> Option<Duration> {
        let pause = self.patience.retry.get(self.failures).copied();
        pause.filter(|_| self.reconnects < MAX_RECONNECTS)
    }

    /// How long to wait for upstream when `usual` is right as long as another attempt is left.
    fn wait(&self, usual: Duration) -> Duration {
        match self.next_pause() {
            Some(_) => usual,
            None => self.patience.last,
        }
    }

    /// Counts a failed attempt and waits before the next one.
    async fn failed(&mut self, msg: &str) -> Result<(), MediaFetchError> {
        tracing::debug!(
            video_id = %self.file.video_id,
            itag = self.file.itag,
            pos = self.pos,
            failures = self.failures,
            error = msg,
            "upstream media request failed"
        );
        let Some(pause) = self.next_pause() else {
            return Err(MediaFetchError::Upstream(format!(
                "Upstream media request failed: {msg}"
            )));
        };
        self.reconnects += 1;
        self.failures += 1;
        tokio::time::sleep(pause).await;
        Ok(())
    }

    async fn next(&mut self) -> Option<Result<Bytes, MediaFetchError>> {
        while self.pos <= self.end {
            let patience = self.wait(self.patience.stall);
            let Some(body) = self.body.as_mut() else {
                if let Err(err) = self.fetch_chunk().await {
                    return Some(Err(err));
                }
                continue;
            };
            let broken = match tokio::time::timeout(patience, body.next()).await {
                Ok(Some(Ok(mut bytes))) => {
                    let room = self.chunk_end + 1 - self.pos;
                    bytes.truncate(usize::try_from(room).unwrap_or(usize::MAX));
                    if bytes.is_empty() {
                        continue;
                    }
                    self.pos += bytes.len() as u64;
                    let complete = self.pos > self.chunk_end;
                    if complete || self.patience.lenient {
                        self.failures = 0;
                        self.slow_downs = 0;
                    }
                    if !self.proven && self.pos > LIMITED_SESSION_BYTES {
                        self.proven = true;
                        if let Some(url) = &self.url {
                            self.upstream.note_served(&self.file, url);
                        }
                    }
                    if complete {
                        self.body = None;
                        self.remints = 0;
                        self.refused.clear();
                    }
                    return Some(Ok(bytes));
                }
                Ok(Some(Err(msg))) => msg,
                Ok(None) => "upstream closed the connection early".into(),
                Err(_) => "upstream stopped sending data".into(),
            };
            self.body = None;
            if let Err(err) = self.failed(&broken).await {
                return Some(Err(err));
            }
        }
        None
    }
}

enum Verdict {
    /// Media, this many bytes of it (a server may answer with less than was asked for).
    Good(u64),
    Refused,
    SlowDown,
    OutOfRange,
    Broken(String),
}

/// Whether a response really is the wanted slice. Anything else must never be kept as media.
fn judge(reply: &RangeReply, wanted: u64) -> Verdict {
    match classify_media_status(reply.status) {
        MediaStatus::Ok => {}
        MediaStatus::Expired => return Verdict::Refused,
        MediaStatus::RateLimited => return Verdict::SlowDown,
        MediaStatus::RangeNotSatisfiable => return Verdict::OutOfRange,
        MediaStatus::Failed => return Verdict::Broken(format!("HTTP {}", reply.status)),
    }
    let is_media = |kind: &str| kind.starts_with("video/") || kind.starts_with("audio/");
    if reply.content_type.as_deref().is_some_and(|k| !is_media(k)) {
        return Verdict::Refused;
    }
    match reply.len {
        None => Verdict::Good(wanted),
        Some(len) if (1..=wanted).contains(&len) => Verdict::Good(len),
        Some(len) => Verdict::Broken(format!("{len} bytes instead of {wanted}")),
    }
}

/// A googlevideo that follows a script.
#[cfg(test)]
pub(super) mod fake {
    use super::super::segments::tests::mp4_head;
    use super::*;
    use std::collections::{HashSet, VecDeque};
    use std::sync::{Mutex, MutexGuard};
    use tokio::sync::Semaphore;

    /// How the next request is answered.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Step {
        Serve,
        Status(u16),
        Unreachable,
        /// Never answers.
        Silent,
        /// Answers after this long.
        Late(Duration),
        /// Ends the body after this many bytes.
        Close(u64),
        /// Breaks the connection after this many bytes.
        Break(u64),
        /// Sends nothing more after this many bytes.
        Stall(u64),
        /// Sends the rest this long after this many bytes.
        Pause(u64, Duration),
        /// Declares and sends only this many bytes.
        Short(u64),
        /// Declares more than was asked for.
        Long,
        /// `200` with a web page.
        Page,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Asked {
        pub itag: u32,
        pub url: u32,
        pub start: u64,
        pub end: u64,
    }

    /// One encoded file: some head bytes, then bytes that follow from their position.
    pub struct FakeFile {
        pub file: MediaFile,
        pub format: MediaFormat,
        head: Vec<u8>,
    }

    impl FakeFile {
        pub fn byte(&self, at: u64) -> u8 {
            match self.head.get(at as usize) {
                Some(byte) => *byte,
                None => (at ^ (at >> 8) ^ (at >> 16)) as u8 ^ self.file.itag as u8,
            }
        }

        pub fn bytes(&self, start: u64, end: u64) -> Vec<u8> {
            (start..=end).map(|at| self.byte(at)).collect()
        }

        /// `segments` are `(bytes, millis)`.
        pub fn new(itag: u32, height: Option<u32>, segments: &[(u32, u32)]) -> Self {
            let head = mp4_head(700, segments);
            let len = head.len() as u64 + segments.iter().map(|s| u64::from(s.0)).sum::<u64>();
            let format = serde_json::json!({
                "itag": itag,
                "url": "",
                "mime_type": if height.is_some() { "video/mp4" } else { "audio/mp4" },
                "codecs": if height.is_some() { "avc1.4d401f" } else { "mp4a.40.2" },
                "codec_family": if height.is_some() { "avc1" } else { "aac" },
                "kind": if height.is_some() { "video_only" } else { "audio_only" },
                "bitrate": 1000,
                "width": height.map(|h| h * 16 / 9),
                "height": height,
                "content_length": len,
                "init_range": { "start": 0, "end": 699 },
                "index_range": { "start": 700, "end": head.len() - 1 },
            });
            let format: MediaFormat = serde_json::from_value(format).expect("format");
            let file = MediaFile::of("video000001", "visionos", &format).expect("file");
            Self { file, format, head }
        }

        pub fn index(&self) -> (u64, u64) {
            (700, self.head.len() as u64 - 1)
        }
    }

    #[derive(Default)]
    struct State {
        script: VecDeque<Step>,
        asked: Vec<Asked>,
        /// Known without asking YouTube, best first.
        known: Vec<u32>,
        minted: u32,
        renewals: u32,
        renew_fails: Option<MediaFetchError>,
        /// Answer 403.
        dead: HashSet<u32>,
        /// Answer 403 past the first [`LIMITED_SESSION_BYTES`].
        limited: HashSet<u32>,
        refused: Vec<u32>,
        served: Vec<u32>,
    }

    pub struct FakeUpstream {
        files: Vec<FakeFile>,
        state: Mutex<State>,
        /// Each body sends its first 1000 bytes, then waits for a ticket.
        gate: Option<Arc<Semaphore>>,
    }

    impl FakeUpstream {
        pub fn new(files: Vec<FakeFile>) -> Self {
            Self {
                files,
                state: Mutex::new(State {
                    known: vec![1],
                    minted: 1,
                    ..State::default()
                }),
                gate: None,
            }
        }

        pub fn gated(mut self) -> (Self, Arc<Semaphore>) {
            let gate = Arc::new(Semaphore::new(0));
            self.gate = Some(Arc::clone(&gate));
            (self, gate)
        }

        fn state(&self) -> MutexGuard<'_, State> {
            self.state.lock().unwrap()
        }

        pub fn script(&self, steps: impl IntoIterator<Item = Step>) {
            self.state().script.extend(steps);
        }

        pub fn known(&self, urls: &[u32]) {
            let mut state = self.state();
            state.known = urls.to_vec();
            state.minted = urls.iter().copied().max().unwrap_or(0);
        }

        pub fn dead(&self, urls: &[u32]) {
            self.state().dead.extend(urls);
        }

        pub fn limited(&self, urls: &[u32]) {
            self.state().limited.extend(urls);
        }

        pub fn renew_fails(&self, err: MediaFetchError) {
            self.state().renew_fails = Some(err);
        }

        pub fn renewals(&self) -> u32 {
            self.state().renewals
        }

        pub fn refused(&self) -> Vec<u32> {
            self.state().refused.clone()
        }

        pub fn served(&self) -> Vec<u32> {
            self.state().served.clone()
        }

        pub fn asked(&self) -> Vec<Asked> {
            self.state().asked.clone()
        }

        /// First and last byte of every request for `itag`, in order.
        pub fn ranges(&self, itag: u32) -> Vec<(u64, u64)> {
            let asked = self.asked().into_iter();
            asked
                .filter(|a| a.itag == itag)
                .map(|a| (a.start, a.end))
                .collect()
        }

        pub fn file(&self, itag: u32) -> &FakeFile {
            let found = self.files.iter().find(|f| f.file.itag == itag);
            found.expect("a file with this itag")
        }

        fn url(&self, itag: u32, number: u32) -> StreamUrl {
            let mut format = self.file(itag).format.clone();
            format.url = number.to_string();
            StreamUrl {
                format,
                profile: serde_json::from_value(serde_json::json!({
                    "key": "visionos",
                    "client_name": "",
                    "client_version": "",
                    "innertube_client_id": 0,
                    "user_agent": "",
                }))
                .expect("profile"),
            }
        }
    }

    fn number(url: &StreamUrl) -> u32 {
        url.format.url.parse().expect("a fake URL")
    }

    impl RangeUpstream for FakeUpstream {
        fn known_url(&self, file: &MediaFile, refused: &[String]) -> Option<StreamUrl> {
            let known = self.state().known.clone();
            let usable = known.iter().find(|n| !refused.contains(&n.to_string()))?;
            Some(self.url(file.itag, *usable))
        }

        fn renew_url<'a>(
            &'a self,
            file: &'a MediaFile,
        ) -> BoxFuture<'a, Result<StreamUrl, MediaFetchError>> {
            Box::pin(async move {
                let number = {
                    let mut state = self.state();
                    state.renewals += 1;
                    if let Some(err) = &state.renew_fails {
                        return Err(err.clone());
                    }
                    state.minted += 1;
                    let number = state.minted;
                    state.known.insert(0, number);
                    number
                };
                Ok(self.url(file.itag, number))
            })
        }

        fn note_refused(&self, _: &MediaFile, url: &StreamUrl) {
            self.state().refused.push(number(url));
        }

        fn note_served(&self, _: &MediaFile, url: &StreamUrl) {
            self.state().served.push(number(url));
        }

        fn may_be_limited(&self) -> bool {
            self.state().served.is_empty()
        }

        fn request<'a>(
            &'a self,
            url: &'a StreamUrl,
            start: u64,
            end: u64,
        ) -> BoxFuture<'a, Result<RangeReply, String>> {
            Box::pin(async move {
                let itag = url.format.itag;
                let number = number(url);
                let step = {
                    let mut state = self.state();
                    state.asked.push(Asked {
                        itag,
                        url: number,
                        start,
                        end,
                    });
                    let beyond = start >= LIMITED_SESSION_BYTES && state.limited.contains(&number);
                    if beyond || state.dead.contains(&number) {
                        Step::Status(403)
                    } else {
                        state.script.pop_front().unwrap_or(Step::Serve)
                    }
                };
                let wanted = end - start + 1;
                let mut reply = RangeReply {
                    status: 200,
                    len: Some(wanted),
                    content_type: Some(self.file(itag).format.mime_type.clone()),
                    body: futures::stream::empty().boxed(),
                };
                if let Step::Late(wait) = step {
                    tokio::time::sleep(wait).await;
                }
                let (sent, then) = match step {
                    Step::Serve | Step::Page | Step::Late(_) => (wanted, None),
                    Step::Unreachable => return Err("connection refused".into()),
                    Step::Silent => return std::future::pending().await,
                    Step::Status(status) => {
                        reply.status = status;
                        reply.content_type = Some("text/plain".into());
                        return Ok(reply);
                    }
                    Step::Close(n) => (n, None),
                    Step::Break(n) => (
                        n,
                        Some(futures::stream::iter([Err("reset".into())]).boxed()),
                    ),
                    Step::Stall(n) => (n, Some(futures::stream::pending().boxed())),
                    Step::Pause(n, wait) => {
                        let rest = Bytes::from(self.file(itag).bytes(start + n, end));
                        let rest = async move {
                            tokio::time::sleep(wait).await;
                            Ok(rest)
                        };
                        (n, Some(futures::stream::once(rest).boxed()))
                    }
                    Step::Short(n) => {
                        reply.len = Some(n);
                        (n, None)
                    }
                    Step::Long => {
                        reply.len = Some(wanted + 1);
                        (wanted, None)
                    }
                };
                if let Step::Page = step {
                    reply.content_type = Some("text/html".into());
                }
                let bytes = Bytes::from(match sent {
                    0 => Vec::new(),
                    _ => self.file(itag).bytes(start, start + sent - 1),
                });
                let first = bytes.slice(..bytes.len().min(1000));
                let rest = bytes.slice(first.len()..);
                let gate = self.gate.clone();
                let body =
                    futures::stream::iter([first]).chain(futures::stream::once(async move {
                        if let Some(gate) = gate {
                            gate.acquire().await.expect("gate").forget();
                        }
                        rest
                    }));
                let body = body.filter(|b| std::future::ready(!b.is_empty())).map(Ok);
                reply.body = match then {
                    Some(then) => body.chain(then).boxed(),
                    None => body.boxed(),
                };
                Ok(reply)
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{Asked, FakeFile, FakeUpstream, Step};
    use super::*;

    const ITAG: u32 = 298;
    const MIB: u64 = 1024 * 1024;

    /// One 3 MiB file.
    fn upstream() -> Arc<FakeUpstream> {
        let file = FakeFile::new(ITAG, Some(720), &[(3 * MIB as u32, 5_000)]);
        Arc::new(FakeUpstream::new(vec![file]))
    }

    async fn fetch(
        upstream: &Arc<FakeUpstream>,
        range: (u64, u64),
        chunk: u64,
        patience: Patience,
    ) -> Result<Vec<u8>, MediaFetchError> {
        let file = upstream.file(ITAG).file.clone();
        let source: Arc<dyn RangeUpstream> = Arc::clone(upstream) as _;
        let opened = open_range(source, file, range, chunk, patience).await?;
        assert_eq!(opened.len, Some(range.1 - range.0 + 1));
        let mut body = opened.body;
        let mut out = Vec::new();
        while let Some(bytes) = body.next().await {
            out.extend_from_slice(&bytes?);
        }
        Ok(out)
    }

    /// Fetches `range` and checks every byte.
    async fn arrives_for(
        patience: Patience,
        upstream: &Arc<FakeUpstream>,
        range: (u64, u64),
        chunk: u64,
    ) {
        let got = fetch(upstream, range, chunk, patience).await;
        let got = got.expect("arrives");
        assert!(
            got == upstream.file(ITAG).bytes(range.0, range.1),
            "wrong bytes ({} of {})",
            got.len(),
            range.1 - range.0 + 1
        );
    }

    async fn arrives(upstream: &Arc<FakeUpstream>, range: (u64, u64), chunk: u64) {
        arrives_for(Patience::VIEWER, upstream, range, chunk).await;
    }

    #[tokio::test]
    async fn a_large_range_is_asked_for_in_chunks() {
        let up = upstream();
        arrives(&up, (100, 250_000), 100_000).await;
        assert_eq!(
            up.ranges(ITAG),
            [(100, 100_099), (100_100, 200_099), (200_100, 250_000)]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_broken_body_goes_on_at_the_missing_byte() {
        let up = upstream();
        up.script([
            Step::Break(70_000),
            Step::Close(50_000),
            Step::Stall(10),
            Step::Short(5_000),
        ]);
        arrives_for(Patience::ARCHIVE, &up, (0, 199_999), MIB).await;
        let starts: Vec<u64> = up.ranges(ITAG).iter().map(|r| r.0).collect();
        assert_eq!(starts, [0, 70_000, 120_000, 120_010, 125_010]);
        assert_eq!(up.renewals(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn a_viewer_does_not_notice_a_single_failure() {
        for step in [
            Step::Unreachable,
            Step::Silent,
            Step::Status(500),
            Step::Break(700),
            Step::Close(700),
            Step::Stall(700),
        ] {
            let up = upstream();
            up.script([step]);
            arrives(&up, (0, 9_999), MIB).await;
            assert_eq!(up.asked().len(), 2, "{step:?}");
        }
        // Once per request to YouTube: a long response may be hit more often.
        let up = upstream();
        up.script([Step::Break(700), Step::Serve].repeat(3));
        arrives(&up, (0, 9_999), 3_000).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_failing_googlevideo_is_not_asked_again_and_again() {
        for step in [
            Step::Unreachable,
            Step::Silent,
            Step::Status(500),
            Step::Break(700),
            Step::Close(700),
            Step::Stall(700),
        ] {
            for (patience, asked) in [(Patience::VIEWER, 2), (Patience::AHEAD, 1)] {
                let up = upstream();
                up.script([step; 100]);
                let failed = fetch(&up, (0, 99_999), MIB, patience).await;
                assert!(matches!(failed, Err(MediaFetchError::Upstream(_))));
                assert_eq!(up.asked().len(), asked, "{step:?}");
            }
        }
        for (step, asked) in [
            (Step::Status(500), Patience::ARCHIVE.retry.len() + 1),
            (Step::Close(1), MAX_RECONNECTS as usize + 1),
        ] {
            let up = upstream();
            up.script([step; 100]);
            let failed = fetch(&up, (0, 99_999), MIB, Patience::ARCHIVE).await;
            assert!(matches!(failed, Err(MediaFetchError::Upstream(_))));
            assert_eq!(up.asked().len(), asked, "{step:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_last_attempt_waits_for_a_slow_answer() {
        let slow = ms(4_000);
        for step in [Step::Late(slow), Step::Pause(700, slow)] {
            let up = upstream();
            up.script([step; 2]);
            arrives(&up, (0, 9_999), MIB).await;
            assert_eq!(up.asked().len(), 2, "{step:?}");
        }

        // The player gives up after 8 seconds without a byte.
        let began = tokio::time::Instant::now();
        let up = upstream();
        up.script([Step::Silent; 2]);
        let failed = fetch(&up, (0, 9_999), MIB, Patience::VIEWER).await;
        assert!(matches!(failed, Err(MediaFetchError::Upstream(_))));
        assert!(began.elapsed() < ms(8_000));
    }

    #[tokio::test]
    async fn a_refused_url_is_replaced_in_the_middle_of_a_response() {
        let up = upstream();
        // The second session is limited like the first: another client has to help.
        up.limited(&[1, 2]);
        arrives(&up, (0, 3 * MIB - 1), MIB).await;
        let asked = |url, start| Asked {
            itag: ITAG,
            url,
            start,
            end: start + MIB - 1,
        };
        assert_eq!(
            up.asked(),
            [
                asked(1, 0),
                asked(1, MIB),
                asked(2, MIB),
                asked(3, MIB),
                asked(3, 2 * MIB)
            ]
        );
        assert_eq!(up.refused(), [1, 2]);
        assert_eq!(up.served(), [3], "only bytes past the limit prove a URL");
    }

    #[tokio::test]
    async fn gives_up_when_new_urls_are_refused_too() {
        let up = upstream();
        up.dead(&[1, 2, 3, 4]);
        let failed = fetch(&up, (0, 999), MIB, Patience::VIEWER).await;
        assert_eq!(failed, Err(MediaFetchError::Expired));
        assert_eq!(up.renewals(), u32::from(MAX_MEDIA_REMINTS));

        let up = upstream();
        up.dead(&[1]);
        up.renew_fails(MediaFetchError::RateLimited);
        let failed = fetch(&up, (0, 999), MIB, Patience::VIEWER).await;
        assert_eq!(failed, Err(MediaFetchError::RateLimited));
    }

    #[tokio::test]
    async fn a_url_that_was_renewed_already_is_used_first() {
        let up = upstream();
        up.known(&[5, 4, 3]);
        up.dead(&[5, 4]);
        arrives(&up, (0, 999), MIB).await;
        assert_eq!(up.refused(), [5, 4]);
        assert_eq!(up.renewals(), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_download_presses_on_when_youtube_asks_to_slow_down() {
        for status in [429, 503] {
            for (patience, asked) in [
                (Patience::VIEWER, 1),
                (Patience::AHEAD, 1),
                (Patience::ARCHIVE, 6),
            ] {
                let up = upstream();
                up.script([Step::Status(status); 9]);
                let failed = fetch(&up, (0, 999), MIB, patience).await;
                assert_eq!(failed, Err(MediaFetchError::RateLimited));
                assert_eq!(up.asked().len(), asked);
            }
        }
        let up = upstream();
        up.script([Step::Status(429); 5]);
        arrives_for(Patience::ARCHIVE, &up, (0, 999), MIB).await;
    }

    #[tokio::test]
    async fn only_the_wanted_slice_of_media_is_passed_on() {
        let up = upstream();
        up.script([Step::Long, Step::Page]);
        arrives(&up, (0, 999), MIB).await;
        assert_eq!(up.refused(), [1], "the page counts as a refusal");

        let up = upstream();
        up.script([Step::Status(416)]);
        let failed = fetch(&up, (0, 999), MIB, Patience::VIEWER).await;
        assert_eq!(failed, Err(MediaFetchError::NotFound));
        assert_eq!(up.asked().len(), 1);
    }

    #[test]
    fn a_file_has_one_name_whoever_offers_it() {
        let format = FakeFile::new(ITAG, Some(720), &[(1_000, 5_000)]).format;
        let a = MediaFile::of("video000001", "visionos", &format).expect("file");
        let b = MediaFile::of("video000001", "tv_downgraded", &format).expect("file");
        assert_eq!(a.key(0, 9), b.key(0, 9));
        let mut dubbed = format.clone();
        dubbed.xtags = Some("lang=de".into());
        let dubbed = MediaFile::of("video000001", "visionos", &dubbed).expect("file");
        assert_ne!(a.key(0, 9), dubbed.key(0, 9));
        let mut unknown = format;
        unknown.content_length = None;
        assert_eq!(MediaFile::of("video000001", "visionos", &unknown), None);
    }
}
