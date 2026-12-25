//! DeArrow community titles / thumbnails (k-anonymous 4-char hash-prefix lookups) and Return
//! YouTube Dislike counts, cached for 24h in `tube_branding_cache`.

use super::cache::TubeCache;
use super::flights::Flights;
use super::service::blocking;
use super::{clean_text, now_unix, signed_remote_img_url, video_hash_prefix};
use crate::config::TubeConfig;
use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use futures::stream::{self, StreamExt};
use mchub_models::{TubeDeArrowPrefs, TubeVideoSummary};
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

/// Time budget for each DeArrow / RYD request somebody is waiting for.
pub const BRANDING_TIMEOUT: Duration = Duration::from_millis(1_500);
pub const DEFAULT_RYD_API_URL: &str = "https://returnyoutubedislikeapi.com";
/// DeArrow thumbnail renderer (allowlisted in the image proxy).
pub const DEARROW_THUMB_BASE: &str = "https://dearrow-thumb.ajay.app/api/v1/getThumbnail";
/// Most videos looked up for one list.
pub const DEARROW_MAX_LOOKUPS: usize = 64;
/// Nobody waits for a list's lookups, so a slow answer is still worth having.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(6);
/// Buckets fetched at the same time, over everybody.
const LOOKUPS_AT_ONCE: usize = 8;
/// Lists whose lookups may be waiting; more are left for their next visit.
const MAX_WAITING_LISTS: usize = 32;
/// After this many failures in a row DeArrow is left alone for [`LOOKUP_PAUSE`].
const MAX_FAILURES: u32 = 4;
const LOOKUP_PAUSE: Duration = Duration::from_secs(60);
const MAX_DEARROW_TITLE_CHARS: usize = 300;

/// Resolved community branding for one video (`None` = keep the original).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeArrowBranding {
    pub title: Option<String>,
    /// Signed `/api/hub/tube/img/r/...` proxy URL of the DeArrow thumbnail.
    pub thumbnail_url: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct RawBranding {
    #[serde(default)]
    titles: Vec<RawTitle>,
    #[serde(default)]
    thumbnails: Vec<RawThumbnail>,
}

#[derive(Debug, Deserialize)]
struct RawTitle {
    #[serde(default)]
    title: String,
    #[serde(default)]
    original: bool,
    #[serde(default)]
    votes: i64,
    #[serde(default)]
    locked: bool,
}

#[derive(Debug, Deserialize)]
struct RawThumbnail {
    #[serde(default)]
    timestamp: Option<f64>,
    #[serde(default)]
    original: bool,
    #[serde(default)]
    votes: i64,
    #[serde(default)]
    locked: bool,
}

#[derive(Debug, Deserialize)]
struct RawDislikes {
    #[serde(default)]
    dislikes: Option<i64>,
}

fn pick_branding(video_id: &str, raw: RawBranding, crypto: &Crypto) -> DeArrowBranding {
    let title = raw
        .titles
        .into_iter()
        .find(|t| t.locked || t.votes >= 0)
        .filter(|t| !t.original)
        .map(|t| clean_text(t.title.trim_start_matches('>'), MAX_DEARROW_TITLE_CHARS))
        .filter(|t| !t.is_empty());
    let thumbnail_url = raw
        .thumbnails
        .into_iter()
        .find(|t| t.locked || t.votes >= 0)
        .filter(|t| !t.original)
        .and_then(|t| t.timestamp)
        .filter(|ts| ts.is_finite() && *ts >= 0.0)
        .and_then(|ts| {
            let upstream = format!("{DEARROW_THUMB_BASE}?videoID={video_id}&time={ts}");
            signed_remote_img_url(crypto, &upstream)
        });
    DeArrowBranding {
        title,
        thumbnail_url,
    }
}

/// Parses a `GET /api/branding/{prefix}` body (`{ videoId: { titles, thumbnails, ... } }`).
pub fn parse_dearrow_response(
    body: &serde_json::Value,
    crypto: &Crypto,
) -> HashMap<String, DeArrowBranding> {
    let Some(map) = body.as_object() else {
        return HashMap::new();
    };
    map.iter()
        .filter(|(vid, _)| mchub_models::is_valid_yt_video_id(vid))
        .filter_map(|(vid, value)| {
            let raw: RawBranding = serde_json::from_value(value.clone()).ok()?;
            Some((vid.clone(), pick_branding(vid, raw, crypto)))
        })
        .collect()
}

/// What the cache could not say about a list.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct BrandingGaps {
    /// Never looked up: these cards show the original title for now.
    pub missing: Vec<String>,
    /// Shown as they are, but due for another look.
    pub stale: Vec<String>,
}

impl BrandingGaps {
    pub fn is_empty(&self) -> bool {
        self.missing.is_empty() && self.stale.is_empty()
    }
}

/// Copies cached DeArrow titles / thumbnails onto summaries when the viewer enabled them.
/// Reads the cache only (no network); returns what has to be looked up.
pub fn apply_branding_to_videos(
    videos: &mut [TubeVideoSummary],
    prefs: &TubeDeArrowPrefs,
    cache: &TubeCache,
) -> ApiResult<BrandingGaps> {
    let mut gaps = BrandingGaps::default();
    if (!prefs.titles && !prefs.thumbnails) || videos.is_empty() {
        return Ok(gaps);
    }
    let ids: Vec<String> = videos.iter().map(|v| v.video_id.clone()).collect();
    let rows = cache.get_branding_many(&ids)?;
    let now = now_unix();
    for video in videos.iter_mut() {
        let row = rows
            .get(&video.video_id)
            .filter(|row| row.dearrow_fetched_at.is_some());
        let Some(row) = row else {
            gaps.missing.push(video.video_id.clone());
            continue;
        };
        if !row.dearrow_fresh(now) {
            gaps.stale.push(video.video_id.clone());
        }
        if prefs.titles {
            video.dearrow_title = row.dearrow_title.clone();
        }
        if prefs.thumbnails {
            video.dearrow_thumbnail_url = row.dearrow_thumbnail_url.clone();
        }
    }
    Ok(gaps)
}

type Bucket = Arc<HashMap<String, DeArrowBranding>>;

/// Lookups for lists, shared by everybody.
struct Lookups {
    buckets: Flights<Option<Bucket>>,
    turns: Semaphore,
    lists: Arc<Semaphore>,
    trouble: Mutex<Trouble>,
}

#[derive(Default)]
struct Trouble {
    failures: u32,
    until: Option<Instant>,
}

impl Default for Lookups {
    fn default() -> Self {
        Self {
            buckets: Flights::default(),
            turns: Semaphore::new(LOOKUPS_AT_ONCE),
            lists: Arc::new(Semaphore::new(MAX_WAITING_LISTS)),
            trouble: Mutex::default(),
        }
    }
}

impl Lookups {
    fn paused(&self) -> bool {
        let trouble = self.trouble.lock().unwrap_or_else(|e| e.into_inner());
        trouble.until.is_some_and(|until| Instant::now() < until)
    }

    fn note(&self, worked: bool) {
        let mut trouble = self.trouble.lock().unwrap_or_else(|e| e.into_inner());
        if worked {
            *trouble = Trouble::default();
            return;
        }
        trouble.failures += 1;
        if trouble.failures >= MAX_FAILURES {
            *trouble = Trouble {
                failures: 0,
                until: Some(Instant::now() + LOOKUP_PAUSE),
            };
        }
    }
}

#[derive(Clone)]
pub struct BrandingClient {
    http: reqwest::Client,
    dearrow_api_url: String,
    ryd_api_url: String,
    crypto: Crypto,
    lookups: Arc<Lookups>,
}

impl BrandingClient {
    pub fn new(http: reqwest::Client, dearrow_api_url: &str, crypto: Crypto) -> Self {
        Self {
            http,
            dearrow_api_url: dearrow_api_url.trim().trim_end_matches('/').to_string(),
            ryd_api_url: DEFAULT_RYD_API_URL.to_string(),
            crypto,
            lookups: Arc::default(),
        }
    }

    pub fn from_config(http: reqwest::Client, cfg: &TubeConfig, crypto: Crypto) -> Self {
        Self::new(http, &cfg.dearrow_api_url, crypto)
    }

    pub fn with_ryd_api_url(mut self, url: &str) -> Self {
        self.ryd_api_url = url.trim().trim_end_matches('/').to_string();
        self
    }

    /// Fetches every video in one hash-prefix bucket.
    pub async fn fetch_dearrow_prefix(
        &self,
        prefix: &str,
        timeout: Duration,
    ) -> ApiResult<HashMap<String, DeArrowBranding>> {
        if prefix.len() != 4 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApiError::BadRequest("Invalid DeArrow hash prefix".into()));
        }
        let resp = self
            .http
            .get(format!("{}/api/branding/{prefix}", self.dearrow_api_url))
            .timeout(timeout)
            .send()
            .await
            .map_err(|e| ApiError::BadGateway(format!("DeArrow lookup failed: {e}")))?;
        match resp.status() {
            StatusCode::NOT_FOUND => Ok(HashMap::new()),
            status if status.is_success() => {
                let body: serde_json::Value = resp.json().await.map_err(|e| {
                    ApiError::BadGateway(format!("DeArrow returned invalid JSON: {e}"))
                })?;
                Ok(parse_dearrow_response(&body, &self.crypto))
            }
            status => Err(ApiError::BadGateway(format!(
                "DeArrow lookup failed ({status})"
            ))),
        }
    }

    /// Cached-or-fetched DeArrow branding for one video. While DeArrow does not answer, that is
    /// the old one, which lists go on showing too, or `None`.
    pub async fn dearrow_for(&self, video_id: &str, cache: &TubeCache) -> Option<DeArrowBranding> {
        if !mchub_models::is_valid_yt_video_id(video_id) {
            return None;
        }
        let (own_cache, id) = (cache.clone(), video_id.to_string());
        let cached = blocking(move || own_cache.get_branding(&id)).await;
        let row = cached.ok().flatten();
        let fresh = row.as_ref().is_some_and(|r| r.dearrow_fresh(now_unix()));
        let known = row.map(|row| DeArrowBranding {
            title: row.dearrow_title,
            thumbnail_url: row.dearrow_thumbnail_url,
        });
        if fresh {
            return known;
        }
        let prefix = video_hash_prefix(video_id);
        let mut bucket = match self.fetch_dearrow_prefix(&prefix, BRANDING_TIMEOUT).await {
            Ok(bucket) => bucket,
            Err(err) => {
                tracing::debug!(error = %err, video_id, "DeArrow lookup unavailable");
                return known;
            }
        };
        let found = bucket.remove(video_id).unwrap_or_default();
        store(cache, vec![(video_id.to_string(), found.clone())]).await;
        Some(found)
    }

    /// Looks up `video_ids` (at most [`DEARROW_MAX_LOOKUPS`]) and stores the answers, on a task
    /// of its own. `None`: there is nothing to do, or DeArrow is not answering.
    pub fn look_up(&self, video_ids: Vec<String>, cache: &TubeCache) -> Option<JoinHandle<()>> {
        let mut buckets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for id in video_ids.into_iter().take(DEARROW_MAX_LOOKUPS) {
            if mchub_models::is_valid_yt_video_id(&id) {
                buckets.entry(video_hash_prefix(&id)).or_default().push(id);
            }
        }
        if buckets.is_empty() || self.lookups.paused() {
            return None;
        }
        let place = Arc::clone(&self.lookups.lists).try_acquire_owned().ok()?;
        let this = self.clone();
        let cache = cache.clone();
        Some(tokio::spawn(async move {
            let _place = place;
            stream::iter(buckets)
                .for_each_concurrent(LOOKUPS_AT_ONCE, |(prefix, ids)| {
                    let (this, cache) = (&this, &cache);
                    async move {
                        // A video the bucket lacks is stored too: nobody has touched its title.
                        if let Some(bucket) = this.bucket(prefix).await {
                            let found = ids
                                .into_iter()
                                .map(|id| {
                                    let branding = bucket.get(&id).cloned().unwrap_or_default();
                                    (id, branding)
                                })
                                .collect();
                            store(cache, found).await;
                        }
                    }
                })
                .await;
        }))
    }

    /// One bucket, fetched once however many lists need it.
    async fn bucket(&self, prefix: String) -> Option<Bucket> {
        let this = self.clone();
        self.lookups
            .buckets
            .run(&prefix.clone(), move |answer| async move {
                let _turn = this.lookups.turns.acquire().await;
                // Others may have found out while this one was waiting.
                if this.lookups.paused() {
                    return answer.send(None);
                }
                let bucket = this.fetch_dearrow_prefix(&prefix, LOOKUP_TIMEOUT).await;
                this.lookups.note(bucket.is_ok());
                answer.send(match bucket {
                    Ok(bucket) => Some(Arc::new(bucket)),
                    Err(err) => {
                        tracing::debug!(error = %err, "DeArrow lookup unavailable");
                        None
                    }
                });
            })
            .await
            .flatten()
    }

    /// Cached-or-fetched Return YouTube Dislike count (fail-open: `None` on errors).
    pub async fn dislikes_for(&self, video_id: &str, cache: &TubeCache) -> Option<u64> {
        if !mchub_models::is_valid_yt_video_id(video_id) {
            return None;
        }
        let now = now_unix();
        if let Ok(Some(row)) = cache.get_branding(video_id) {
            if row.dislikes_fresh(now) {
                return row.dislike_count;
            }
        }
        let resp = self
            .http
            .get(format!("{}/votes", self.ryd_api_url))
            .query(&[("videoId", video_id)])
            .timeout(BRANDING_TIMEOUT)
            .send()
            .await
            .ok()?;
        let count = match resp.status() {
            StatusCode::NOT_FOUND | StatusCode::BAD_REQUEST => None,
            status if status.is_success() => resp
                .json::<RawDislikes>()
                .await
                .ok()?
                .dislikes
                .and_then(|d| u64::try_from(d).ok()),
            _ => return None,
        };
        if let Err(err) = cache.upsert_dislikes(video_id, count, now) {
            tracing::debug!(error = %err, "Failed to cache dislike count");
        }
        count
    }
}

async fn store(cache: &TubeCache, found: Vec<(String, DeArrowBranding)>) {
    let cache = cache.clone();
    let stored = blocking(move || {
        let rows = found
            .iter()
            .map(|(id, b)| (id.as_str(), b.title.as_deref(), b.thumbnail_url.as_deref()));
        cache.upsert_branding_many(rows, now_unix())
    })
    .await;
    if let Err(err) = stored {
        tracing::debug!(error = %err, "Failed to cache DeArrow branding");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, Query};
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};

    const VID: &str = "dQw4w9WgXcQ";

    #[test]
    fn picks_first_trusted_non_original_title_and_thumbnail() {
        let crypto = crate::tube::test_crypto();
        let body = json!({
            VID: {
                "titles": [
                    {"title": ">Better title", "original": false, "votes": 3, "locked": false},
                    {"title": "Other", "original": false, "votes": 1, "locked": false}
                ],
                "thumbnails": [
                    {"timestamp": 42.5, "original": false, "votes": 0, "locked": false}
                ],
                "randomTime": 0.3,
                "videoDuration": 212
            },
            "aaaaaaaaaaa": {
                "titles": [{"title": "Orig", "original": true, "votes": 5, "locked": false}],
                "thumbnails": [{"timestamp": null, "original": true, "votes": 1, "locked": false}]
            },
            "not-a-video-id": {"titles": []}
        });
        let parsed = parse_dearrow_response(&body, &crypto);
        assert_eq!(parsed.len(), 2);
        let b = &parsed[VID];
        assert_eq!(b.title.as_deref(), Some("Better title"));
        let thumb = b.thumbnail_url.as_deref().unwrap();
        assert!(thumb.starts_with("/api/hub/tube/img/r/"));
        assert_eq!(parsed["aaaaaaaaaaa"], DeArrowBranding::default());
    }

    #[test]
    fn applies_cached_branding_only_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let cache = TubeCache::open(dir.path()).unwrap();
        cache
            .upsert_branding(
                VID,
                Some("Clear title"),
                Some("/api/hub/tube/img/r/x?sig=y"),
                now_unix(),
            )
            .unwrap();
        let mut videos = vec![TubeVideoSummary {
            video_id: VID.into(),
            title: "CLICKBAIT!!!".into(),
            ..Default::default()
        }];
        let off = TubeDeArrowPrefs::default();
        let gaps = apply_branding_to_videos(&mut videos, &off, &cache).unwrap();
        assert!(gaps.is_empty());
        assert!(videos[0].dearrow_title.is_none());
        let on = TubeDeArrowPrefs {
            titles: true,
            thumbnails: false,
            return_dislikes: true,
        };
        let gaps = apply_branding_to_videos(&mut videos, &on, &cache).unwrap();
        assert!(gaps.is_empty());
        assert_eq!(videos[0].dearrow_title.as_deref(), Some("Clear title"));
        assert!(videos[0].dearrow_thumbnail_url.is_none());

        // An old title is still shown while it is looked up again. A dislike count alone says
        // nothing about the title.
        let old = now_unix() - 2 * 86_400;
        cache.upsert_branding(VID, Some("Old"), None, old).unwrap();
        cache
            .upsert_dislikes("aaaaaaaaaaa", Some(3), now_unix())
            .unwrap();
        videos.push(TubeVideoSummary {
            video_id: "aaaaaaaaaaa".into(),
            ..Default::default()
        });
        let gaps = apply_branding_to_videos(&mut videos, &on, &cache).unwrap();
        assert_eq!(videos[0].dearrow_title.as_deref(), Some("Old"));
        assert_eq!(gaps.stale, [VID]);
        assert_eq!(gaps.missing, ["aaaaaaaaaaa"]);
    }

    /// A DeArrow that answers every bucket with one title for `VID`, or fails.
    async fn stub(hits: Arc<AtomicUsize>, works: bool) -> BrandingClient {
        let app = Router::new().route(
            "/api/branding/{prefix}",
            get(move || {
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if !works {
                        return Err(axum::http::StatusCode::BAD_GATEWAY);
                    }
                    let titles = json!([{"title": "Community", "votes": 1}]);
                    Ok(Json(json!({
                        VID: {"titles": titles, "thumbnails": []},
                        "zzzzzzzzzzz": {"titles": titles, "thumbnails": []}
                    })))
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await });
        let http = reqwest::Client::new();
        BrandingClient::new(http, &format!("http://{addr}"), crate::tube::test_crypto())
    }

    #[tokio::test]
    async fn lists_share_lookups_and_keep_only_what_they_asked_for() {
        let hits = Arc::new(AtomicUsize::new(0));
        let client = stub(Arc::clone(&hits), true).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = TubeCache::open(dir.path()).unwrap();
        let other = "bbbbbbbbbbb".to_string();
        let ids = vec![VID.to_string(), other.clone(), "not a video".into()];
        let one = client.look_up(ids.clone(), &cache).unwrap();
        let two = client.look_up(ids, &cache).unwrap();
        one.await.unwrap();
        two.await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 2, "one per bucket");
        let title = |id: &str| cache.get_branding(id).unwrap().map(|row| row.dearrow_title);
        assert_eq!(title(VID), Some(Some("Community".into())));
        assert_eq!(title(&other), Some(None), "known to have none");
        assert_eq!(title("zzzzzzzzzzz"), None, "nobody asked");
        assert!(client.look_up(Vec::new(), &cache).is_none());
    }

    #[tokio::test]
    async fn dearrow_is_left_alone_while_it_fails() {
        let hits = Arc::new(AtomicUsize::new(0));
        let client = stub(Arc::clone(&hits), false).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = TubeCache::open(dir.path()).unwrap();
        let ids: Vec<String> = (0..60).map(|n| format!("video{n:06}")).collect();
        client.look_up(ids.clone(), &cache).unwrap().await.unwrap();
        let asked = hits.load(Ordering::SeqCst);
        assert!(
            asked < MAX_FAILURES as usize + LOOKUPS_AT_ONCE,
            "asked {asked} times"
        );
        assert!(client.look_up(ids.clone(), &cache).is_none());
        assert!(cache.get_branding_many(&ids).unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_old_title_stands_in_while_dearrow_fails() {
        let client = stub(Arc::new(AtomicUsize::new(0)), false).await;
        let dir = tempfile::tempdir().unwrap();
        let cache = TubeCache::open(dir.path()).unwrap();
        assert_eq!(client.dearrow_for(VID, &cache).await, None);
        let old = now_unix() - 2 * 86_400;
        cache.upsert_branding(VID, Some("Old"), None, old).unwrap();
        let known = client.dearrow_for(VID, &cache).await.unwrap();
        assert_eq!(known.title.as_deref(), Some("Old"));
        let row = cache.get_branding(VID).unwrap().unwrap();
        assert!(!row.dearrow_fresh(now_unix()), "asked again next time");
    }

    #[tokio::test]
    async fn fetches_caches_and_negatively_caches_branding_and_dislikes() {
        let branding_hits = Arc::new(AtomicUsize::new(0));
        let ryd_hits = Arc::new(AtomicUsize::new(0));
        let bh = Arc::clone(&branding_hits);
        let rh = Arc::clone(&ryd_hits);
        let app = Router::new()
            .route(
                "/api/branding/{prefix}",
                get(move |Path(_prefix): Path<String>| {
                    let bh = Arc::clone(&bh);
                    async move {
                        bh.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            VID: {"titles": [{"title": "Community", "original": false,
                                              "votes": 1, "locked": false}],
                                  "thumbnails": []}
                        }))
                    }
                }),
            )
            .route(
                "/votes",
                get(move |Query(q): Query<HashMap<String, String>>| {
                    let rh = Arc::clone(&rh);
                    async move {
                        rh.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(q.get("videoId").map(String::as_str), Some(VID));
                        Json(json!({"id": VID, "likes": 10, "dislikes": 4}))
                    }
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let dir = tempfile::tempdir().unwrap();
        let cache = TubeCache::open(dir.path()).unwrap();
        let base = format!("http://{addr}");
        let client = BrandingClient::new(reqwest::Client::new(), &base, crate::tube::test_crypto())
            .with_ryd_api_url(&base);

        let b = client.dearrow_for(VID, &cache).await.unwrap();
        assert_eq!(b.title.as_deref(), Some("Community"));
        assert!(client.dearrow_for(VID, &cache).await.is_some());
        assert_eq!(branding_hits.load(Ordering::SeqCst), 1);

        // A miss in a fetched bucket is negatively cached.
        let other = "bbbbbbbbbbb";
        let nothing = Some(DeArrowBranding::default());
        assert_eq!(client.dearrow_for(other, &cache).await, nothing);
        assert_eq!(client.dearrow_for(other, &cache).await, nothing);
        assert_eq!(branding_hits.load(Ordering::SeqCst), 2);

        assert_eq!(client.dislikes_for(VID, &cache).await, Some(4));
        assert_eq!(client.dislikes_for(VID, &cache).await, Some(4));
        assert_eq!(ryd_hits.load(Ordering::SeqCst), 1);
        let row = cache.get_branding(VID).unwrap().unwrap();
        assert_eq!(row.dearrow_title.as_deref(), Some("Community"));
        assert_eq!(row.dislike_count, Some(4));
    }
}
