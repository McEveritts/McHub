//! Built-in SponsorBlock engine: privacy-preserving k-anonymous segment lookups (4-char
//! SHA-256 prefix), a 30-minute in-memory prefix LRU, server-side segment filtering with an
//! SSAI / duration-mismatch guard, and community voting + submission.

use super::{clean_text, video_hash_prefix};
use crate::config::TubeConfig;
use crate::error::{ApiError, ApiResult};
use mchub_models::{
    SponsorAction, SponsorSegment, SponsorSubmitRequest, TubeSponsorBlockPrefs,
    SPONSORBLOCK_CATEGORIES,
};
use reqwest::StatusCode;
use serde::Deserialize;
use serde_json::json;
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Total time budget for a segment lookup (connect + response + body).
pub const SPONSORBLOCK_LOOKUP_TIMEOUT: Duration = Duration::from_millis(1_500);
/// Time budget for vote / submit calls.
pub const SPONSORBLOCK_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Prefix cache TTL (hits and empty results alike).
pub const SPONSORBLOCK_PREFIX_TTL: Duration = Duration::from_secs(30 * 60);
/// Maximum cached hash prefixes.
pub const SPONSORBLOCK_PREFIX_CACHE_MAX: usize = 4_096;
/// Max tolerated difference between the segment's recorded video duration and the real one.
pub const SSAI_DURATION_TOLERANCE_SECS: f64 = 2.0;
/// Minimum timed-segment length kept (point / full-video labels are exempt).
pub const MIN_SEGMENT_SECS: f64 = 1.0;

const ACTION_TYPES_JSON: &str = r#"["skip","mute","full","poi","chapter"]"#;
const SUBMIT_ACTION_TYPES: [&str; 4] = ["skip", "mute", "full", "poi"];
const MAX_ERROR_BODY_CHARS: usize = 200;

/// Filtered segments for one video plus the SSAI suspicion flag.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SponsorLookup {
    pub segments: Vec<SponsorSegment>,
    pub ssai_suspected: bool,
}

#[derive(Debug, Deserialize)]
struct RawVideoEntry {
    #[serde(rename = "videoID", default)]
    video_id: String,
    #[serde(default)]
    segments: Vec<RawSegment>,
}

#[derive(Debug, Deserialize)]
struct RawSegment {
    #[serde(default)]
    segment: Vec<f64>,
    #[serde(rename = "UUID", default)]
    uuid: String,
    #[serde(default)]
    category: String,
    #[serde(rename = "actionType", default)]
    action_type: String,
    #[serde(rename = "videoDuration", default)]
    video_duration: f64,
    #[serde(default)]
    locked: serde_json::Value,
    #[serde(default)]
    votes: i64,
    #[serde(default)]
    description: Option<String>,
}

impl RawSegment {
    fn into_segment(self) -> Option<SponsorSegment> {
        let (start, end) = match self.segment.as_slice() {
            [start, end] => (*start, *end),
            _ => return None,
        };
        if self.uuid.is_empty() || self.category.is_empty() {
            return None;
        }
        let locked = match &self.locked {
            serde_json::Value::Bool(b) => *b,
            serde_json::Value::Number(n) => n.as_i64().unwrap_or(0) != 0,
            _ => false,
        };
        Some(SponsorSegment {
            uuid: clean_text(&self.uuid, 128),
            category: clean_text(&self.category, 40),
            action_type: if self.action_type.is_empty() {
                "skip".to_string()
            } else {
                clean_text(&self.action_type, 20)
            },
            start_secs: start,
            end_secs: end,
            video_duration: if self.video_duration.is_finite() {
                self.video_duration.max(0.0)
            } else {
                0.0
            },
            votes: self.votes,
            locked,
            description: self
                .description
                .map(|d| clean_text(&d, 200))
                .filter(|d| !d.is_empty()),
        })
    }
}

#[derive(Debug, Deserialize)]
struct SubmitResponseEntry {
    #[serde(rename = "UUID")]
    uuid: String,
}

struct PrefixEntry {
    fetched: Instant,
    last_used: Instant,
    videos: HashMap<String, Vec<SponsorSegment>>,
}

/// Server-side filtering of raw community segments for one viewer:
/// - category must be enabled (action not `Off`/`Unknown`);
/// - keep `locked || votes >= 0`;
/// - drop timed segments shorter than `max(1s, prefs.min_segment_secs)` (`poi`/`full` exempt);
/// - duration-mismatch guard: when both the real and the recorded duration are known and differ
///   by more than 2s, drop segments the viewer would auto-skip/mute and flag `ssai_suspected`.
pub fn filter_segments(
    raw: &[SponsorSegment],
    prefs: &TubeSponsorBlockPrefs,
    actual_duration_secs: f64,
) -> SponsorLookup {
    let mut out = SponsorLookup::default();
    if !prefs.enabled {
        return out;
    }
    let min_len = if prefs.min_segment_secs.is_finite() {
        prefs.min_segment_secs.max(MIN_SEGMENT_SECS)
    } else {
        MIN_SEGMENT_SECS
    };
    let actual = if actual_duration_secs.is_finite() {
        actual_duration_secs
    } else {
        0.0
    };
    let mut seen = HashSet::new();
    for seg in raw {
        let action = prefs
            .categories
            .get(&seg.category)
            .copied()
            .unwrap_or(SponsorAction::Off);
        if matches!(action, SponsorAction::Off | SponsorAction::Unknown) {
            continue;
        }
        if !(seg.start_secs.is_finite() && seg.end_secs.is_finite())
            || seg.start_secs < 0.0
            || seg.end_secs < seg.start_secs
        {
            continue;
        }
        if !(seg.locked || seg.votes >= 0) {
            continue;
        }
        let is_point = matches!(seg.action_type.as_str(), "poi" | "full");
        if !is_point && seg.end_secs - seg.start_secs < min_len {
            continue;
        }
        let mismatch = actual > 0.0
            && seg.video_duration > 0.0
            && (seg.video_duration - actual).abs() > SSAI_DURATION_TOLERANCE_SECS;
        if mismatch {
            out.ssai_suspected = true;
            let auto = matches!(action, SponsorAction::AutoSkip | SponsorAction::Mute)
                && matches!(seg.action_type.as_str(), "skip" | "mute");
            if auto {
                continue;
            }
        }
        if seen.insert(seg.uuid.clone()) {
            out.segments.push(seg.clone());
        }
    }
    out.segments.sort_by(|a, b| {
        a.start_secs
            .total_cmp(&b.start_secs)
            .then_with(|| a.end_secs.total_cmp(&b.end_secs))
    });
    out
}

fn is_valid_segment_uuid(uuid: &str) -> bool {
    (8..=128).contains(&uuid.len()) && uuid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

async fn error_from_response(resp: reqwest::Response, what: &str) -> ApiError {
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let detail = clean_text(&body, MAX_ERROR_BODY_CHARS);
    let msg = if detail.is_empty() {
        format!("SponsorBlock {what} failed ({status})")
    } else {
        format!("SponsorBlock {what} failed ({status}): {detail}")
    };
    match status {
        StatusCode::BAD_REQUEST => ApiError::BadRequest(msg),
        StatusCode::FORBIDDEN => ApiError::Forbidden(msg),
        StatusCode::CONFLICT => ApiError::Conflict(msg),
        StatusCode::TOO_MANY_REQUESTS => ApiError::TooManyRequests(msg),
        _ => ApiError::BadGateway(msg),
    }
}

pub struct SponsorBlockClient {
    http: reqwest::Client,
    api_url: String,
    user_agent: String,
    cache: Mutex<HashMap<String, PrefixEntry>>,
}

impl SponsorBlockClient {
    pub fn new(http: reqwest::Client, api_url: &str) -> Self {
        Self {
            http,
            api_url: api_url.trim().trim_end_matches('/').to_string(),
            user_agent: format!("McHub/{}", env!("CARGO_PKG_VERSION")),
            cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn from_config(http: reqwest::Client, cfg: &TubeConfig) -> Self {
        Self::new(http, &cfg.sponsorblock_api_url)
    }

    pub fn api_url(&self) -> &str {
        &self.api_url
    }

    pub fn cached_prefixes(&self) -> usize {
        self.cache.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    fn cache_get(&self, prefix: &str, video_id: &str) -> Option<Vec<SponsorSegment>> {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        let entry = guard.get_mut(prefix)?;
        if now.duration_since(entry.fetched) >= SPONSORBLOCK_PREFIX_TTL {
            guard.remove(prefix);
            return None;
        }
        entry.last_used = now;
        Some(entry.videos.get(video_id).cloned().unwrap_or_default())
    }

    fn cache_put(&self, prefix: String, videos: HashMap<String, Vec<SponsorSegment>>) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        if guard.len() >= SPONSORBLOCK_PREFIX_CACHE_MAX && !guard.contains_key(&prefix) {
            guard.retain(|_, e| now.duration_since(e.fetched) < SPONSORBLOCK_PREFIX_TTL);
            while guard.len() >= SPONSORBLOCK_PREFIX_CACHE_MAX {
                let Some(oldest) = guard
                    .iter()
                    .min_by_key(|(_, e)| e.last_used)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                guard.remove(&oldest);
            }
        }
        guard.insert(
            prefix,
            PrefixEntry {
                fetched: now,
                last_used: now,
                videos,
            },
        );
    }

    /// Drops the cached prefix bucket containing `video_id`.
    pub fn invalidate_video(&self, video_id: &str) {
        let prefix = video_hash_prefix(video_id);
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&prefix);
    }

    fn invalidate_uuid(&self, uuid: &str) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, entry| {
            !entry
                .videos
                .values()
                .any(|segs| segs.iter().any(|s| s.uuid == uuid))
        });
    }

    /// [`Self::fetch_segments`] without asking anybody.
    pub fn cached_segments(&self, video_id: &str) -> Option<Vec<SponsorSegment>> {
        self.cache_get(&video_hash_prefix(video_id), video_id)
    }

    /// Raw (unfiltered) community segments for `video_id`, served from the prefix cache when
    /// fresh. Every known category is requested so one cached bucket serves all viewers.
    pub async fn fetch_segments(&self, video_id: &str) -> ApiResult<Vec<SponsorSegment>> {
        if !mchub_models::is_valid_yt_video_id(video_id) {
            return Err(ApiError::BadRequest("Invalid YouTube video id".into()));
        }
        let prefix = video_hash_prefix(video_id);
        if let Some(hit) = self.cache_get(&prefix, video_id) {
            return Ok(hit);
        }
        let categories = serde_json::to_string(&SPONSORBLOCK_CATEGORIES)?;
        let url = format!("{}/api/skipSegments/{prefix}", self.api_url);
        let resp = self
            .http
            .get(&url)
            .query(&[
                ("categories", categories.as_str()),
                ("actionTypes", ACTION_TYPES_JSON),
            ])
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .timeout(SPONSORBLOCK_LOOKUP_TIMEOUT)
            .send()
            .await
            .map_err(|e| ApiError::BadGateway(format!("SponsorBlock lookup failed: {e}")))?;
        let videos: HashMap<String, Vec<SponsorSegment>> = match resp.status() {
            StatusCode::NOT_FOUND => HashMap::new(),
            status if status.is_success() => {
                let entries: Vec<RawVideoEntry> = resp.json().await.map_err(|e| {
                    ApiError::BadGateway(format!("SponsorBlock returned invalid JSON: {e}"))
                })?;
                entries
                    .into_iter()
                    .filter(|e| mchub_models::is_valid_yt_video_id(&e.video_id))
                    .map(|e| {
                        let segs = e
                            .segments
                            .into_iter()
                            .filter_map(RawSegment::into_segment)
                            .collect();
                        (e.video_id, segs)
                    })
                    .collect()
            }
            _ => return Err(error_from_response(resp, "lookup").await),
        };
        let result = videos.get(video_id).cloned().unwrap_or_default();
        self.cache_put(prefix, videos);
        Ok(result)
    }

    /// Fail-open lookup filtered for one viewer. Network or upstream errors yield no segments.
    pub async fn lookup(
        &self,
        video_id: &str,
        prefs: &TubeSponsorBlockPrefs,
        actual_duration_secs: f64,
    ) -> SponsorLookup {
        if !prefs.enabled {
            return SponsorLookup::default();
        }
        match self.fetch_segments(video_id).await {
            Ok(raw) => filter_segments(&raw, prefs, actual_duration_secs),
            Err(err) => {
                tracing::debug!(error = %err, video_id, "SponsorBlock lookup unavailable");
                SponsorLookup::default()
            }
        }
    }

    /// Votes on a segment (`1` up, `0` down, `20` undo) and invalidates its cached bucket.
    pub async fn vote_segment(
        &self,
        uuid: &str,
        vote_type: i32,
        sb_user_id: &str,
    ) -> ApiResult<()> {
        let uuid = uuid.trim();
        if !is_valid_segment_uuid(uuid) {
            return Err(ApiError::BadRequest(
                "Invalid SponsorBlock segment id".into(),
            ));
        }
        if !matches!(vote_type, 0 | 1 | 20) {
            return Err(ApiError::BadRequest(
                "vote_type must be 1 (up), 0 (down) or 20 (undo)".into(),
            ));
        }
        if sb_user_id.trim().is_empty() {
            return Err(ApiError::BadRequest("Missing SponsorBlock user id".into()));
        }
        let resp = self
            .http
            .post(format!("{}/api/voteOnSponsorTime", self.api_url))
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .json(&json!({ "UUID": uuid, "userID": sb_user_id, "type": vote_type }))
            .timeout(SPONSORBLOCK_WRITE_TIMEOUT)
            .send()
            .await
            .map_err(|e| ApiError::BadGateway(format!("SponsorBlock vote failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(error_from_response(resp, "vote").await);
        }
        self.invalidate_uuid(uuid);
        Ok(())
    }

    /// Validates and submits a new segment; returns the new segment UUIDs.
    pub async fn submit_segment(
        &self,
        req: &SponsorSubmitRequest,
        sb_user_id: &str,
    ) -> ApiResult<Vec<String>> {
        validate_submission(req)?;
        if sb_user_id.trim().is_empty() {
            return Err(ApiError::BadRequest("Missing SponsorBlock user id".into()));
        }
        let body = json!({
            "videoID": req.video_id,
            "userID": sb_user_id,
            "userAgent": self.user_agent,
            "videoDuration": req.video_duration,
            "segments": [{
                "segment": [req.start_secs, req.end_secs],
                "category": req.category,
                "actionType": req.action_type,
            }],
        });
        let resp = self
            .http
            .post(format!("{}/api/skipSegments", self.api_url))
            .header(reqwest::header::USER_AGENT, &self.user_agent)
            .json(&body)
            .timeout(SPONSORBLOCK_WRITE_TIMEOUT)
            .send()
            .await
            .map_err(|e| ApiError::BadGateway(format!("SponsorBlock submit failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(error_from_response(resp, "submission").await);
        }
        let entries: Vec<SubmitResponseEntry> = resp.json().await.unwrap_or_default();
        self.invalidate_video(&req.video_id);
        Ok(entries.into_iter().map(|e| e.uuid).collect())
    }
}

/// Validates a segment submission before it leaves the server.
pub fn validate_submission(req: &SponsorSubmitRequest) -> ApiResult<()> {
    if !mchub_models::is_valid_yt_video_id(&req.video_id) {
        return Err(ApiError::BadRequest("Invalid YouTube video id".into()));
    }
    if !SPONSORBLOCK_CATEGORIES.contains(&req.category.as_str()) {
        return Err(ApiError::BadRequest("Unknown SponsorBlock category".into()));
    }
    if !SUBMIT_ACTION_TYPES.contains(&req.action_type.as_str()) {
        return Err(ApiError::BadRequest(
            "Unknown SponsorBlock action type".into(),
        ));
    }
    let (start, end, duration) = (req.start_secs, req.end_secs, req.video_duration);
    if !(start.is_finite() && end.is_finite() && duration.is_finite()) {
        return Err(ApiError::BadRequest("Segment times must be finite".into()));
    }
    if duration <= 0.0 || start < 0.0 || end < start || end > duration + 1.0 {
        return Err(ApiError::BadRequest(
            "Segment must lie within the video duration".into(),
        ));
    }
    let point_category = req.category == "poi_highlight";
    if point_category != (req.action_type == "poi") {
        return Err(ApiError::BadRequest(
            "poi_highlight segments must use the poi action (and only they may)".into(),
        ));
    }
    if req.action_type != "poi" && req.action_type != "full" && end - start < MIN_SEGMENT_SECS {
        return Err(ApiError::BadRequest(
            "Segments must be at least 1 second long".into(),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::Path;
    use axum::routing::{get, post};
    use axum::{Json, Router};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const VID: &str = "dQw4w9WgXcQ";

    fn seg(uuid: &str, category: &str, action: &str, start: f64, end: f64) -> SponsorSegment {
        SponsorSegment {
            uuid: uuid.into(),
            category: category.into(),
            action_type: action.into(),
            start_secs: start,
            end_secs: end,
            video_duration: 300.0,
            votes: 0,
            locked: false,
            description: None,
        }
    }

    #[test]
    fn filters_votes_lengths_categories_and_sorts() {
        let prefs = TubeSponsorBlockPrefs::default();
        let mut downvoted = seg("u-down-0001", "sponsor", "skip", 10.0, 20.0);
        downvoted.votes = -2;
        let mut locked_down = seg("u-lock-0001", "sponsor", "skip", 30.0, 40.0);
        locked_down.votes = -5;
        locked_down.locked = true;
        let raw = vec![
            seg("u-intro-001", "intro", "skip", 50.0, 60.0),
            downvoted,
            locked_down,
            seg("u-tiny-0001", "sponsor", "skip", 5.0, 5.4),
            seg("u-poi-00001", "poi_highlight", "poi", 70.0, 70.0),
            seg("u-music-001", "music_offtopic", "skip", 80.0, 90.0),
            seg("u-intro-001", "intro", "skip", 50.0, 60.0),
        ];
        let out = filter_segments(&raw, &prefs, 300.0);
        let ids: Vec<&str> = out.segments.iter().map(|s| s.uuid.as_str()).collect();
        assert_eq!(ids, vec!["u-lock-0001", "u-intro-001", "u-poi-00001"]);
        assert!(!out.ssai_suspected);

        let disabled = TubeSponsorBlockPrefs {
            enabled: false,
            ..Default::default()
        };
        assert!(filter_segments(&raw, &disabled, 300.0).segments.is_empty());
    }

    #[test]
    fn duration_mismatch_drops_auto_skips_and_flags_ssai() {
        let prefs = TubeSponsorBlockPrefs::default();
        let raw = vec![
            seg("u-sponsor-1", "sponsor", "skip", 10.0, 20.0),
            seg("u-intro-001", "intro", "skip", 0.0, 8.0),
            seg("u-poi-00001", "poi_highlight", "poi", 70.0, 70.0),
        ];
        let out = filter_segments(&raw, &prefs, 330.0);
        assert!(out.ssai_suspected);
        let ids: Vec<&str> = out.segments.iter().map(|s| s.uuid.as_str()).collect();
        // sponsor is AutoSkip by default -> dropped; intro is ManualPrompt -> kept.
        assert_eq!(ids, vec!["u-intro-001", "u-poi-00001"]);
        // Within tolerance or unknown actual duration: nothing dropped.
        assert_eq!(filter_segments(&raw, &prefs, 301.5).segments.len(), 3);
        assert_eq!(filter_segments(&raw, &prefs, 0.0).segments.len(), 3);
    }

    #[test]
    fn validates_submissions() {
        let mut req = SponsorSubmitRequest {
            video_id: VID.into(),
            start_secs: 10.0,
            end_secs: 20.0,
            category: "sponsor".into(),
            action_type: "skip".into(),
            video_duration: 300.0,
        };
        assert!(validate_submission(&req).is_ok());
        req.end_secs = 400.0;
        assert!(validate_submission(&req).is_err());
        req.end_secs = 10.5;
        assert!(validate_submission(&req).is_err());
        req.category = "poi_highlight".into();
        assert!(validate_submission(&req).is_err());
        req.action_type = "poi".into();
        req.end_secs = 10.0;
        assert!(validate_submission(&req).is_ok());
        req.category = "bogus".into();
        assert!(validate_submission(&req).is_err());
    }

    #[test]
    fn prefix_cache_evicts_least_recently_used() {
        let client = SponsorBlockClient::new(reqwest::Client::new(), "http://127.0.0.1:9");
        for i in 0..SPONSORBLOCK_PREFIX_CACHE_MAX {
            client.cache_put(format!("{i:04x}"), HashMap::new());
        }
        {
            let mut guard = client.cache.lock().unwrap();
            let past = Instant::now() - Duration::from_secs(5);
            guard.get_mut("0000").unwrap().last_used = past;
            guard.get_mut("0001").unwrap().last_used = past + Duration::from_millis(1);
        }
        // Touch the first entry so it is no longer the LRU victim.
        assert!(client.cache_get("0000", VID).is_some());
        client.cache_put("ffff".into(), HashMap::new());
        assert_eq!(client.cached_prefixes(), SPONSORBLOCK_PREFIX_CACHE_MAX);
        assert!(client.cache_get("0000", VID).is_some());
        assert!(client.cache_get("0001", VID).is_none());
    }

    #[tokio::test]
    async fn lookup_caches_prefix_and_vote_invalidates() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_route = Arc::clone(&hits);
        let expected_prefix = video_hash_prefix(VID);
        let app = Router::new()
            .route(
                "/api/skipSegments/{prefix}",
                get(move |Path(prefix): Path<String>| {
                    let hits = Arc::clone(&hits_route);
                    let expected = expected_prefix.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        assert_eq!(prefix, expected);
                        Json(json!([
                            {
                                "videoID": VID,
                                "hash": "x",
                                "segments": [
                                    {"segment": [12.0, 30.0], "UUID": "seg-uuid-0001",
                                     "category": "sponsor", "actionType": "skip",
                                     "videoDuration": 212.0, "locked": 1, "votes": 3},
                                    {"segment": [40.0], "UUID": "broken-0001",
                                     "category": "sponsor", "actionType": "skip"}
                                ]
                            },
                            {"videoID": "otherVideo1", "segments": []}
                        ]))
                    }
                }),
            )
            .route(
                "/api/voteOnSponsorTime",
                post(|Json(body): Json<serde_json::Value>| async move {
                    assert_eq!(body["UUID"], "seg-uuid-0001");
                    assert_eq!(body["type"], 1);
                    "OK"
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = SponsorBlockClient::new(reqwest::Client::new(), &format!("http://{addr}/"));
        let prefs = TubeSponsorBlockPrefs::default();
        let first = client.lookup(VID, &prefs, 212.5).await;
        assert_eq!(first.segments.len(), 1);
        assert!(first.segments[0].locked);
        let second = client.lookup(VID, &prefs, 212.5).await;
        assert_eq!(second, first);
        assert_eq!(
            hits.load(Ordering::SeqCst),
            1,
            "second lookup served from cache"
        );

        client
            .vote_segment("seg-uuid-0001", 1, "abc123")
            .await
            .unwrap();
        assert_eq!(client.cached_prefixes(), 0, "vote invalidates the bucket");
        client.lookup(VID, &prefs, 212.5).await;
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        assert!(client
            .vote_segment("seg-uuid-0001", 5, "abc123")
            .await
            .is_err());

        // Unreachable upstream fails open.
        let dead = SponsorBlockClient::new(reqwest::Client::new(), "http://127.0.0.1:9");
        assert!(dead.lookup(VID, &prefs, 0.0).await.segments.is_empty());
    }
}
