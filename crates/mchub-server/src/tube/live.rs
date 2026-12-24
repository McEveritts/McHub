//! Broadcasts as DASH, with one upstream poll per broadcast however many people watch.
//!
//! `GET /live/{sealed}/manifest.mpd` lists the segments of a broadcast, `GET
//! /live/{sealed}/{representation}/{sequence}` serves one. The sealed token names the viewer and
//! the broadcast; everything about YouTube stays in [`broadcast::Broadcast`].

mod broadcast;
mod origin;
#[cfg(test)]
mod tests;

use super::media_cache::MediaFetchError;
use super::now_unix;
use super::proxy::{
    map_yt_error, open_json, reextract_response, retry_later_response, seal_json, wait_shutdown,
};
use super::service::TubeAuthUser;
use crate::error::ApiError;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use broadcast::{delay_ms, Broadcast, CAPTION_MIME};
use chrono::SecondsFormat;
use futures::StreamExt;
use mchub_models::TubeLiveInfo;
use mchub_youtube::{ExtractedWatch, Lane};
use origin::{Representation, Source, YouTubeOrigin};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;
use tokio::sync::Semaphore;
use tower_http::compression::CompressionLayer;
use tower_http::CompressionLevel;

const ROUTE_PREFIX: &str = "/api/hub/tube/live";
const TOKEN_KIND: &str = "live";
/// People leave a broadcast running all day; its URLs are renewed underneath.
const TOKEN_TTL_SECS: i64 = 24 * 3600;
/// Broadcasts remembered at once. Each one being watched costs one small request per segment.
const MAX_BROADCASTS: usize = 64;
/// A broadcast nobody has asked about for this long is forgotten.
const FORGET_AFTER: Duration = Duration::from_secs(30 * 60);
/// A segment never changes, and nobody rewinds further than a few hours.
const SEGMENT_CACHE: &str = "private, max-age=14400, immutable";
/// Rewind window announced before the broadcast has been looked at.
const USUAL_WINDOW_SECS: f64 = 3600.0;
/// Segments fetched at once, over all broadcasts, before a player asks for them.
const MAX_WARMING: usize = 12;

/// Every broadcast somebody is watching.
pub struct LiveHub {
    broadcasts: Mutex<HashMap<String, Arc<Broadcast>>>,
    warming: Arc<Semaphore>,
}

impl Default for LiveHub {
    fn default() -> Self {
        Self {
            broadcasts: Mutex::default(),
            warming: Arc::new(Semaphore::new(MAX_WARMING)),
        }
    }
}

impl LiveHub {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, Arc<Broadcast>>> {
        self.broadcasts.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, video_id: &str) -> Option<Arc<Broadcast>> {
        self.lock().get(video_id).cloned()
    }

    /// The shared view of a broadcast. `source` is a fresh extraction: it starts the view or
    /// updates its URLs. A new run of the broadcast replaces the old view.
    fn open(
        &self,
        video_id: &str,
        source: Source,
        create: impl FnOnce(Source) -> Arc<Broadcast>,
    ) -> Arc<Broadcast> {
        let mut broadcasts = self.lock();
        if let Some(found) = broadcasts.get(video_id) {
            if found.run == source.run {
                let found = Arc::clone(found);
                drop(broadcasts);
                found.offer(source);
                return found;
            }
        }
        let mut dropped = Vec::new();
        broadcasts.retain(|_, b| {
            let keep = b.idle_for() < FORGET_AFTER;
            if !keep {
                dropped.push(Arc::clone(b));
            }
            keep
        });
        if broadcasts.len() >= MAX_BROADCASTS {
            let longest_idle = broadcasts
                .iter()
                .max_by_key(|(_, b)| b.idle_for())
                .map(|(id, _)| id.clone());
            dropped.extend(longest_idle.and_then(|id| broadcasts.remove(&id)));
        }
        let created = create(source);
        dropped.extend(broadcasts.insert(video_id.to_string(), Arc::clone(&created)));
        drop(broadcasts);
        for broadcast in dropped {
            broadcast.stop();
        }
        created
    }
}

/// Names one viewer and one broadcast.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct SealedLive {
    k: String,
    uid: String,
    vid: String,
    /// See [`Source::run`].
    run: String,
    /// The viewer opened a finished broadcast.
    #[serde(default)]
    rec: bool,
    iat: i64,
    exp: i64,
}

/// Routes below `/api/hub/tube`.
pub fn router() -> Router<Arc<AppState>> {
    let manifest = get(manifest_handler).layer(
        CompressionLayer::new()
            .gzip(true)
            .br(true)
            .quality(CompressionLevel::Fastest),
    );
    Router::new()
        .route("/live/{sealed}/manifest.mpd", manifest)
        .route(
            "/live/{sealed}/{representation}/{sequence}",
            get(segment_handler),
        )
}

/// The shared view behind an extraction (`None`: not a broadcast, or only HLS can play it).
fn broadcast_of(state: &AppState, watch: &ExtractedWatch) -> Option<Arc<Broadcast>> {
    let engine = &state.tube.engine;
    if watch.selection.supports_dash() {
        return None;
    }
    let source = Source::new(
        &watch.player,
        &watch.client_profile,
        engine.config().max_height,
    )?;
    let video_id = watch.video_id();
    Some(state.tube.live.open(video_id, source, |source| {
        let origin = Arc::new(YouTubeOrigin(engine.clone()));
        Broadcast::new(video_id, source, origin, state.tube.media.clone())
    }))
}

/// Same-origin manifest URL for a broadcast (`None`: not a broadcast, or only HLS can play it).
pub fn manifest_url(state: &AppState, user_id: &str, watch: &ExtractedWatch) -> Option<String> {
    let broadcast = broadcast_of(state, watch)?;
    let now = now_unix();
    let sealed = seal_json(
        &state.crypto,
        &SealedLive {
            k: TOKEN_KIND.to_string(),
            uid: user_id.to_string(),
            vid: broadcast.video_id.clone(),
            run: broadcast.run.clone(),
            rec: !broadcast.source().facts.on_air,
            iat: now,
            exp: now + TOKEN_TTL_SECS,
        },
    )?;
    Some(format!("{ROUTE_PREFIX}/{sealed}/manifest.mpd"))
}

pub fn live_info(state: &AppState, watch: &ExtractedWatch) -> Option<TubeLiveInfo> {
    let facts = watch
        .player
        .live
        .as_ref()
        .filter(|_| !watch.selection.supports_dash())?;
    let secs = |ms: u64| ms as f64 / 1000.0;
    let known = state
        .tube
        .live
        .get(watch.video_id())
        .and_then(|b| b.outlook());
    let segment_ms = known.map_or((facts.segment_secs * 1000.0) as u64, |k| k.segment_ms);
    let on_air = facts.on_air && !known.is_some_and(|k| k.ended);
    Some(TubeLiveInfo {
        on_air,
        dvr: facts.dvr,
        window_secs: match known {
            Some(known) => secs(known.window_ms),
            None if facts.dvr => USUAL_WINDOW_SECS,
            None => secs(6 * segment_ms),
        },
        segment_secs: secs(segment_ms),
        latency_secs: if on_air {
            secs(delay_ms(segment_ms))
        } else {
            0.0
        },
        started_at: known
            .filter(|_| on_air)
            .map(|k| k.epoch.to_rfc3339_opts(SecondsFormat::Secs, true)),
    })
}

/// Starts fetching what a player opening this broadcast asks for first. Returns at once: `false`
/// when it cannot be played from here.
pub fn warm(state: &Arc<AppState>, watch: &ExtractedWatch) -> bool {
    let Some(broadcast) = broadcast_of(state, watch) else {
        return false;
    };
    let slots = Arc::clone(&state.tube.live.warming);
    tokio::spawn(async move { broadcast.warm(&slots).await });
    true
}

/// Looks at a broadcast that somebody may open in a moment, and returns when that is done:
/// `false` when it cannot be played from here.
pub async fn glance(state: &AppState, watch: &ExtractedWatch) -> bool {
    let Some(broadcast) = broadcast_of(state, watch) else {
        return false;
    };
    broadcast.glance().await;
    true
}

/// Checks a token and finds its broadcast, extracting it again when the server forgot it.
async fn authorize(
    state: &AppState,
    auth: &TubeAuthUser,
    sealed: &str,
) -> Result<(SealedLive, Arc<Broadcast>), Response> {
    let token = open_json::<SealedLive>(&state.crypto, sealed).filter(|t| t.k == TOKEN_KIND);
    let Some(token) = token else {
        return Err(ApiError::NotFound("Unknown stream".into()).into_response());
    };
    if token.uid != auth.user_id {
        return Err(
            ApiError::Forbidden("This stream belongs to another user".into()).into_response(),
        );
    }
    if now_unix() >= token.exp {
        return Err(reextract_response(
            "Stream token expired; re-extract the video",
        ));
    }
    let found = match state.tube.live.get(&token.vid) {
        Some(found) => Some(found),
        None => {
            let watch = state
                .tube
                .engine
                .extract_play(&token.vid, Lane::Playback)
                .await
                .map_err(|e| map_yt_error(e).into_response())?;
            broadcast_of(state, &watch)
        }
    };
    match found.filter(|b| b.run == token.run) {
        Some(broadcast) => Ok((token, broadcast)),
        None => Err(reextract_response(
            "The broadcast changed; re-extract the video",
        )),
    }
}

fn failure_response(err: MediaFetchError) -> Response {
    match err {
        MediaFetchError::Expired => reextract_response("Stream URL expired; re-extract the video"),
        MediaFetchError::RateLimited => {
            retry_later_response("YouTube is rate limiting media requests")
        }
        MediaFetchError::NotFound => ApiError::NotFound("No such segment".into()).into_response(),
        MediaFetchError::Upstream(msg) => ApiError::BadGateway(msg).into_response(),
    }
}

fn media_headers(content_type: &'static str, cache: &'static str) -> HeaderMap {
    HeaderMap::from_iter([
        (header::CONTENT_TYPE, HeaderValue::from_static(content_type)),
        (header::CACHE_CONTROL, HeaderValue::from_static(cache)),
        (
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ),
    ])
}

#[derive(Deserialize)]
struct ManifestQuery {
    /// See [`mchub_youtube::live::LiveManifest::from_ms`].
    from: Option<u64>,
}

/// `GET /live/{sealed}/manifest.mpd?from=`
async fn manifest_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    Path(sealed): Path<String>,
    Query(query): Query<ManifestQuery>,
) -> Response {
    let (token, broadcast) = match authorize(&state, &auth, &sealed).await {
        Ok(found) => found,
        Err(refusal) => return refusal,
    };
    match broadcast.manifest(token.iat, token.rec, query.from).await {
        Ok(xml) => (media_headers("application/dash+xml", "no-store"), xml).into_response(),
        Err(err) => failure_response(err),
    }
}

/// `GET /live/{sealed}/{representation}/{sequence}`
async fn segment_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    method: Method,
    Path((sealed, representation, sequence)): Path<(String, String, u64)>,
) -> Response {
    let (_, broadcast) = match authorize(&state, &auth, &sealed).await {
        Ok(found) => found,
        Err(refusal) => return refusal,
    };
    // Our own type, never the one upstream sent.
    let content_type = match broadcast.source().representation(&representation) {
        Some(Representation::Caption(_)) => CAPTION_MIME,
        Some(Representation::Media(format)) => match format.mime_type.as_str() {
            "video/mp4" => "video/mp4",
            "video/webm" => "video/webm",
            "audio/mp4" => "audio/mp4",
            "audio/webm" => "audio/webm",
            _ => return failure_response(MediaFetchError::NotFound),
        },
        None => return failure_response(MediaFetchError::NotFound),
    };
    let mut headers = media_headers(content_type, SEGMENT_CACHE);
    if method == Method::HEAD {
        return (StatusCode::OK, headers).into_response();
    }
    let mut shutdown = state.tube.shutdown_rx();
    if *shutdown.borrow_and_update() {
        return retry_later_response("Server is shutting down");
    }
    let permit = match state
        .tube
        .stream_guard
        .acquire(&auth.user_id, auth.session_key())
        .await
    {
        Ok(permit) => permit,
        Err(busy) => return busy.into_response(),
    };
    let body = match broadcast.segment(&representation, sequence).await {
        Ok(body) => body,
        // A player gives up on a broadcast whose captions fail; silence is better.
        Err(err) if content_type == CAPTION_MIME && err != MediaFetchError::Expired => {
            headers = media_headers(CAPTION_MIME, "no-store");
            return (headers, "WEBVTT\n\n").into_response();
        }
        Err(err) => return failure_response(err),
    };
    if let Some(len) = body.len() {
        headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    }
    let chunks = body
        .read(0, None)
        .map(move |chunk| {
            let _held = &permit;
            chunk.map_err(std::io::Error::other)
        })
        .take_until(async move { wait_shutdown(&mut shutdown).await });
    (headers, Body::from_stream(chunks)).into_response()
}
