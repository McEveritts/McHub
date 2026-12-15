//! DeArrow community titles / thumbnails (k-anonymous 4-char hash-prefix lookups) and Return
//! YouTube Dislike counts, cached for 24h in `tube_branding_cache`.

use super::cache::TubeCache;
use super::{clean_text, now_unix, signed_remote_img_url, video_hash_prefix};
use crate::config::TubeConfig;
use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use futures::stream::{self, StreamExt};
use mchub_models::{TubeDeArrowPrefs, TubeVideoSummary};
use reqwest::StatusCode;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::time::Duration;

/// Time budget for each DeArrow / RYD request.
pub const BRANDING_TIMEOUT: Duration = Duration::from_millis(1_500);
pub const DEFAULT_RYD_API_URL: &str = "https://returnyoutubedislikeapi.com";
/// DeArrow thumbnail renderer (allowlisted in the image proxy).
pub const DEARROW_THUMB_BASE: &str = "https://dearrow-thumb.ajay.app/api/v1/getThumbnail";
/// Max distinct hash prefixes fetched per prefetch call.
pub const DEARROW_PREFETCH_MAX_PREFIXES: usize = 24;
const DEARROW_PREFETCH_CONCURRENCY: usize = 4;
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

/// Copies cached DeArrow titles / thumbnails onto summaries when the viewer enabled them.
/// Reads the cache only (no network); returns how many videos received branding.
pub fn apply_branding_to_videos(
    videos: &mut [TubeVideoSummary],
    prefs: &TubeDeArrowPrefs,
    cache: &TubeCache,
) -> ApiResult<usize> {
    if (!prefs.titles && !prefs.thumbnails) || videos.is_empty() {
        return Ok(0);
    }
    let ids: Vec<String> = videos.iter().map(|v| v.video_id.clone()).collect();
    let rows = cache.get_branding_many(&ids)?;
    let mut applied = 0usize;
    for video in videos.iter_mut() {
        let Some(row) = rows.get(&video.video_id) else {
            continue;
        };
        let mut touched = false;
        if prefs.titles {
            if let Some(title) = row.dearrow_title.clone() {
                video.dearrow_title = Some(title);
                touched = true;
            }
        }
        if prefs.thumbnails {
            if let Some(url) = row.dearrow_thumbnail_url.clone() {
                video.dearrow_thumbnail_url = Some(url);
                touched = true;
            }
        }
        if touched {
            applied += 1;
        }
    }
    Ok(applied)
}

pub struct BrandingClient {
    http: reqwest::Client,
    dearrow_api_url: String,
    ryd_api_url: String,
    crypto: Crypto,
}

impl BrandingClient {
    pub fn new(http: reqwest::Client, dearrow_api_url: &str, crypto: Crypto) -> Self {
        Self {
            http,
            dearrow_api_url: dearrow_api_url.trim().trim_end_matches('/').to_string(),
            ryd_api_url: DEFAULT_RYD_API_URL.to_string(),
            crypto,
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
    ) -> ApiResult<HashMap<String, DeArrowBranding>> {
        if prefix.len() != 4 || !prefix.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(ApiError::BadRequest("Invalid DeArrow hash prefix".into()));
        }
        let resp = self
            .http
            .get(format!("{}/api/branding/{prefix}", self.dearrow_api_url))
            .timeout(BRANDING_TIMEOUT)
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

    /// Fetches and caches one prefix bucket, negatively caching `requested` ids it lacks.
    async fn refresh_prefix(
        &self,
        prefix: &str,
        requested: &[String],
        cache: &TubeCache,
    ) -> ApiResult<HashMap<String, DeArrowBranding>> {
        let found = self.fetch_dearrow_prefix(prefix).await?;
        let now = now_unix();
        for (vid, branding) in &found {
            cache.upsert_branding(
                vid,
                branding.title.as_deref(),
                branding.thumbnail_url.as_deref(),
                now,
            )?;
        }
        for vid in requested {
            if !found.contains_key(vid) {
                cache.upsert_branding(vid, None, None, now)?;
            }
        }
        Ok(found)
    }

    /// Cached-or-fetched DeArrow branding for one video (fail-open: `None` on errors).
    pub async fn dearrow_for(&self, video_id: &str, cache: &TubeCache) -> Option<DeArrowBranding> {
        if !mchub_models::is_valid_yt_video_id(video_id) {
            return None;
        }
        let now = now_unix();
        if let Ok(Some(row)) = cache.get_branding(video_id) {
            if row.dearrow_fresh(now) {
                return Some(DeArrowBranding {
                    title: row.dearrow_title,
                    thumbnail_url: row.dearrow_thumbnail_url,
                });
            }
        }
        let prefix = video_hash_prefix(video_id);
        match self
            .refresh_prefix(&prefix, &[video_id.to_string()], cache)
            .await
        {
            Ok(mut found) => Some(found.remove(video_id).unwrap_or_default()),
            Err(err) => {
                tracing::debug!(error = %err, video_id, "DeArrow lookup unavailable");
                None
            }
        }
    }

    /// Warms the branding cache for a list of videos (stale/missing only), fetching at most
    /// [`DEARROW_PREFETCH_MAX_PREFIXES`] buckets with bounded concurrency. Returns the number
    /// of buckets fetched successfully.
    pub async fn prefetch_dearrow(&self, video_ids: &[String], cache: &TubeCache) -> usize {
        let now = now_unix();
        let fresh = cache.get_branding_many(video_ids).unwrap_or_default();
        let mut buckets: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for vid in video_ids {
            if !mchub_models::is_valid_yt_video_id(vid) {
                continue;
            }
            if fresh.get(vid).is_some_and(|row| row.dearrow_fresh(now)) {
                continue;
            }
            buckets
                .entry(video_hash_prefix(vid))
                .or_default()
                .push(vid.clone());
        }
        stream::iter(buckets.into_iter().take(DEARROW_PREFETCH_MAX_PREFIXES))
            .map(|(prefix, ids)| async move {
                self.refresh_prefix(&prefix, &ids, cache).await.is_ok()
            })
            .buffer_unordered(DEARROW_PREFETCH_CONCURRENCY)
            .filter(|ok| std::future::ready(*ok))
            .count()
            .await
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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, Query};
    use axum::routing::get;
    use axum::{Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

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
        assert_eq!(
            apply_branding_to_videos(&mut videos, &off, &cache).unwrap(),
            0
        );
        assert!(videos[0].dearrow_title.is_none());
        let on = TubeDeArrowPrefs {
            titles: true,
            thumbnails: false,
            return_dislikes: true,
        };
        assert_eq!(
            apply_branding_to_videos(&mut videos, &on, &cache).unwrap(),
            1
        );
        assert_eq!(videos[0].dearrow_title.as_deref(), Some("Clear title"));
        assert!(videos[0].dearrow_thumbnail_url.is_none());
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
        let other = "bbbbbbbbbbb".to_string();
        assert_eq!(
            client
                .prefetch_dearrow(&[VID.to_string(), other.clone()], &cache)
                .await,
            1
        );
        assert_eq!(branding_hits.load(Ordering::SeqCst), 2);
        assert_eq!(
            client
                .prefetch_dearrow(&[VID.to_string(), other.clone()], &cache)
                .await,
            0
        );
        assert_eq!(branding_hits.load(Ordering::SeqCst), 2);
        let row = cache.get_branding(&other).unwrap().unwrap();
        assert!(row.dearrow_title.is_none());

        assert_eq!(client.dislikes_for(VID, &cache).await, Some(4));
        assert_eq!(client.dislikes_for(VID, &cache).await, Some(4));
        assert_eq!(ryd_hits.load(Ordering::SeqCst), 1);
        let row = cache.get_branding(VID).unwrap().unwrap();
        assert_eq!(row.dearrow_title.as_deref(), Some("Community"));
        assert_eq!(row.dislike_count, Some(4));
    }
}
