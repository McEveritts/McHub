//! Broadcasts as HLS, for players and moments where DASH is not available.
//!
//! The browser gets one sealed URL per broadcast. Everything below it is a short relative name:
//! `master.m3u8`, `{rendition}/index.m3u8`, `{rendition}/{media sequence}.{ts|aac|vtt|mp4}`.
//! [`HlsHub`] keeps the upstream side once per broadcast, however many people watch: it polls
//! each playlist a player asks for at most every half target duration, resolves names to
//! upstream URLs, and extracts the stream again when YouTube stops accepting them. Segments go
//! through the shared [`MediaCache`].

use super::media_cache::{Intent, MediaCache, MediaFetchError, SharedBody, Upstream};
use super::proxy::{
    open_json, range_header, range_not_satisfiable, ranged_response_head, reextract_response,
    resolve_range, retry_later_response, seal_json, wait_shutdown, RangeSpec, RangeUnsatisfiable,
    SEALED_FORMAT_TTL_SECS,
};
use super::service::{TubeAuthUser, TubeStreamPermit};
use super::{now_unix, sha256_hex};
use crate::crypto::Crypto;
use crate::error::ApiError;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, Extensions, HeaderMap, HeaderValue, Method, StatusCode, Version};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::get;
use axum::Router;
use bytes::Bytes;
use futures::future::BoxFuture;
use futures::{FutureExt, Stream, StreamExt};
use mchub_models::is_valid_yt_video_id;
use mchub_youtube::hls::manifest_url_value;
use mchub_youtube::{
    validate_hls_manifest_url, ExtractedWatch, HlsContainer, HlsKind, HlsMaster, HlsMedia,
    HlsRendition, Lane, YouTubeEngine, YouTubeError,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::future::Future;
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{watch, Semaphore};
use tower_http::compression::CompressionLayer;
use url::Url;

/// Route prefix of the sealed HLS proxy.
pub const HLS_ROUTE_PREFIX: &str = "/api/hub/tube/hls";
const MASTER_FILE: &str = "master.m3u8";
const MEDIA_FILE: &str = "index.m3u8";
const PLAYLIST_MIME: &str = "application/vnd.apple.mpegurl";
const TOKEN_KIND: &str = "hls2";
const OLD_TOKEN_KIND: &str = "hls";

/// A master playlist older than this is fetched again for a new viewer: YouTube adds qualities
/// during the first minutes of a broadcast.
const MASTER_FRESH: Duration = Duration::from_secs(60);
/// Shortest time between two extractions that replace refused URLs of one broadcast.
const RENEW_GAP: Duration = Duration::from_secs(20);
/// A failure to locate a broadcast is repeated from memory for this long.
const FAILURE_MEMORY: Duration = Duration::from_secs(5);
/// URLs are renewed in the background when they expire within this time.
const RENEW_AHEAD_SECS: i64 = 10 * 60;
/// A broadcast nobody has asked about for this long is forgotten.
const BROADCAST_IDLE: Duration = Duration::from_secs(3 * 60);
const MAX_BROADCASTS: usize = 64;
const SWEEP_EVERY: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 60_000 });
/// A playlist request after a pause this long (in target durations) is a player starting.
const START_PAUSE_TARGETS: u32 = 4;
/// Read-ahead transfers running at once, all broadcasts together.
const MAX_WARMING: usize = 8;
/// Enough to look behind an ID3 tag and to see a second TS packet.
const SNIFF_BYTES: u64 = 1024;
const SNIFF_WAIT: Duration = Duration::from_secs(3);
/// Extension of segments that could not be recognised. Players then ask for the type.
const UNKNOWN_EXTENSION: &str = "bin";
const UNKNOWN_MIME: &str = "application/octet-stream";
/// Bits per second; see [`usual_first`].
const USUAL_FIRST_BANDWIDTH: u64 = 1_500_000;
/// Segments never change; the browser may keep them for a rewind.
const SEGMENT_CACHE: &str = "private, max-age=3600, immutable";

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

// =============================================================================================
// Sealed URLs
// =============================================================================================

/// One broadcast as seen by one user.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SealedHls {
    k: String,
    uid: String,
    vid: String,
    /// Which run of the broadcast: sequence numbers start over when the encoder is restarted.
    #[serde(default)]
    run: Option<String>,
    exp: i64,
}

/// The token format up to 0.2.3, which wrapped an upstream URL. Such tokens live for 6 hours, so
/// a player that was open during the update keeps going.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct OldSealedHls {
    k: String,
    uid: String,
    url: String,
    #[serde(default)]
    cl: Option<String>,
    is_playlist: bool,
    exp: i64,
}

/// The run a manifest URL belongs to (`None`: a recording, whose ids mean nothing).
fn run_of(url: &Url, video_id: &str) -> Option<String> {
    manifest_url_value(url, "id")
        .filter(|id| id.starts_with(video_id))
        .map(str::to_string)
}

/// `/api/hub/tube/hls/{sealed}/master.m3u8` for a video with an upstream HLS manifest.
pub fn master_url(
    crypto: &Crypto,
    user_id: &str,
    video_id: &str,
    upstream_url: &str,
) -> Option<String> {
    let url = validate_hls_manifest_url(upstream_url).ok()?;
    seal(crypto, user_id, video_id, run_of(&url, video_id))
        .map(|sealed| format!("{HLS_ROUTE_PREFIX}/{sealed}/{MASTER_FILE}"))
}

fn seal(crypto: &Crypto, user_id: &str, video_id: &str, run: Option<String>) -> Option<String> {
    seal_json(
        crypto,
        &SealedHls {
            k: TOKEN_KIND.to_string(),
            uid: user_id.to_string(),
            vid: video_id.to_string(),
            run,
            exp: now_unix() + SEALED_FORMAT_TTL_SECS,
        },
    )
}

// =============================================================================================
// Upstream
// =============================================================================================

/// Where a broadcast's master playlist is.
#[derive(Clone, Debug)]
pub struct HlsLocation {
    pub url: Url,
    /// Client whose headers the URLs expect.
    pub client: String,
}

/// YouTube as the hub needs it (tests use a fake).
pub trait HlsUpstream: Send + Sync + 'static {
    /// `renew` extracts the video again instead of using what is cached.
    fn locate(
        &self,
        video_id: String,
        renew: bool,
    ) -> BoxFuture<'static, Result<HlsLocation, MediaFetchError>>;

    /// The playlist and the URL its relative URIs start from.
    fn playlist(
        &self,
        url: Url,
        client: String,
    ) -> BoxFuture<'static, Result<(String, Url), MediaFetchError>>;

    fn segment(
        &self,
        url: String,
        client: String,
    ) -> BoxFuture<'static, Result<Upstream, MediaFetchError>>;
}

struct EngineUpstream(YouTubeEngine);

fn fetch_error(err: YouTubeError) -> MediaFetchError {
    match err {
        err if err.is_bot_or_rate_limit() => MediaFetchError::RateLimited,
        // The engine reports refused playlists (403 / 404 / 410) like this.
        YouTubeError::NotFound(_) => MediaFetchError::Expired,
        err => MediaFetchError::Upstream(err.to_string()),
    }
}

impl HlsUpstream for EngineUpstream {
    fn locate(
        &self,
        video_id: String,
        renew: bool,
    ) -> BoxFuture<'static, Result<HlsLocation, MediaFetchError>> {
        let engine = self.0.clone();
        async move {
            let found = if renew {
                engine.extract_watch(&video_id, true).await
            } else if let Some(known) = engine.cached_watch(&video_id) {
                // Asking the engine would tell it that somebody opens the video, but this may
                // be part of a guess.
                Ok(known)
            } else {
                engine.extract_play(&video_id, Lane::Playback).await
            };
            let watch = found.map_err(fetch_error)?;
            // A broadcast that ended may come back without HLS: the player has to open it anew.
            let url = watch
                .player
                .hls_manifest_url
                .as_deref()
                .and_then(|u| validate_hls_manifest_url(u).ok())
                .ok_or(MediaFetchError::Expired)?;
            Ok(HlsLocation {
                url,
                client: watch.client_profile.key.clone(),
            })
        }
        .boxed()
    }

    fn playlist(
        &self,
        url: Url,
        client: String,
    ) -> BoxFuture<'static, Result<(String, Url), MediaFetchError>> {
        let engine = self.0.clone();
        async move {
            engine
                .fetch_hls_playlist(url.as_str(), Some(&client))
                .await
                .map_err(fetch_error)
        }
        .boxed()
    }

    fn segment(
        &self,
        url: String,
        client: String,
    ) -> BoxFuture<'static, Result<Upstream, MediaFetchError>> {
        let engine = self.0.clone();
        async move {
            let url = validate_hls_manifest_url(&url).map_err(fetch_error)?;
            let mut req = engine.media_http().get(url).header("Accept", "*/*");
            if let Some(profile) = engine.client_profile(&client) {
                for (k, v) in profile.media_headers() {
                    req = req.header(k, v);
                }
            }
            let failed = |e: reqwest::Error| {
                MediaFetchError::Upstream(format!("segment request failed: {}", e.without_url()))
            };
            let resp = req.send().await.map_err(failed)?;
            match resp.status().as_u16() {
                200 | 206 => {}
                403 | 410 => return Err(MediaFetchError::Expired),
                404 | 416 => return Err(MediaFetchError::NotFound),
                429 | 503 => return Err(MediaFetchError::RateLimited),
                status => {
                    return Err(MediaFetchError::Upstream(format!(
                        "segment request failed (HTTP {status})"
                    )))
                }
            }
            Ok(Upstream {
                len: resp.content_length(),
                content_type: resp
                    .headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string),
                body: resp.bytes_stream().map(move |c| c.map_err(failed)).boxed(),
            })
        }
        .boxed()
    }
}

// =============================================================================================
// Flight
// =============================================================================================

type Landing<T> = watch::Receiver<Option<Result<T, MediaFetchError>>>;

/// One job at a time, its result for everybody who asked meanwhile. The job has its own task, so
/// a viewer who leaves does not take it away from the others.
struct Flight<T> {
    running: Arc<Mutex<Option<Landing<T>>>>,
}

impl<T> Default for Flight<T> {
    fn default() -> Self {
        Self {
            running: Arc::default(),
        }
    }
}

impl<T: Clone + Send + Sync + 'static> Flight<T> {
    async fn run<Fut>(&self, job: impl FnOnce() -> Fut) -> Result<T, MediaFetchError>
    where
        Fut: Future<Output = Result<T, MediaFetchError>> + Send + 'static,
    {
        struct Clear<T>(Arc<Mutex<Option<Landing<T>>>>);
        impl<T> Drop for Clear<T> {
            fn drop(&mut self) {
                *lock(&self.0) = None;
            }
        }
        let mut landing = {
            let mut running = lock(&self.running);
            match &*running {
                Some(landing) => landing.clone(),
                None => {
                    let (tx, rx) = watch::channel(None);
                    *running = Some(rx.clone());
                    let clear = Clear(Arc::clone(&self.running));
                    let job = job();
                    tokio::spawn(async move {
                        let result = job.await;
                        // Whoever asks from here on wants a new answer.
                        drop(clear);
                        tx.send_replace(Some(result));
                    });
                    rx
                }
            }
        };
        let landed = landing.wait_for(Option::is_some).await;
        landed
            .ok()
            .and_then(|r| r.clone())
            .unwrap_or_else(|| Err(MediaFetchError::Upstream("request was dropped".into())))
    }
}

// =============================================================================================
// Hub
// =============================================================================================

/// The upstream side of one broadcast at one point in time.
struct Source {
    /// Counts the extractions of this broadcast: a higher number has different signatures.
    extraction: u64,
    url: Url,
    client: String,
    expires: Option<i64>,
    master: HlsMaster,
    fetched: Instant,
}

#[derive(Default)]
struct BroadcastState {
    source: Option<Arc<Source>>,
    failed: Option<(Instant, MediaFetchError)>,
    renewed: Option<Instant>,
}

struct Broadcast {
    video_id: String,
    run: Option<String>,
    state: Mutex<BroadcastState>,
    locating: Flight<Arc<Source>>,
    tracks: Mutex<HashMap<String, Arc<Track>>>,
    last_used: Mutex<Instant>,
}

/// How recent a [`Source`] has to be.
#[derive(Clone, Copy)]
enum Need {
    Any,
    FreshMaster,
    /// The URLs of this extraction were refused.
    NewerThan(u64),
}

struct Snapshot {
    media: HlsMedia,
    /// [`Source::extraction`] its URLs belong to.
    extraction: u64,
    client: String,
    fetched: Instant,
}

impl Snapshot {
    /// A player may ask again after half a target duration when nothing had changed
    /// (RFC 8216, 6.3.4). More often is never useful.
    fn is_fresh(&self) -> bool {
        self.media.ended || self.fetched.elapsed() < self.media.target / 2
    }

    /// Still good enough when YouTube does not answer for a moment.
    fn is_usable(&self) -> bool {
        self.media.ended || self.fetched.elapsed() < self.media.target * 3
    }
}

#[derive(Default)]
struct TrackState {
    snapshot: Option<Arc<Snapshot>>,
    container: Option<HlsContainer>,
    /// Last playlist request.
    polled: Option<Instant>,
    /// Last segment a viewer took.
    played: Option<(u64, Instant)>,
}

/// One rendition of a broadcast.
struct Track {
    id: String,
    kind: HlsKind,
    state: Mutex<TrackState>,
    refreshing: Flight<Arc<Snapshot>>,
}

impl Broadcast {
    /// The last segment a viewer took from any rendition of this kind within `recently`.
    fn playing(&self, kind: HlsKind, recently: Duration) -> Option<u64> {
        let tracks = lock(&self.tracks);
        let played = tracks
            .values()
            .filter(|t| t.kind == kind)
            .filter_map(|t| lock(&t.state).played);
        played
            .filter(|(_, at)| at.elapsed() < recently)
            .max_by_key(|(_, at)| *at)
            .map(|(n, _)| n)
    }
}

/// The segment a player will take first from a playlist it has just opened, given what it was
/// `playing` in another quality.
fn first_wanted(media: &HlsMedia, playing: Option<u64>) -> Option<u64> {
    let last = media.next_sequence().checked_sub(1)?;
    match playing.map(|n| (n + 1).min(last)) {
        Some(next) if next >= media.sequence => Some(next),
        _ => media.start_sequence(),
    }
}

impl Track {
    fn container(&self) -> Option<HlsContainer> {
        lock(&self.state).container
    }
}

/// What a file name below a rendition stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Item {
    Segment(u64),
    /// Something a playlist tag points at (an initialisation section).
    File(String),
}

impl Item {
    fn parse(file: &str) -> Option<Self> {
        let (stem, extension) = file.split_once('.')?;
        if extension.is_empty() || file.len() > 64 {
            return None;
        }
        if stem.bytes().all(|b| b.is_ascii_digit()) {
            stem.parse().ok().map(Self::Segment)
        } else {
            Some(Self::File(file.to_string()))
        }
    }

    fn url(&self, media: &HlsMedia) -> Option<String> {
        match self {
            Self::Segment(n) => media.segment_url(*n),
            Self::File(name) => media.file_url(name).map(str::to_string),
        }
    }
}

struct HubInner {
    upstream: Arc<dyn HlsUpstream>,
    media: MediaCache,
    broadcasts: Mutex<HashMap<String, Arc<Broadcast>>>,
    warming: Arc<Semaphore>,
    /// Video rendition a player chose first most recently: the best guess for the next one.
    first_choice: Mutex<Option<String>>,
}

/// Every broadcast somebody watches over HLS. Cheap to clone.
#[derive(Clone)]
pub struct HlsHub {
    inner: Arc<HubInner>,
}

impl HlsHub {
    pub fn new(engine: YouTubeEngine, media: MediaCache) -> Self {
        Self::with_upstream(Arc::new(EngineUpstream(engine)), media)
    }

    fn with_upstream(upstream: Arc<dyn HlsUpstream>, media: MediaCache) -> Self {
        Self {
            inner: Arc::new(HubInner {
                upstream,
                media,
                broadcasts: Mutex::default(),
                warming: Arc::new(Semaphore::new(MAX_WARMING)),
                first_choice: Mutex::default(),
            }),
        }
    }

    fn broadcast(&self, video_id: &str, run: Option<&str>) -> Arc<Broadcast> {
        let key = run.unwrap_or(video_id);
        let mut broadcasts = lock(&self.inner.broadcasts);
        if let Some(found) = broadcasts.get(key) {
            *lock(&found.last_used) = Instant::now();
            return Arc::clone(found);
        }
        if broadcasts.is_empty() {
            self.start_sweeper();
        }
        if broadcasts.len() >= MAX_BROADCASTS {
            let oldest = broadcasts
                .iter()
                .min_by_key(|(_, b)| *lock(&b.last_used))
                .map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                broadcasts.remove(&oldest);
            }
        }
        let new = Arc::new(Broadcast {
            video_id: video_id.to_string(),
            run: run.map(str::to_string),
            state: Mutex::default(),
            locating: Flight::default(),
            tracks: Mutex::default(),
            last_used: Mutex::new(Instant::now()),
        });
        broadcasts.insert(key.to_string(), Arc::clone(&new));
        new
    }

    /// Runs while there is something to forget.
    fn start_sweeper(&self) {
        let weak: Weak<HubInner> = Arc::downgrade(&self.inner);
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(SWEEP_EVERY).await;
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let mut broadcasts = lock(&inner.broadcasts);
                broadcasts.retain(|_, b| lock(&b.last_used).elapsed() < BROADCAST_IDLE);
                if broadcasts.is_empty() {
                    return;
                }
            }
        });
    }

    // ---- master ---------------------------------------------------------------------------

    async fn source(&self, b: &Arc<Broadcast>, need: Need) -> Result<Arc<Source>, MediaFetchError> {
        let enough = |s: &Source| match need {
            Need::Any => true,
            Need::FreshMaster => s.fetched.elapsed() < MASTER_FRESH,
            Need::NewerThan(extraction) => s.extraction > extraction,
        };
        let (current, failed) = {
            let state = lock(&b.state);
            let failed = state
                .failed
                .as_ref()
                .filter(|(at, _)| at.elapsed() < FAILURE_MEMORY)
                .map(|(_, err)| err.clone());
            (state.source.clone(), failed)
        };
        if let Some(source) = current.as_ref().filter(|s| enough(s)) {
            return Ok(Arc::clone(source));
        }
        let mut found = match failed {
            Some(err) => Err(err),
            None => self.reload(b, need).await,
        };
        if found.as_ref().is_ok_and(|s| !enough(s)) {
            // Joined a reload that only looked at the master again.
            found = self.reload(b, need).await;
        }
        match (found, need, current) {
            // An older master still plays.
            (Err(_), Need::FreshMaster, Some(current)) => Ok(current),
            (found, _, _) => found,
        }
    }

    async fn reload(&self, b: &Arc<Broadcast>, need: Need) -> Result<Arc<Source>, MediaFetchError> {
        let (hub, b) = (self.clone(), Arc::clone(b));
        let flight = Arc::clone(&b);
        flight
            .locating
            .run(move || async move {
                let result = hub.load_source(&b, need).await;
                let mut state = lock(&b.state);
                match &result {
                    Ok(source) => {
                        state.source = Some(Arc::clone(source));
                        state.failed = None;
                    }
                    Err(err) => state.failed = Some((Instant::now(), err.clone())),
                }
                drop(state);
                result
            })
            .await
    }

    async fn load_source(&self, b: &Broadcast, need: Need) -> Result<Arc<Source>, MediaFetchError> {
        let upstream = &self.inner.upstream;
        let current = lock(&b.state).source.clone();
        let mut extraction = current.as_ref().map_or(0, |s| s.extraction);
        let mut renew = matches!(need, Need::NewerThan(_));
        let mut known = current.filter(|_| !renew).map(|s| HlsLocation {
            url: s.url.clone(),
            client: s.client.clone(),
        });
        loop {
            let at = match known.take() {
                Some(at) => at,
                None => {
                    if renew {
                        let mut state = lock(&b.state);
                        if state.renewed.is_some_and(|at| at.elapsed() < RENEW_GAP) {
                            return Err(MediaFetchError::Expired);
                        }
                        state.renewed = Some(Instant::now());
                    }
                    extraction += 1;
                    upstream.locate(b.video_id.clone(), renew).await?
                }
            };
            if b.run.is_some() && run_of(&at.url, &b.video_id) != b.run {
                return Err(MediaFetchError::Expired);
            }
            match upstream.playlist(at.url.clone(), at.client.clone()).await {
                Ok((body, base)) => {
                    let master = HlsMaster::parse(&body, &base).map_err(fetch_error)?;
                    tracing::debug!(
                        video_id = %b.video_id,
                        client = %at.client,
                        renditions = master.renditions.len(),
                        extraction,
                        "HLS master playlist loaded"
                    );
                    return Ok(Arc::new(Source {
                        extraction,
                        expires: manifest_url_value(&at.url, "expire").and_then(|e| e.parse().ok()),
                        url: at.url,
                        client: at.client,
                        master,
                        fetched: Instant::now(),
                    }));
                }
                Err(MediaFetchError::Expired) if !renew => renew = true,
                Err(err) => return Err(err),
            }
        }
    }

    /// Replaces URLs that are about to expire while somebody is watching.
    fn renew_ahead(&self, b: &Arc<Broadcast>, source: &Source) {
        let soon = |exp: i64| exp - now_unix() < RENEW_AHEAD_SECS;
        if !source.expires.is_some_and(soon) {
            return;
        }
        let (hub, b, extraction) = (self.clone(), Arc::clone(b), source.extraction);
        tokio::spawn(async move {
            // The old URLs work until they expire, so a failure is tried again later.
            let _ = hub.source(&b, Need::NewerThan(extraction)).await;
        });
    }

    // ---- renditions -----------------------------------------------------------------------

    async fn track(&self, b: &Arc<Broadcast>, id: &str) -> Result<Arc<Track>, MediaFetchError> {
        if let Some(found) = lock(&b.tracks).get(id) {
            return Ok(Arc::clone(found));
        }
        let source = self.source(b, Need::Any).await?;
        let rendition = source
            .master
            .rendition(id)
            .ok_or(MediaFetchError::Expired)?;
        let mut tracks = lock(&b.tracks);
        let track = tracks.entry(id.to_string()).or_insert_with(|| {
            Arc::new(Track {
                id: id.to_string(),
                kind: rendition.kind,
                state: Mutex::default(),
                refreshing: Flight::default(),
            })
        });
        Ok(Arc::clone(track))
    }

    /// The current playlist. `newer_than`: segment URLs from this [`Source::extraction`] were
    /// refused.
    async fn snapshot(
        &self,
        b: &Arc<Broadcast>,
        track: &Arc<Track>,
        newer_than: Option<u64>,
    ) -> Result<Arc<Snapshot>, MediaFetchError> {
        let current = lock(&track.state).snapshot.clone();
        let accepted = |s: &Snapshot| newer_than.is_none_or(|refused| s.extraction > refused);
        if let Some(s) = current.as_ref().filter(|s| s.is_fresh() && accepted(s)) {
            return Ok(Arc::clone(s));
        }
        let mut result = self.refresh(b, track).await;
        if result.as_ref().is_ok_and(|s| !accepted(s)) {
            // Joined a refresh that had started with the refused URLs.
            result = self.refresh(b, track).await;
        }
        match (result, current) {
            (Err(MediaFetchError::Expired), _) => Err(MediaFetchError::Expired),
            (Err(_), Some(s)) if s.is_usable() && accepted(&s) => Ok(s),
            (result, _) => result,
        }
    }

    async fn refresh(
        &self,
        b: &Arc<Broadcast>,
        track: &Arc<Track>,
    ) -> Result<Arc<Snapshot>, MediaFetchError> {
        let (hub, b, t) = (self.clone(), Arc::clone(b), Arc::clone(track));
        track
            .refreshing
            .run(move || async move {
                let (mut media, source) = hub.load_media(&b, &t).await?;
                hub.renew_ahead(&b, &source);
                let (snapshot, next) = {
                    let mut state = lock(&t.state);
                    // Nothing is kept from before a renewal: those URLs may be refused.
                    let previous = state
                        .snapshot
                        .as_ref()
                        .filter(|s| s.extraction == source.extraction);
                    if let Some(previous) = previous {
                        if media.is_behind(&previous.media) {
                            media = previous.media.clone();
                        } else {
                            media.remember_dropped(&previous.media);
                        }
                    }
                    let snapshot = Arc::new(Snapshot {
                        media,
                        extraction: source.extraction,
                        client: source.client.clone(),
                        fetched: Instant::now(),
                    });
                    state.snapshot = Some(Arc::clone(&snapshot));
                    let next = state
                        .played
                        .filter(|(_, at)| at.elapsed() < snapshot.media.target * 2)
                        .map(|(n, _)| n + 1);
                    (snapshot, next)
                };
                // Somebody plays at the live edge: the new segment is what they want next.
                if let Some(next) = next {
                    hub.read_ahead(&b, &t, &snapshot, next);
                }
                Ok(snapshot)
            })
            .await
    }

    async fn load_media(
        &self,
        b: &Arc<Broadcast>,
        track: &Track,
    ) -> Result<(HlsMedia, Arc<Source>), MediaFetchError> {
        let mut source = self.source(b, Need::Any).await?;
        let mut renewed = false;
        loop {
            let rendition = source
                .master
                .rendition(&track.id)
                .ok_or(MediaFetchError::Expired)?;
            let fetched = self
                .inner
                .upstream
                .playlist(rendition.url.clone(), source.client.clone())
                .await;
            match fetched {
                Ok((body, base)) => {
                    let media = HlsMedia::parse(&body, &base).map_err(fetch_error)?;
                    return Ok((media, source));
                }
                Err(MediaFetchError::Expired) if !renewed => {
                    renewed = true;
                    source = self.source(b, Need::NewerThan(source.extraction)).await?;
                }
                Err(err) => return Err(err),
            }
        }
    }

    /// The playlist as the browser gets it.
    async fn playlist(&self, b: &Arc<Broadcast>, id: &str) -> Result<String, MediaFetchError> {
        let track = self.track(b, id).await?;
        let snapshot = self.snapshot(b, &track, None).await?;
        let before = lock(&track.state).polled.replace(Instant::now());
        let pause = snapshot.media.target * START_PAUSE_TARGETS;
        let starts = before.is_none_or(|at| at.elapsed() > pause);
        if starts || track.container().is_none() {
            // A player starts here, or switched over from another quality.
            let playing = b.playing(track.kind, pause);
            if starts && track.kind == HlsKind::Video && playing.is_none() {
                *lock(&self.inner.first_choice) = Some(track.id.clone());
            }
            if let Some(first) = first_wanted(&snapshot.media, playing) {
                self.read_ahead(b, &track, &snapshot, first);
                if track.container().is_none() {
                    self.recognise(b, &track, first).await;
                }
            }
        }
        let extension = track
            .container()
            .map_or(UNKNOWN_EXTENSION, HlsContainer::extension);
        Ok(snapshot.media.render(extension))
    }

    /// Learns what the segments are from one a player asks for anyway.
    async fn recognise(&self, b: &Arc<Broadcast>, track: &Arc<Track>, sequence: u64) {
        let look = async {
            let item = Item::Segment(sequence);
            let body = self.open(b, track, item, Intent::Warm).await.ok()?;
            sniff(&body).await
        };
        if let Ok(Some(found)) = tokio::time::timeout(SNIFF_WAIT, look).await {
            lock(&track.state).container = Some(found);
        }
    }

    // ---- segments -------------------------------------------------------------------------

    /// Joins or starts the transfer of a segment.
    async fn open(
        &self,
        b: &Arc<Broadcast>,
        track: &Arc<Track>,
        item: Item,
        intent: Intent,
    ) -> Result<Arc<SharedBody>, MediaFetchError> {
        let key = segment_key(b, track, &item);
        let (hub, b, track) = (self.clone(), Arc::clone(b), Arc::clone(track));
        self.inner
            .media
            .open(&key, intent, move || async move {
                hub.fetch(&b, &track, &item).await
            })
            .await
    }

    async fn fetch(
        &self,
        b: &Arc<Broadcast>,
        track: &Arc<Track>,
        item: &Item,
    ) -> Result<Upstream, MediaFetchError> {
        let known = lock(&track.state).snapshot.clone();
        let mut snapshot = match known.filter(|s| item.url(&s.media).is_some()) {
            Some(known) => known,
            None => self.snapshot(b, track, None).await?,
        };
        let mut renewed = false;
        loop {
            let url = item.url(&snapshot.media).ok_or(MediaFetchError::NotFound)?;
            let sent = self.inner.upstream.segment(url, snapshot.client.clone());
            match sent.await {
                Err(MediaFetchError::Expired) if !renewed => {
                    renewed = true;
                    let refused = snapshot.extraction;
                    self.source(b, Need::NewerThan(refused)).await?;
                    snapshot = self.snapshot(b, track, Some(refused)).await?;
                }
                result => return result,
            }
        }
    }

    /// Fetches a segment before anybody asks. Does nothing when enough of that is going on.
    fn read_ahead(
        &self,
        b: &Arc<Broadcast>,
        track: &Arc<Track>,
        snapshot: &Snapshot,
        sequence: u64,
    ) {
        let item = Item::Segment(sequence);
        if item.url(&snapshot.media).is_none()
            || self
                .inner
                .media
                .peek(&segment_key(b, track, &item))
                .is_some()
        {
            return;
        }
        let Ok(slot) = Arc::clone(&self.inner.warming).try_acquire_owned() else {
            return;
        };
        let (hub, b, track) = (self.clone(), Arc::clone(b), Arc::clone(track));
        tokio::spawn(async move {
            // A failure is nobody's problem yet: the viewer's own request tries again.
            if let Ok(body) = hub.open(&b, &track, item, Intent::Warm).await {
                let _ = finished(&body).await;
            }
            drop(slot);
        });
    }

    /// A segment for a viewer, with the next one on its way.
    async fn play(
        &self,
        b: &Arc<Broadcast>,
        id: &str,
        item: Item,
    ) -> Result<(Arc<SharedBody>, &'static str), MediaFetchError> {
        let track = self.track(b, id).await?;
        let body = self.open(b, &track, item.clone(), Intent::Play).await?;
        if let Item::Segment(n) = item {
            let snapshot = {
                let mut state = lock(&track.state);
                state.played = Some((n, Instant::now()));
                state.snapshot.clone()
            };
            if let Some(snapshot) = snapshot {
                self.read_ahead(b, &track, &snapshot, n + 1);
            }
        }
        let mime = segment_mime(&body, track.kind).await;
        Ok((body, mime))
    }

    /// Type and length for a `HEAD`, without a transfer unless nothing is known yet.
    async fn describe(
        &self,
        b: &Arc<Broadcast>,
        id: &str,
        item: Item,
    ) -> Result<(&'static str, Option<u64>), MediaFetchError> {
        let track = self.track(b, id).await?;
        if let Some(body) = self.inner.media.peek(&segment_key(b, &track, &item)) {
            return Ok((segment_mime(&body, track.kind).await, body.len()));
        }
        if let Some(container) = track.container() {
            let snapshot = self.snapshot(b, &track, None).await?;
            item.url(&snapshot.media).ok_or(MediaFetchError::NotFound)?;
            return Ok((container.mime(track.kind), None));
        }
        let body = self.open(b, &track, item, Intent::Warm).await?;
        Ok((segment_mime(&body, track.kind).await, body.len()))
    }

    /// A segment from a token that wraps its upstream URL.
    async fn open_url(&self, url: Url, client: String) -> Result<Arc<SharedBody>, MediaFetchError> {
        let key = format!("hls/url/{}", sha256_hex(url.as_str()));
        let upstream = Arc::clone(&self.inner.upstream);
        self.inner
            .media
            .open(&key, Intent::Play, move || async move {
                upstream.segment(url.into(), client).await
            })
            .await
    }

    /// Video id, run and new relative address of an upstream playlist of a broadcast.
    async fn new_path(&self, url: &Url) -> Result<(String, String, String), MediaFetchError> {
        let run = manifest_url_value(url, "id").ok_or(MediaFetchError::Expired)?;
        let video_id = run.split('.').next().unwrap_or_default();
        if !is_valid_yt_video_id(video_id) {
            return Err(MediaFetchError::Expired);
        }
        let path = if url.path().contains("/hls_variant/") {
            MASTER_FILE.to_string()
        } else {
            let broadcast = self.broadcast(video_id, Some(run));
            let source = self.source(&broadcast, Need::Any).await?;
            let same = |key: &str, other: &Url| {
                manifest_url_value(url, key) == manifest_url_value(other, key)
            };
            let rendition = source
                .master
                .renditions
                .iter()
                .find(|r| same("itag", &r.url) && same("xtags", &r.url))
                .ok_or(MediaFetchError::Expired)?;
            format!("{}/{MEDIA_FILE}", rendition.id)
        };
        Ok((video_id.to_string(), run.to_string(), path))
    }

    /// Gets ready for a player that is about to open this broadcast.
    async fn prepare(&self, b: &Arc<Broadcast>) {
        let Ok(source) = self.source(b, Need::FreshMaster).await else {
            return;
        };
        let master = &source.master;
        let first_choice = lock(&self.inner.first_choice).clone();
        let video = first_choice
            .and_then(|id| master.rendition(&id))
            .or_else(|| usual_first(master));
        let audio = video.and_then(|v| v.audio.as_deref());
        let ids = audio.into_iter().chain(video.map(|v| v.id.as_str()));
        futures::future::join_all(ids.map(|id| async {
            let track = self.track(b, id).await?;
            let snapshot = self.snapshot(b, &track, None).await?;
            if let Some(start) = snapshot.media.start_sequence() {
                self.recognise(b, &track, start).await;
            }
            Ok::<_, MediaFetchError>(())
        }))
        .await;
    }
}

/// The video a player with no idea of its bandwidth tends to start with.
fn usual_first(master: &HlsMaster) -> Option<&HlsRendition> {
    let videos = || {
        master
            .renditions
            .iter()
            .filter(|r| r.kind == HlsKind::Video)
    };
    videos()
        .filter(|r| r.bandwidth <= USUAL_FIRST_BANDWIDTH)
        .max_by_key(|r| r.bandwidth)
        .or_else(|| videos().min_by_key(|r| r.bandwidth))
}

fn segment_key(b: &Broadcast, track: &Track, item: &Item) -> String {
    let run = b.run.as_deref().unwrap_or(&b.video_id);
    match item {
        Item::Segment(n) => format!("hls/{run}/{}/{n}", track.id),
        Item::File(name) => format!("hls/{run}/{}/{name}", track.id),
    }
}

async fn sniff(body: &Arc<SharedBody>) -> Option<HlsContainer> {
    let mut head = Vec::new();
    let mut start = std::pin::pin!(body.read(0, Some(SNIFF_BYTES - 1)));
    while let Some(Ok(chunk)) = start.next().await {
        head.extend_from_slice(&chunk);
    }
    HlsContainer::sniff(&head)
}

/// The type of a segment by its content. YouTube labels all of them
/// `application/octet-stream`, which is also the honest answer when nothing fits.
async fn segment_mime(body: &Arc<SharedBody>, kind: HlsKind) -> &'static str {
    sniff(body).await.map_or(UNKNOWN_MIME, |c| c.mime(kind))
}

/// Waits for the end of a transfer.
async fn finished(body: &Arc<SharedBody>) -> Result<(), MediaFetchError> {
    let mut rest = std::pin::pin!(body.read(0, None));
    while let Some(chunk) = rest.next().await {
        chunk?;
    }
    Ok(())
}

/// Starts fetching what a player opening `watch` over HLS asks for first. Returns at once.
pub fn warm(state: &Arc<AppState>, watch: &ExtractedWatch) {
    let Some(url) = watch
        .player
        .hls_manifest_url
        .as_deref()
        .and_then(|u| validate_hls_manifest_url(u).ok())
    else {
        return;
    };
    let hub = state.tube.hls.clone();
    let video_id = watch.video_id();
    let broadcast = hub.broadcast(video_id, run_of(&url, video_id).as_deref());
    tokio::spawn(async move { hub.prepare(&broadcast).await });
}

// =============================================================================================
// HTTP
// =============================================================================================

/// Routes below `/api/hub/tube`.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/hls/{sealed}", get(old_token_handler))
        .route("/hls/{sealed}/{file}", get(master_handler))
        .route("/hls/{sealed}/{rendition}/{file}", get(rendition_handler))
        .layer(CompressionLayer::new().compress_when(is_playlist))
}

fn is_playlist(_: StatusCode, _: Version, headers: &HeaderMap, _: &Extensions) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|v| v == PLAYLIST_MIME)
}

enum Refusal {
    Unknown,
    WrongUser,
    TokenExpired,
    Media(MediaFetchError),
}

impl From<MediaFetchError> for Refusal {
    fn from(err: MediaFetchError) -> Self {
        Self::Media(err)
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        match self {
            Self::Unknown => ApiError::NotFound("Unknown stream".into()).into_response(),
            Self::WrongUser => {
                ApiError::Forbidden("This stream belongs to another user".into()).into_response()
            }
            Self::TokenExpired => reextract_response("Stream token expired; re-extract the video"),
            Self::Media(MediaFetchError::Expired) => {
                reextract_response("Live stream expired; re-extract the video")
            }
            Self::Media(MediaFetchError::RateLimited) => {
                retry_later_response("YouTube is rate limiting media requests")
            }
            Self::Media(MediaFetchError::NotFound) => {
                ApiError::NotFound("Segment not available".into()).into_response()
            }
            Self::Media(MediaFetchError::Upstream(msg)) => {
                ApiError::BadGateway(msg).into_response()
            }
        }
    }
}

fn check(auth: &TubeAuthUser, uid: &str, exp: i64) -> Result<(), Refusal> {
    if uid != auth.user_id {
        return Err(Refusal::WrongUser);
    }
    if now_unix() >= exp {
        return Err(Refusal::TokenExpired);
    }
    Ok(())
}

fn open_token(state: &AppState, auth: &TubeAuthUser, sealed: &str) -> Result<SealedHls, Refusal> {
    let token = open_json::<SealedHls>(&state.crypto, sealed)
        .filter(|t| t.k == TOKEN_KIND)
        .ok_or(Refusal::Unknown)?;
    check(auth, &token.uid, token.exp)?;
    Ok(token)
}

fn playlist_response(text: String) -> Response {
    let mut resp = text.into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(PLAYLIST_MIME),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

/// Status and headers of a segment whose length may not be known yet.
fn segment_head(mime: &str, len: Option<u64>, spec: RangeSpec) -> (StatusCode, HeaderMap) {
    let (status, mut headers) = ranged_response_head(spec, len.unwrap_or(0), mime);
    if len.is_none() {
        headers.remove(header::CONTENT_LENGTH);
    }
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(SEGMENT_CACHE),
    );
    (status, headers)
}

/// `body` until it ends, the viewer leaves, or the server shuts down.
fn viewer_body(
    body: impl Stream<Item = Result<Bytes, MediaFetchError>> + Send + 'static,
    shutdown: watch::Receiver<bool>,
    permit: TubeStreamPermit,
) -> Body {
    let start = Some((body.boxed(), shutdown, permit));
    Body::from_stream(futures::stream::unfold(start, |state| async move {
        let (mut body, mut shutdown, permit) = state?;
        // Errors, not a clean end: a truncated segment must never look complete.
        let failure = tokio::select! {
            biased;
            () = wait_shutdown(&mut shutdown) => std::io::Error::other("server shutting down"),
            chunk = body.next() => match chunk? {
                Ok(bytes) => return Some((Ok(bytes), Some((body, shutdown, permit)))),
                Err(err) => std::io::Error::other(err),
            },
        };
        Some((Err(failure), None))
    }))
}

/// What a viewer needs before a transfer may start.
async fn admit(
    state: &AppState,
    auth: &TubeAuthUser,
) -> Result<(watch::Receiver<bool>, TubeStreamPermit), Response> {
    let mut shutdown = state.tube.shutdown_rx();
    if *shutdown.borrow_and_update() {
        return Err(retry_later_response("Server is shutting down"));
    }
    let guard = &state.tube.stream_guard;
    match guard.acquire(&auth.user_id, auth.session_key()).await {
        Ok(permit) => Ok((shutdown, permit)),
        Err(busy) => Err(busy.into_response()),
    }
}

async fn segment_response(
    headers: &HeaderMap,
    body: Arc<SharedBody>,
    mime: &str,
    shutdown: watch::Receiver<bool>,
    permit: TubeStreamPermit,
) -> Result<Response, Refusal> {
    let range = range_header(headers);
    if range.is_some() && body.len().is_none() {
        // YouTube sends segments without a length, and a range needs one.
        finished(&body).await?;
    }
    let len = body.len();
    let spec = match len.map(|len| resolve_range(range, len, None)) {
        None => RangeSpec::Full,
        Some(Ok(spec)) => spec,
        Some(Err(RangeUnsatisfiable)) => return Ok(range_not_satisfiable(len.unwrap_or(0))),
    };
    let (start, end) = match spec {
        RangeSpec::Full => (0, None),
        RangeSpec::Partial { start, end } => (start, Some(end)),
    };
    let (status, out) = segment_head(mime, len, spec);
    let body = viewer_body(body.read(start, end), shutdown, permit);
    Ok((status, out, body).into_response())
}

/// `GET /api/hub/tube/hls/{sealed}/master.m3u8`.
async fn master_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    method: Method,
    Path((sealed, file)): Path<(String, String)>,
) -> Result<Response, Refusal> {
    let token = open_token(&state, &auth, &sealed)?;
    if file != MASTER_FILE {
        return Err(Refusal::Unknown);
    }
    if method == Method::HEAD {
        return Ok(playlist_response(String::new()));
    }
    let hub = state.tube.hls.clone();
    let broadcast = hub.broadcast(&token.vid, token.run.as_deref());
    let source = hub.source(&broadcast, Need::FreshMaster).await?;
    let text = source.master.text.clone();
    tokio::spawn(async move { hub.prepare(&broadcast).await });
    Ok(playlist_response(text))
}

/// `GET /api/hub/tube/hls/{sealed}/{rendition}/{index.m3u8 | segment}`.
async fn rendition_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    method: Method,
    headers: HeaderMap,
    Path((sealed, rendition, file)): Path<(String, String, String)>,
) -> Result<Response, Refusal> {
    let token = open_token(&state, &auth, &sealed)?;
    let hub = &state.tube.hls;
    let head = method == Method::HEAD;
    if file == MEDIA_FILE {
        if head {
            return Ok(playlist_response(String::new()));
        }
        let broadcast = hub.broadcast(&token.vid, token.run.as_deref());
        return Ok(playlist_response(
            hub.playlist(&broadcast, &rendition).await?,
        ));
    }
    let item = Item::parse(&file).ok_or(Refusal::Unknown)?;
    let broadcast = hub.broadcast(&token.vid, token.run.as_deref());
    if head {
        let (mime, len) = hub.describe(&broadcast, &rendition, item).await?;
        return Ok(segment_head(mime, len, RangeSpec::Full).into_response());
    }
    let (shutdown, permit) = match admit(&state, &auth).await {
        Ok(admitted) => admitted,
        Err(refused) => return Ok(refused),
    };
    let (body, mime) = hub.play(&broadcast, &rendition, item).await?;
    segment_response(&headers, body, mime, shutdown, permit).await
}

/// `GET /api/hub/tube/hls/{sealed}` with an [`OldSealedHls`] token: playlists move to their new
/// address, segments the player already knows are still delivered.
async fn old_token_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    method: Method,
    headers: HeaderMap,
    Path(sealed): Path<String>,
) -> Result<Response, Refusal> {
    let token = open_json::<OldSealedHls>(&state.crypto, &sealed)
        .filter(|t| t.k == OLD_TOKEN_KIND)
        .ok_or(Refusal::Unknown)?;
    check(&auth, &token.uid, token.exp)?;
    let url = validate_hls_manifest_url(&token.url).map_err(|_| Refusal::Unknown)?;
    let hub = &state.tube.hls;
    if token.is_playlist {
        let (video_id, run, path) = hub.new_path(&url).await?;
        let sealed = seal(&state.crypto, &auth.user_id, &video_id, Some(run));
        let to = format!(
            "{HLS_ROUTE_PREFIX}/{}/{path}",
            sealed.ok_or(Refusal::Unknown)?
        );
        return Ok(Redirect::temporary(&to).into_response());
    }
    let kind = match manifest_url_value(&url, "mime") {
        Some(mime) if mime.starts_with("text") => HlsKind::Subtitles,
        _ => HlsKind::Video,
    };
    let (shutdown, permit) = match admit(&state, &auth).await {
        Ok(admitted) => admitted,
        Err(refused) => return Ok(refused),
    };
    let body = hub.open_url(url, token.cl.unwrap_or_default()).await?;
    let mime = segment_mime(&body, kind).await;
    if method == Method::HEAD {
        return Ok(segment_head(mime, body.len(), RangeSpec::Full).into_response());
    }
    segment_response(&headers, body, mime, shutdown, permit).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::tube::service::AuthLite;
    use axum::http::Request;
    use mchub_models::UserSummary;
    use mchub_youtube::innertube::transport::{HttpReply, HttpRequest, Transport};
    use tower::ServiceExt;

    const VIDEO: &str = "liveVideo01";
    const RUN: &str = "liveVideo01.3";

    /// What YouTube would answer, and what it was asked.
    struct Youtube {
        calls: Vec<String>,
        run: &'static str,
        /// Extractions so far. Every URL carries the number of its own.
        extraction: u64,
        /// URLs up to this extraction are answered with 403.
        refused: u64,
        /// Failure of every playlist and segment request.
        failure: Option<MediaFetchError>,
        first: u64,
        window: u64,
        ended: bool,
        expires_in: i64,
        unknown_format: bool,
    }

    type Shared = Arc<Mutex<Youtube>>;

    impl Youtube {
        fn shared() -> Shared {
            Arc::new(Mutex::new(Self {
                calls: Vec::new(),
                run: RUN,
                extraction: 1,
                refused: 0,
                failure: None,
                first: 100,
                window: 20,
                ended: false,
                expires_in: 20_000,
                unknown_format: false,
            }))
        }

        fn url(&self, kind: &str, itag: &str) -> String {
            format!(
                "https://manifest.googlevideo.com/api/manifest/{kind}/expire/{}/id/{}/gen/{}/itag/{itag}/index.m3u8",
                now_unix() + self.expires_in,
                self.run,
                self.extraction
            )
        }

        fn answer(&self, url: &Url) -> Result<(), MediaFetchError> {
            if let Some(failure) = &self.failure {
                return Err(failure.clone());
            }
            let made: u64 = manifest_url_value(url, "gen").unwrap().parse().unwrap();
            if made <= self.refused {
                return Err(MediaFetchError::Expired);
            }
            Ok(())
        }

        fn master(&self) -> String {
            let url = |itag| self.url("hls_playlist", itag);
            format!(
                "#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n\
                 #EXT-X-MEDIA:URI=\"{}\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Default\",DEFAULT=YES\n\
                 #EXT-X-MEDIA:URI=\"{}\",TYPE=SUBTITLES,GROUP-ID=\"vtt\",LANGUAGE=\"en\",NAME=\"en\"\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=1200000,AUDIO=\"234\"\n{}\n\
                 #EXT-X-STREAM-INF:BANDWIDTH=6000000,AUDIO=\"234\"\n{}\n",
                url("234"),
                url("387"),
                url("230"),
                url("270")
            )
        }

        fn list(&self, itag: &str) -> String {
            let mut out = format!(
                "#EXTM3U\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:{}\n",
                self.first
            );
            for n in self.first..self.first + self.window {
                out.push_str(&format!(
                    "#EXTINF:5.0,\nhttps://rr1---sn-x.googlevideo.com/videoplayback/id/{}/gen/{}/itag/{itag}/sq/{n}/seg.ts\n",
                    self.run, self.extraction
                ));
            }
            if self.ended {
                out.push_str("#EXT-X-ENDLIST\n");
            }
            out
        }
    }

    /// A segment that ends with the extraction its URL came from.
    fn segment_bytes(itag: &str, extraction: u64) -> Vec<u8> {
        let mut out = match itag {
            "234" => b"ID3\x04\0\0\0\0\0\x02\0\0\xff\xf1\x50\x80".to_vec(),
            "387" => b"WEBVTT\n\n".to_vec(),
            _ => [0x47].repeat(188 * 3),
        };
        out.extend_from_slice(format!(" from {extraction}").as_bytes());
        out
    }

    struct Fake(Shared);

    impl HlsUpstream for Fake {
        fn locate(
            &self,
            video_id: String,
            renew: bool,
        ) -> BoxFuture<'static, Result<HlsLocation, MediaFetchError>> {
            let yt = Arc::clone(&self.0);
            async move {
                tokio::task::yield_now().await;
                assert_eq!(video_id, VIDEO);
                let mut yt = lock(&yt);
                yt.calls
                    .push(if renew { "extract" } else { "cached" }.into());
                yt.extraction += u64::from(renew);
                Ok(HlsLocation {
                    url: Url::parse(&yt.url("hls_variant", "0")).unwrap(),
                    client: "ios".into(),
                })
            }
            .boxed()
        }

        fn playlist(
            &self,
            url: Url,
            client: String,
        ) -> BoxFuture<'static, Result<(String, Url), MediaFetchError>> {
            let yt = Arc::clone(&self.0);
            async move {
                tokio::task::yield_now().await;
                assert_eq!(client, "ios");
                let mut yt = lock(&yt);
                let itag = manifest_url_value(&url, "itag").unwrap();
                let master = url.path().contains("hls_variant");
                yt.calls.push(if master {
                    "master".into()
                } else {
                    format!("list {itag}")
                });
                yt.answer(&url)?;
                let text = if master { yt.master() } else { yt.list(itag) };
                Ok((text, url))
            }
            .boxed()
        }

        fn segment(
            &self,
            url: String,
            _client: String,
        ) -> BoxFuture<'static, Result<Upstream, MediaFetchError>> {
            let yt = Arc::clone(&self.0);
            async move {
                tokio::task::yield_now().await;
                let url = Url::parse(&url).unwrap();
                let value = |key| manifest_url_value(&url, key).unwrap();
                let mut yt = lock(&yt);
                yt.calls
                    .push(format!("segment {}/{}", value("itag"), value("sq")));
                yt.answer(&url)?;
                let body = if yt.unknown_format {
                    b"something new".to_vec()
                } else {
                    segment_bytes(value("itag"), value("gen").parse().unwrap())
                };
                Ok(Upstream {
                    len: None,
                    content_type: Some(UNKNOWN_MIME.into()),
                    body: futures::stream::iter([Ok(Bytes::from(body))]).boxed(),
                })
            }
            .boxed()
        }
    }

    fn hub(yt: &Shared) -> HlsHub {
        HlsHub::with_upstream(Arc::new(Fake(Arc::clone(yt))), MediaCache::new(1 << 20))
    }

    fn calls(yt: &Shared, prefix: &str) -> usize {
        let yt = lock(yt);
        yt.calls.iter().filter(|c| c.starts_with(prefix)).count()
    }

    /// Lets background work (which never waits for a clock here) finish.
    async fn settle() {
        for _ in 0..200 {
            tokio::task::yield_now().await;
        }
    }

    fn ago(seconds: u64) -> Instant {
        Instant::now() - Duration::from_secs(seconds)
    }

    /// Makes the playlist of a rendition `seconds` old.
    fn age(b: &Broadcast, id: &str, seconds: u64) {
        let track = Arc::clone(&lock(&b.tracks)[id]);
        let mut state = lock(&track.state);
        let old = state.snapshot.take().unwrap();
        state.snapshot = Some(Arc::new(Snapshot {
            media: old.media.clone(),
            extraction: old.extraction,
            client: old.client.clone(),
            fetched: ago(seconds),
        }));
    }

    async fn take(
        hub: &HlsHub,
        b: &Arc<Broadcast>,
        id: &str,
        n: u64,
    ) -> Result<String, MediaFetchError> {
        let (body, _) = hub.play(b, id, Item::Segment(n)).await?;
        Ok(String::from_utf8_lossy(&body.bytes().await?).into_owned())
    }

    #[tokio::test]
    async fn viewers_share_one_poll_and_names_survive_it() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        let b = hub.broadcast(VIDEO, Some(RUN));
        let lists = futures::future::join_all((0..20).map(|_| hub.playlist(&b, "234"))).await;
        let first = lists[0].clone().unwrap();
        assert!(lists.iter().all(|l| l.as_ref() == Ok(&first)));
        assert!(first.contains("\n100.aac\n") && first.contains("\n119.aac\n"));
        hub.playlist(&b, "234").await.unwrap();
        assert_eq!((calls(&yt, "master"), calls(&yt, "list")), (1, 1));

        lock(&yt).first = 101;
        age(&b, "234", 3);
        let second = hub.playlist(&b, "234").await.unwrap();
        assert_eq!(calls(&yt, "list"), 2);
        assert!(second.contains("MEDIA-SEQUENCE:101\n") && second.contains("\n120.aac\n"));
        // A player that still holds the first copy.
        assert!(take(&hub, &b, "234", 100).await.is_ok());
        assert_eq!(
            take(&hub, &b, "234", 99).await,
            Err(MediaFetchError::NotFound)
        );
        assert_eq!(calls(&yt, "cached") + calls(&yt, "extract"), 1);
    }

    #[tokio::test]
    async fn a_hiccup_is_bridged_and_a_long_failure_is_reported() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        let b = hub.broadcast(VIDEO, Some(RUN));
        let first = hub.playlist(&b, "230").await.unwrap();
        let down = MediaFetchError::Upstream("HTTP 502".into());
        lock(&yt).failure = Some(down.clone());
        age(&b, "230", 8);
        assert_eq!(hub.playlist(&b, "230").await, Ok(first));
        age(&b, "230", 16);
        assert_eq!(hub.playlist(&b, "230").await, Err(down));
        lock(&yt).failure = None;
        assert!(hub.playlist(&b, "230").await.is_ok());
        assert_eq!(calls(&yt, "extract"), 0, "an outage is not an expired URL");
    }

    #[tokio::test]
    async fn refused_urls_are_replaced_once_for_everybody() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        let b = hub.broadcast(VIDEO, Some(RUN));
        hub.playlist(&b, "230").await.unwrap();
        hub.playlist(&b, "234").await.unwrap();
        settle().await;
        lock(&yt).refused = 1;

        let wanted = [("230", 101), ("230", 103), ("234", 101), ("234", 103)];
        let got = futures::future::join_all(wanted.map(|(id, n)| take(&hub, &b, id, n))).await;
        for body in got {
            assert!(body.unwrap().ends_with(" from 2"));
        }
        assert_eq!(calls(&yt, "extract"), 1);

        // Refused again straight away: extracting in a loop would only make it worse.
        settle().await;
        lock(&yt).refused = 2;
        assert_eq!(
            take(&hub, &b, "230", 107).await,
            Err(MediaFetchError::Expired)
        );
        assert_eq!(calls(&yt, "extract"), 1);
        {
            let mut state = lock(&b.state);
            state.renewed = Some(ago(RENEW_GAP.as_secs()));
            state.failed = None;
        }
        assert!(take(&hub, &b, "230", 107).await.unwrap().ends_with("3"));
        assert_eq!(calls(&yt, "extract"), 2);
    }

    #[tokio::test]
    async fn refused_playlists_are_renewed_too() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        lock(&yt).refused = 1;
        let b = hub.broadcast(VIDEO, Some(RUN));
        // The master: what the extraction cache held had expired.
        assert!(hub.playlist(&b, "230").await.is_ok());
        assert_eq!((calls(&yt, "cached"), calls(&yt, "extract")), (1, 1));

        lock(&yt).refused = 2;
        lock(&b.state).renewed = None;
        age(&b, "230", 3);
        assert!(hub.playlist(&b, "230").await.is_ok());
        assert_eq!(calls(&yt, "extract"), 2);
    }

    #[tokio::test]
    async fn a_renewal_never_brings_refused_urls_back() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        let b = hub.broadcast(VIDEO, Some(RUN));
        hub.playlist(&b, "230").await.unwrap();
        settle().await;
        {
            // The renewed playlist comes from a replica that is a segment behind.
            let mut yt = lock(&yt);
            yt.refused = 1;
            yt.window = 19;
        }
        assert!(take(&hub, &b, "230", 105).await.unwrap().ends_with("2"));
        // Without a renewal the longer copy stays: a playlist must not shrink.
        lock(&yt).window = 18;
        age(&b, "230", 3);
        let list = hub.playlist(&b, "230").await.unwrap();
        assert!(list.contains("\n118.ts\n"), "{list}");
    }

    #[tokio::test]
    async fn urls_are_replaced_before_they_expire() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        lock(&yt).expires_in = RENEW_AHEAD_SECS - 60;
        let b = hub.broadcast(VIDEO, Some(RUN));
        hub.playlist(&b, "230").await.unwrap();
        settle().await;
        assert_eq!(calls(&yt, "extract"), 1);
        lock(&yt).expires_in = 20_000;
        lock(&b.state).renewed = None;
        for _ in 0..3 {
            age(&b, "230", 3);
            hub.playlist(&b, "230").await.unwrap();
            settle().await;
        }
        assert_eq!(calls(&yt, "extract"), 2);
    }

    #[tokio::test]
    async fn a_restarted_broadcast_is_not_mistaken_for_the_old_one() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        let b = hub.broadcast(VIDEO, Some(RUN));
        hub.playlist(&b, "230").await.unwrap();
        {
            let mut yt = lock(&yt);
            yt.run = "liveVideo01.4";
            yt.refused = 1;
        }
        age(&b, "230", 3);
        assert_eq!(
            hub.playlist(&b, "230").await,
            Err(MediaFetchError::Expired),
            "sequence numbers started over"
        );
        let next = hub.broadcast(VIDEO, Some("liveVideo01.4"));
        assert!(hub.playlist(&next, "230").await.is_ok());
    }

    #[tokio::test]
    async fn the_next_segment_is_there_before_it_is_asked_for() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        let b = hub.broadcast(VIDEO, Some(RUN));
        hub.playlist(&b, "230").await.unwrap();
        settle().await;
        assert_eq!(calls(&yt, "segment 230/117"), 1, "where players start");
        for n in 117..120 {
            take(&hub, &b, "230", n).await.unwrap();
            settle().await;
        }
        assert_eq!(calls(&yt, "segment"), 3, "120 does not exist yet");
        // The poll that finds it also fetches it.
        lock(&yt).first = 101;
        age(&b, "230", 3);
        hub.playlist(&b, "230").await.unwrap();
        settle().await;
        assert_eq!(calls(&yt, "segment 230/120"), 1);
        take(&hub, &b, "230", 120).await.unwrap();
        assert_eq!(calls(&yt, "segment"), 4, "every segment came once");
        // Another quality goes on where this one is.
        hub.playlist(&b, "270").await.unwrap();
        settle().await;
        assert_eq!(calls(&yt, "segment 270/120"), 1);
        assert_eq!(calls(&yt, "segment"), 5);
    }

    #[tokio::test]
    async fn opening_a_broadcast_gets_the_usual_first_requests_ready() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        let b = hub.broadcast(VIDEO, Some(RUN));
        hub.prepare(&b).await;
        let mut ready = lock(&yt).calls.clone();
        ready.sort();
        assert_eq!(
            ready,
            [
                "cached",
                "list 230",
                "list 234",
                "master",
                "segment 230/117",
                "segment 234/117"
            ]
        );
        for id in ["234", "230"] {
            hub.playlist(&b, id).await.unwrap();
            take(&hub, &b, id, 117).await.unwrap();
        }
        assert_eq!(calls(&yt, "list"), 2);
        assert_eq!(calls(&yt, "segment 230/117"), 1);

        // The next broadcast is prepared in the quality players here really start with.
        *lock(&hub.inner.first_choice) = Some("270".into());
        let other = hub.broadcast(VIDEO, None);
        hub.prepare(&other).await;
        assert_eq!(calls(&yt, "list 270"), 1);
    }

    #[tokio::test]
    async fn segments_are_called_what_they_are() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        let b = hub.broadcast(VIDEO, Some(RUN));
        for (id, name, mime) in [
            ("234", "117.aac", "audio/aac"),
            ("230", "117.ts", "video/mp2t"),
            ("387-en-en", "117.vtt", "text/vtt; charset=utf-8"),
        ] {
            assert!(hub.playlist(&b, id).await.unwrap().contains(name), "{id}");
            settle().await;
            let before = calls(&yt, "segment");
            let far = hub.describe(&b, id, Item::Segment(101)).await;
            assert_eq!(far, Ok((mime, None)));
            assert_eq!(calls(&yt, "segment"), before, "HEAD needs no transfer");
            let gone = hub.describe(&b, id, Item::Segment(50)).await;
            assert_eq!(gone, Err(MediaFetchError::NotFound));
        }
        assert_eq!(
            hub.playlist(&b, "999").await,
            Err(MediaFetchError::Expired),
            "a quality that is gone needs a new master"
        );
    }

    #[tokio::test]
    async fn an_unknown_format_is_not_guessed_and_is_looked_at_again() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        lock(&yt).unknown_format = true;
        let b = hub.broadcast(VIDEO, Some(RUN));
        assert!(hub.playlist(&b, "230").await.unwrap().contains("117.bin"));
        let head = hub.describe(&b, "230", Item::Segment(117)).await.unwrap();
        assert_eq!(head.0, UNKNOWN_MIME);
        {
            let mut yt = lock(&yt);
            yt.unknown_format = false;
            yt.first = 101;
        }
        age(&b, "230", 3);
        assert!(hub.playlist(&b, "230").await.unwrap().contains("118.ts"));
    }

    #[tokio::test]
    async fn an_ended_broadcast_is_read_once() {
        let yt = Youtube::shared();
        let hub = hub(&yt);
        lock(&yt).ended = true;
        let b = hub.broadcast(VIDEO, Some(RUN));
        let list = hub.playlist(&b, "230").await.unwrap();
        assert!(list.ends_with("119.ts\n#EXT-X-ENDLIST\n"));
        age(&b, "230", 3_000);
        assert_eq!(hub.playlist(&b, "230").await, Ok(list));
        assert_eq!(calls(&yt, "list"), 1);
        settle().await;
        assert_eq!(calls(&yt, "segment 230/100"), 1, "it plays from the start");
    }

    #[tokio::test]
    async fn forgotten_broadcasts_are_dropped_and_their_number_is_bounded() {
        let hub = hub(&Youtube::shared());
        let count = || lock(&hub.inner.broadcasts).len();
        for n in 0..MAX_BROADCASTS + 5 {
            hub.broadcast(VIDEO, Some(&format!("{VIDEO}.{n}")));
        }
        assert_eq!(count(), MAX_BROADCASTS);
        for b in lock(&hub.inner.broadcasts).values() {
            *lock(&b.last_used) = ago(BROADCAST_IDLE.as_secs());
        }
        hub.broadcast(VIDEO, Some(RUN));
        tokio::time::sleep(SWEEP_EVERY * 3).await;
        assert_eq!(count(), 1, "only the one in use is left");
    }

    #[tokio::test]
    async fn one_viewer_leaving_does_not_cancel_the_others() {
        let flight = Arc::new(Flight::<u8>::default());
        let (go, wait) = tokio::sync::oneshot::channel::<()>();
        let mut leaver = Box::pin(flight.run(|| async move {
            wait.await.ok();
            Ok(7)
        }));
        assert!(futures::poll!(&mut leaver).is_pending());
        let mut stayer = Box::pin(flight.run(|| async { panic!("a second job was started") }));
        assert!(futures::poll!(&mut stayer).is_pending());
        drop(leaver);
        go.send(()).unwrap();
        assert_eq!(stayer.await, Ok(7));
        let lost = flight.run(|| async { panic!("job failed") }).await;
        assert!(matches!(lost, Err(MediaFetchError::Upstream(_))));
        assert_eq!(flight.run(|| async { Ok(8) }).await, Ok(8));
    }

    // ---- Finding a broadcast --------------------------------------------------------------

    /// Knows broadcasts that only HLS can play. What else belongs to their pages never arrives.
    #[derive(Default)]
    struct SlowPages {
        asked: Mutex<Vec<String>>,
    }

    impl Transport for SlowPages {
        fn send(
            &self,
            request: HttpRequest,
        ) -> BoxFuture<'static, Result<HttpReply, YouTubeError>> {
            let path = request.url.split('?').next().unwrap();
            let endpoint = path.rsplit('/').next().unwrap().to_string();
            lock(&self.asked).push(endpoint.clone());
            async move {
                if endpoint != "player" {
                    futures::future::pending::<()>().await;
                }
                let id = request.body.unwrap()["videoId"].clone();
                let url = format!(
                    "https://manifest.googlevideo.com/api/manifest/hls_variant/expire/{}/id/{}.1/file/index.m3u8",
                    now_unix() + 20_000,
                    id.as_str().unwrap()
                );
                let answer = serde_json::json!({
                    "playabilityStatus": {"status": "OK"},
                    "videoDetails": {
                        "videoId": id, "title": "On air", "isLive": true, "isLiveContent": true,
                        "channelId": "UCabcdefghijklmnopqrstuv", "author": "A channel",
                    },
                    "streamingData": {"expiresInSeconds": "21540", "hlsManifestUrl": url},
                });
                Ok(HttpReply {
                    status: 200,
                    body: answer.to_string().into(),
                })
            }
            .boxed()
        }
    }

    fn slow_pages() -> (Arc<SlowPages>, YouTubeEngine) {
        let youtube = Arc::new(SlowPages::default());
        let engine =
            YouTubeEngine::with_transport(Default::default(), Arc::clone(&youtube) as _).unwrap();
        let visitor = engine.visitor_session();
        assert!(visitor.seed_visitor_data("CgtWaXNpdG9yMTIz", chrono::Utc::now()));
        (youtube, engine)
    }

    #[tokio::test(start_paused = true)]
    async fn a_broadcast_starts_without_the_rest_of_its_page() {
        let (youtube, engine) = slow_pages();
        let upstream = EngineUpstream(engine);
        let begun = tokio::time::Instant::now();
        let at = upstream.locate(VIDEO.into(), false).await.unwrap();
        assert_eq!(begun.elapsed(), Duration::ZERO);
        assert!(at.url.path().contains(VIDEO));
        upstream.locate(VIDEO.into(), false).await.unwrap();
        assert_eq!(begun.elapsed(), Duration::ZERO);
        let players = lock(&youtube.asked)
            .iter()
            .filter(|a| *a == "player")
            .count();
        assert_eq!(players, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_guess_about_a_broadcast_remains_a_guess() {
        let (youtube, engine) = slow_pages();
        let upstream = EngineUpstream(engine.clone());
        let mut made = 0;
        for n in 0..20 {
            tokio::time::sleep(Duration::from_millis(500)).await;
            let id = format!("liveGuess{n:02}");
            if engine.extract_play(&id, Lane::Likely).await.is_ok() {
                made += 1;
                upstream.locate(id, false).await.unwrap();
            }
        }
        assert!(
            (8..=10).contains(&made),
            "wrong guesses are limited: {made}"
        );
        assert!(lock(&youtube.asked).iter().all(|asked| asked == "player"));
    }

    // ---- HTTP -----------------------------------------------------------------------------

    struct Site {
        app: Router,
        state: Arc<AppState>,
        yt: Shared,
        _data: tempfile::TempDir,
    }

    fn site() -> Site {
        let data = tempfile::tempdir().unwrap();
        let config = Config::default_for_tests(
            "127.0.0.1:0".parse().unwrap(),
            data.path().join("data"),
            data.path().join("dist"),
        );
        let mut state = AppState::new(config).unwrap();
        let yt = Youtube::shared();
        lock(&yt).window = 720;
        let tube = &mut Arc::get_mut(&mut state).unwrap().tube;
        Arc::get_mut(tube).unwrap().hls = hub(&yt);
        for user in ["ann", "ben"] {
            let cache = &state.tube.auth_cache;
            cache.insert_if_generation(
                Crypto::hash_token(user),
                AuthLite {
                    user_id: user.into(),
                    tube_enabled: true,
                    expires_at_unix: now_unix() + 600,
                    user: UserSummary {
                        id: user.into(),
                        username: user.into(),
                        display_name: user.into(),
                        is_admin: false,
                        has_avatar: false,
                        avatar_url: None,
                    },
                },
                cache.generation(),
                state.auth_session_cache.generation(),
            );
        }
        Site {
            app: Router::new()
                .nest("/api/hub/tube", router())
                .with_state(Arc::clone(&state)),
            state,
            yt,
            _data: data,
        }
    }

    impl Site {
        fn master(&self) -> String {
            let upstream = lock(&self.yt).url("hls_variant", "0");
            master_url(&self.state.crypto, "ann", VIDEO, &upstream).unwrap()
        }

        async fn send(
            &self,
            method: Method,
            user: &str,
            path: &str,
            with: &[(&str, &str)],
        ) -> (StatusCode, HeaderMap, Bytes) {
            let mut req = Request::builder()
                .method(method)
                .uri(path)
                .header(header::COOKIE, format!("mchub_session={user}"));
            for (name, value) in with {
                req = req.header(*name, *value);
            }
            let req = req.body(Body::empty()).unwrap();
            let (head, body) = self.app.clone().oneshot(req).await.unwrap().into_parts();
            let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
            (head.status, head.headers, body)
        }

        async fn get(&self, path: &str) -> (StatusCode, HeaderMap, Bytes) {
            self.send(Method::GET, "ann", path, &[]).await
        }
    }

    #[tokio::test]
    async fn players_get_small_playlists_and_typed_segments() {
        let site = site();
        let master = site.master();
        let dir = master.strip_suffix(MASTER_FILE).unwrap().to_string();
        let (status, head, body) = site.get(&master).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(head[header::CONTENT_TYPE], PLAYLIST_MIME);
        assert_eq!(head[header::CACHE_CONTROL], "no-store");
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(!text.contains("http") && text.contains("\n270/index.m3u8\n"));

        let list = format!("{dir}234/index.m3u8");
        let (_, head, plain) = site.get(&list).await;
        assert!(!head.contains_key(header::CONTENT_ENCODING));
        assert!(plain.ends_with(b"\n819.aac\n") && !plain.windows(4).any(|w| w == b"http"));
        for encoding in ["gzip", "br"] {
            let accept = [("accept-encoding", encoding)];
            let (_, head, packed) = site.send(Method::GET, "ann", &list, &accept).await;
            assert_eq!(head[header::CONTENT_ENCODING], encoding);
            assert!(packed.len() < 5_000, "{encoding}: {} bytes", packed.len());
        }

        let segment = format!("{dir}234/800.aac");
        let accept = [("accept-encoding", "gzip, br")];
        let (status, head, body) = site.send(Method::GET, "ann", &segment, &accept).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(head[header::CONTENT_TYPE], "audio/aac");
        assert_eq!(head[header::CACHE_CONTROL], SEGMENT_CACHE);
        assert!(!head.contains_key(header::CONTENT_ENCODING));
        assert_eq!(body, segment_bytes("234", 1));
        let total = body.len();

        // Safari asks for the first two bytes before anything else.
        let range = [("range", "bytes=0-1")];
        for path in [&segment, &format!("{dir}234/801.aac")] {
            let (status, head, body) = site.send(Method::GET, "ann", path, &range).await;
            assert_eq!(status, StatusCode::PARTIAL_CONTENT);
            assert_eq!(head[header::CONTENT_RANGE], format!("bytes 0-1/{total}"));
            assert_eq!(body.as_ref(), b"ID");
        }
        let beyond = [("range", "bytes=9000-")];
        let (status, ..) = site.send(Method::GET, "ann", &segment, &beyond).await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);

        settle().await;
        let before = lock(&site.yt).calls.len();
        for (path, mime) in [
            (&master, PLAYLIST_MIME),
            (&list, PLAYLIST_MIME),
            (&format!("{dir}234/200.aac"), "audio/aac"),
        ] {
            let (status, head, body) = site.send(Method::HEAD, "ann", path, &[]).await;
            assert_eq!((status, body.len()), (StatusCode::OK, 0));
            assert_eq!(head[header::CONTENT_TYPE], mime);
        }
        assert_eq!(lock(&site.yt).calls.len(), before, "HEAD costs nothing");

        for wrong in ["234/819", "234/x.aac", "234/99.aac", "other.m3u8"] {
            let (status, ..) = site.get(&format!("{dir}{wrong}")).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{wrong}");
        }
    }

    #[tokio::test]
    async fn streams_belong_to_the_user_they_were_sealed_for() {
        let site = site();
        let master = site.master();
        let dir = master.strip_suffix(MASTER_FILE).unwrap().to_string();
        let segment = format!("{dir}230/800.ts");
        for path in [&master, &format!("{dir}230/index.m3u8"), &segment] {
            for (user, expected) in [
                ("ben", StatusCode::FORBIDDEN),
                ("nobody", StatusCode::UNAUTHORIZED),
            ] {
                let (status, ..) = site.send(Method::GET, user, path, &[]).await;
                assert_eq!(status, expected, "{user} {path}");
            }
        }
        let token = |k: &str, exp: i64| {
            let sealed = seal_json(
                &site.state.crypto,
                &SealedHls {
                    k: k.into(),
                    uid: "ann".into(),
                    vid: VIDEO.into(),
                    run: Some(RUN.into()),
                    exp,
                },
            );
            format!("{HLS_ROUTE_PREFIX}/{}/{MASTER_FILE}", sealed.unwrap())
        };
        let (status, ..) = site.get(&token("fmt", now_unix() + 60)).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "sealed for something else");
        let (status, head, _) = site.get(&token(TOKEN_KIND, now_unix())).await;
        assert_eq!(status, StatusCode::GONE);
        assert!(head.contains_key("x-tube-reextract"));
        assert!(lock(&site.yt).calls.is_empty());
        assert_eq!(site.get(&master).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn failures_tell_the_player_what_to_do() {
        for (failure, status, header) in [
            (
                MediaFetchError::Expired,
                StatusCode::GONE,
                Some("x-tube-reextract"),
            ),
            (
                MediaFetchError::RateLimited,
                StatusCode::SERVICE_UNAVAILABLE,
                Some("retry-after"),
            ),
            (
                MediaFetchError::Upstream("HTTP 500".into()),
                StatusCode::BAD_GATEWAY,
                None,
            ),
        ] {
            let site = site();
            let master = site.master();
            let list = master.replace(MASTER_FILE, "230/index.m3u8");
            assert_eq!(site.get(&list).await.0, StatusCode::OK);
            settle().await;
            lock(&site.yt).failure = Some(failure);
            let segment = master.replace(MASTER_FILE, "230/300.ts");
            let (got, head, _) = site.get(&segment).await;
            assert_eq!(got, status);
            assert!(header.is_none_or(|name| head.contains_key(name)));
        }
    }

    #[tokio::test]
    async fn players_opened_before_the_update_keep_playing() {
        let site = site();
        let old = |url: String, is_playlist: bool| {
            let token = OldSealedHls {
                k: OLD_TOKEN_KIND.into(),
                uid: "ann".into(),
                url,
                cl: Some("ios".into()),
                is_playlist,
                exp: now_unix() + 60,
            };
            let sealed = seal_json(&site.state.crypto, &token).unwrap();
            format!("{HLS_ROUTE_PREFIX}/{sealed}")
        };
        let (master, list, segment) = {
            let yt = lock(&site.yt);
            let list = yt.list("230");
            (
                yt.url("hls_variant", "0"),
                yt.url("hls_playlist", "230"),
                list.lines().last().unwrap().to_string(),
            )
        };
        for (url, file) in [(master, "/master.m3u8"), (list, "/230/index.m3u8")] {
            let (status, head, _) = site.get(&old(url, true)).await;
            assert_eq!(status, StatusCode::TEMPORARY_REDIRECT);
            let to = head[header::LOCATION].to_str().unwrap();
            assert!(to.starts_with(HLS_ROUTE_PREFIX) && to.ends_with(file));
            assert_eq!(site.get(to).await.0, StatusCode::OK);
        }
        let segment = old(segment, false);
        let (status, head, body) = site.get(&segment).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(head[header::CONTENT_TYPE], "video/mp2t");
        assert_eq!(body, segment_bytes("230", 1));
        let (status, ..) = site.send(Method::GET, "ben", &segment, &[]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (status, ..) = site.get(&old("https://evil.example/x".into(), true)).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}
