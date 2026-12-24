//! Same-origin media, caption, HLS and image proxies for `/api/hub/tube/*`.
//!
//! Stream URLs never reach the browser: every playable format is referenced through a sealed
//! (AES-GCM, base64url) *format identity* token `{uid, vid, itag, xh, cl, mime, len, exp}` and
//! re-resolved server-side on each range request (re-minting expired googlevideo URLs).

use super::demo;
use super::media_cache::{Intent, MediaFetchError, Upstream};
use super::ranges::MediaFile;
use super::relay::{Relay, Wanted};
use super::service::{blocking, TubeAuthUser, TubeStreamBusy, TubeStreamPermit};
use super::{
    decode_remote_img_ref, now_unix, verify_img_sig, IMG_KIND_DEMO_AVATAR, IMG_KIND_DEMO_BANNER,
    IMG_KIND_REMOTE, IMG_KIND_VIDEO,
};
use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;
use mchub_models::is_valid_yt_video_id;
use mchub_youtube::{
    classify_media_status, rewrite_hls_playlist, validate_hls_manifest_url, validate_yt_image_url,
    Lane, MediaFormat, MediaStatus, YouTubeError,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::watch;

/// Route prefix of the sealed format stream proxy.
pub const STREAM_ROUTE_PREFIX: &str = "/api/hub/tube/s";
/// Route prefix of the sealed HLS proxy.
pub const HLS_ROUTE_PREFIX: &str = "/api/hub/tube/hls";
/// Route prefix of the caption proxy.
pub const CAPTIONS_ROUTE_PREFIX: &str = "/api/hub/tube/captions";
/// Lifetime of a sealed format token (URLs inside are re-minted on demand).
pub const SEALED_FORMAT_TTL_SECS: i64 = 12 * 3_600;
/// Lifetime of a sealed HLS token (live playlists are short-lived upstream anyway).
pub const SEALED_HLS_TTL_SECS: i64 = 6 * 3_600;
/// Container types a sealed format may be served as (never sniffed from upstream).
pub const STREAM_MIME_ALLOWLIST: [&str; 4] = ["video/mp4", "video/webm", "audio/mp4", "audio/webm"];
/// Remote image types the image proxy relays (SVG is never accepted from upstream).
pub const IMG_MIME_ALLOWLIST: [&str; 4] = ["image/jpeg", "image/webp", "image/png", "image/avif"];
/// Largest proxied remote image.
pub const MAX_PROXIED_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SEALED_CHARS: usize = 8 * 1024;
const IMAGE_FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const SEGMENT_MIME_ALLOWLIST: [&str; 5] = [
    "video/mp2t",
    "video/mp4",
    "audio/mp4",
    "audio/aac",
    "audio/mpeg",
];
const SVG_CSP: &str = "default-src 'none'; style-src 'unsafe-inline'; sandbox";
const IMMUTABLE_IMG_CACHE: &str = "public, max-age=604800, immutable";
const FORMAT_TOKEN_KIND: &str = "fmt";
const HLS_TOKEN_KIND: &str = "hls";

// =============================================================================================
// Sealed tokens
// =============================================================================================

/// Sealed format identity. Deliberately excludes the upstream URL: it is looked up (or
/// re-minted) server-side from `(vid, cl, itag, xh)` on every request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedFormat {
    pub k: String,
    pub uid: String,
    pub vid: String,
    pub itag: u32,
    pub xh: String,
    pub cl: String,
    pub mime: String,
    pub len: u64,
    pub exp: i64,
}

/// Sealed HLS playlist / segment reference (live streams).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SealedHls {
    pub k: String,
    pub uid: String,
    pub url: String,
    #[serde(default)]
    pub cl: Option<String>,
    pub is_playlist: bool,
    pub exp: i64,
}

pub(super) fn seal_json<T: Serialize>(crypto: &Crypto, value: &T) -> Option<String> {
    let json = serde_json::to_string(value).ok()?;
    let blob = crypto.encrypt_str(&json).ok()?;
    Some(URL_SAFE_NO_PAD.encode(blob))
}

pub(super) fn open_json<T: DeserializeOwned>(crypto: &Crypto, sealed: &str) -> Option<T> {
    if sealed.is_empty() || sealed.len() > MAX_SEALED_CHARS {
        return None;
    }
    let blob = URL_SAFE_NO_PAD.decode(sealed.as_bytes()).ok()?;
    let json = crypto.decrypt_str(&blob).ok()?;
    serde_json::from_str(&json).ok()
}

/// Seals a format for `user_id` (`None` when its container type is not allowlisted or its
/// byte length is unknown).
pub fn seal_format(
    crypto: &Crypto,
    user_id: &str,
    video_id: &str,
    client: &str,
    format: &MediaFormat,
) -> Option<String> {
    let mime = format.mime_type.trim().to_ascii_lowercase();
    if !STREAM_MIME_ALLOWLIST.contains(&mime.as_str()) {
        return None;
    }
    let len = format.effective_content_length().filter(|l| *l > 0)?;
    seal_json(
        crypto,
        &SealedFormat {
            k: FORMAT_TOKEN_KIND.to_string(),
            uid: user_id.to_string(),
            vid: video_id.to_string(),
            itag: format.itag,
            xh: format.xtags_hash(),
            cl: client.to_string(),
            mime,
            len,
            exp: now_unix() + SEALED_FORMAT_TTL_SECS,
        },
    )
}

/// `/api/hub/tube/s/{sealed}` for a format.
pub fn format_stream_url(
    crypto: &Crypto,
    user_id: &str,
    video_id: &str,
    client: &str,
    format: &MediaFormat,
) -> Option<String> {
    seal_format(crypto, user_id, video_id, client, format)
        .map(|sealed| format!("{STREAM_ROUTE_PREFIX}/{sealed}"))
}

pub fn open_format(crypto: &Crypto, sealed: &str) -> Option<SealedFormat> {
    open_json::<SealedFormat>(crypto, sealed).filter(|t| t.k == FORMAT_TOKEN_KIND)
}

/// `/api/hub/tube/hls/{sealed}` for an upstream HLS playlist or segment URL.
pub fn hls_proxy_url(
    crypto: &Crypto,
    user_id: &str,
    upstream_url: &str,
    client: Option<&str>,
    is_playlist: bool,
) -> Option<String> {
    let url = validate_hls_manifest_url(upstream_url).ok()?;
    seal_json(
        crypto,
        &SealedHls {
            k: HLS_TOKEN_KIND.to_string(),
            uid: user_id.to_string(),
            url: url.to_string(),
            cl: client.map(str::to_string),
            is_playlist,
            exp: now_unix() + SEALED_HLS_TTL_SECS,
        },
    )
    .map(|sealed| format!("{HLS_ROUTE_PREFIX}/{sealed}"))
}

pub fn open_hls(crypto: &Crypto, sealed: &str) -> Option<SealedHls> {
    open_json::<SealedHls>(crypto, sealed).filter(|t| t.k == HLS_TOKEN_KIND)
}

/// `/api/hub/tube/captions/{video_id}/{lang}[?auto=1]`.
pub fn caption_proxy_url(video_id: &str, lang: &str, is_auto: bool) -> String {
    let mut url = format!(
        "{CAPTIONS_ROUTE_PREFIX}/{video_id}/{}",
        urlencoding::encode(lang.trim())
    );
    if is_auto {
        url.push_str("?auto=1");
    }
    url
}

// =============================================================================================
// Errors
// =============================================================================================

/// Maps engine failures onto API errors (`http_status_hint`).
pub fn map_yt_error(err: YouTubeError) -> ApiError {
    let msg = err.to_string();
    match err.http_status_hint() {
        400 => ApiError::BadRequest(msg),
        404 => ApiError::NotFound(msg),
        451 => ApiError::with_code(
            StatusCode::UNAVAILABLE_FOR_LEGAL_REASONS,
            if err.is_live_offline() {
                "tube_live_offline"
            } else {
                "tube_not_playable"
            },
            msg,
        ),
        503 => ApiError::ServiceUnavailable(msg),
        _ => ApiError::BadGateway(msg),
    }
}

/// `410 Gone` + `X-Tube-Reextract: 1`: the client must re-fetch the watch bundle.
pub fn reextract_response(message: &str) -> Response {
    let mut resp = ApiError::with_code(StatusCode::GONE, "tube_reextract", message.to_string())
        .into_response();
    resp.headers_mut().insert(
        header::HeaderName::from_static("x-tube-reextract"),
        HeaderValue::from_static("1"),
    );
    resp
}

pub(super) fn retry_later_response(message: &str) -> Response {
    let mut resp = ApiError::ServiceUnavailable(message.to_string()).into_response();
    resp.headers_mut()
        .insert(header::RETRY_AFTER, HeaderValue::from_static("2"));
    resp
}

fn range_not_satisfiable(len: u64) -> Response {
    let mut resp = StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    if let Ok(v) = HeaderValue::from_str(&format!("bytes */{len}")) {
        resp.headers_mut().insert(header::CONTENT_RANGE, v);
    }
    resp
}

fn header_str(value: &str) -> HeaderValue {
    HeaderValue::from_str(value)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

// =============================================================================================
// Range parsing
// =============================================================================================

/// Resolved byte range for a response.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RangeSpec {
    /// No (or an ignorable) `Range` header: the whole entity with `200`.
    Full,
    /// Inclusive byte range served with `206`.
    Partial { start: u64, end: u64 },
}

/// The requested range cannot be satisfied (`416`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeUnsatisfiable;

/// Parses a single-range `Range` header (`bytes=a-b`, `bytes=a-`, `bytes=-N`) against `len`.
/// The end is clamped to `len - 1`; an open-ended `a-` is capped to `open_cap` bytes. Malformed
/// headers are ignored (RFC 9110); multi-range or out-of-bounds requests are unsatisfiable.
pub fn resolve_range(
    header_value: Option<&str>,
    len: u64,
    open_cap: Option<u64>,
) -> Result<RangeSpec, RangeUnsatisfiable> {
    let Some(raw) = header_value.map(str::trim) else {
        return Ok(RangeSpec::Full);
    };
    let Some(spec) = raw
        .get(..6)
        .filter(|p| p.eq_ignore_ascii_case("bytes="))
        .map(|_| raw[6..].trim())
    else {
        return Ok(RangeSpec::Full);
    };
    if spec.contains(',') {
        return Err(RangeUnsatisfiable);
    }
    let Some((first, last)) = spec.split_once('-') else {
        return Ok(RangeSpec::Full);
    };
    let (first, last) = (first.trim(), last.trim());
    if first.is_empty() {
        let Ok(suffix) = last.parse::<u64>() else {
            return Ok(RangeSpec::Full);
        };
        if suffix == 0 || len == 0 {
            return Err(RangeUnsatisfiable);
        }
        return Ok(RangeSpec::Partial {
            start: len.saturating_sub(suffix),
            end: len - 1,
        });
    }
    let Ok(start) = first.parse::<u64>() else {
        return Ok(RangeSpec::Full);
    };
    if start >= len {
        return Err(RangeUnsatisfiable);
    }
    let end = if last.is_empty() {
        let mut end = len - 1;
        if let Some(cap) = open_cap.filter(|c| *c > 0) {
            end = end.min(start.saturating_add(cap - 1));
        }
        end
    } else {
        let Ok(requested) = last.parse::<u64>() else {
            return Ok(RangeSpec::Full);
        };
        if requested < start {
            return Ok(RangeSpec::Full);
        }
        requested.min(len - 1)
    };
    Ok(RangeSpec::Partial { start, end })
}

fn range_header(headers: &HeaderMap) -> Option<&str> {
    headers.get(header::RANGE).and_then(|v| v.to_str().ok())
}

/// Status + `Content-Length` / `Content-Range` / `Accept-Ranges` for a ranged entity.
fn ranged_response_head(spec: RangeSpec, len: u64, content_type: &str) -> (StatusCode, HeaderMap) {
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, header_str(content_type));
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    let status = match spec {
        RangeSpec::Full => {
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
            StatusCode::OK
        }
        RangeSpec::Partial { start, end } => {
            headers.insert(header::CONTENT_LENGTH, HeaderValue::from(end - start + 1));
            headers.insert(
                header::CONTENT_RANGE,
                header_str(&format!("bytes {start}-{end}/{len}")),
            );
            StatusCode::PARTIAL_CONTENT
        }
    };
    (status, headers)
}

pub(super) async fn wait_shutdown(rx: &mut watch::Receiver<bool>) {
    if rx.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}

// =============================================================================================
// GET /s/{sealed}
// =============================================================================================

fn media_failure_response(err: MediaFetchError, len: u64) -> Response {
    match err {
        MediaFetchError::Expired => reextract_response("Stream URL expired; re-extract the video"),
        MediaFetchError::RateLimited => {
            retry_later_response("YouTube is rate limiting media requests")
        }
        MediaFetchError::NotFound => range_not_satisfiable(len),
        // The details are in the log: they name YouTube's servers.
        MediaFetchError::Upstream(_) => {
            ApiError::BadGateway("Upstream media request failed".into()).into_response()
        }
    }
}

/// Whether a `Range` header leaves the end to the server (`bytes=a-`).
fn is_open_ended(header_value: Option<&str>) -> bool {
    header_value.is_some_and(|raw| raw.trim_end().ends_with('-'))
}

/// `GET /api/hub/tube/s/{sealed}`: authenticated, ranged googlevideo relay.
pub async fn stream_format_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    method: Method,
    headers: HeaderMap,
    Path(sealed): Path<String>,
) -> Response {
    let Some(token) = open_format(&state.crypto, &sealed) else {
        return ApiError::NotFound("Unknown stream".into()).into_response();
    };
    if token.uid != auth.user_id {
        return ApiError::Forbidden("This stream belongs to another user".into()).into_response();
    }
    if now_unix() >= token.exp {
        return reextract_response("Stream token expired; re-extract the video");
    }
    if !STREAM_MIME_ALLOWLIST.contains(&token.mime.as_str()) || token.len == 0 {
        return ApiError::NotFound("Unknown stream".into()).into_response();
    }
    let file = MediaFile {
        video_id: token.vid,
        client: token.cl,
        itag: token.itag,
        xtags_hash: token.xh,
        len: token.len,
        is_video: token.mime.starts_with("video/"),
    };
    let tube = &state.tube;
    let slot = tube.stream_guard.acquire(&auth.user_id, auth.session_key());
    serve_file(
        &tube.relay,
        &file,
        &token.mime,
        auth.session_key(),
        method,
        range_header(&headers),
        tube.shutdown_rx(),
        slot,
    )
    .await
}

/// Answers an authorised request for (a range of) `file`. `slot` is waited for only when there
/// are bytes to send, and held until they are sent.
#[allow(clippy::too_many_arguments)]
async fn serve_file(
    relay: &Relay,
    file: &MediaFile,
    mime: &str,
    session: &str,
    method: Method,
    range: Option<&str>,
    mut shutdown: watch::Receiver<bool>,
    slot: impl Future<Output = Result<TubeStreamPermit, TubeStreamBusy>>,
) -> Response {
    let mut open_ended = is_open_ended(range);
    let mut spec = match resolve_range(range, file.len, Some(relay.chunk_bytes())) {
        Ok(spec) => spec,
        Err(RangeUnsatisfiable) => return range_not_satisfiable(file.len),
    };
    if let (RangeSpec::Partial { start, .. }, true) = (spec, open_ended) {
        // Players leave out the end of the last segment. It is served whole, like the others.
        if let Some(end) = relay
            .segment_end(file, start)
            .filter(|end| end + 1 == file.len)
        {
            spec = RangeSpec::Partial { start, end };
            open_ended = false;
        }
    }
    let (status, mut out_headers) = ranged_response_head(spec, file.len, mime);
    out_headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
    if method == Method::HEAD {
        return (status, out_headers).into_response();
    }
    if *shutdown.borrow_and_update() {
        return retry_later_response("Server is shutting down");
    }
    let permit = match slot.await {
        Ok(permit) => permit,
        Err(busy) => return busy.into_response(),
    };
    let wanted = match spec {
        RangeSpec::Full => Wanted {
            start: 0,
            end: file.len - 1,
            open_ended: true,
        },
        RangeSpec::Partial { start, end } => Wanted {
            start,
            end,
            open_ended,
        },
    };
    let body = match relay.open(session, file, wanted).await {
        Ok(body) => body,
        Err(err) => return media_failure_response(err, file.len),
    };
    let relayed = PassthroughRelay {
        body: body.boxed(),
        shutdown,
        _permit: permit,
    };
    let body = Body::from_stream(futures::stream::try_unfold(relayed, relay_passthrough_next));
    (status, out_headers, body).into_response()
}

// =============================================================================================
// GET /hls/{sealed}
// =============================================================================================

fn looks_like_hls_playlist(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    let path = parsed.path();
    parsed.host_str() == Some("manifest.googlevideo.com")
        || path.ends_with(".m3u8")
        || path.contains("/hls_playlist/")
        || path.contains("/hls_variant/")
}

struct PassthroughRelay<E> {
    body: BoxStream<'static, Result<Bytes, E>>,
    shutdown: watch::Receiver<bool>,
    _permit: TubeStreamPermit,
}

async fn relay_passthrough_next<E>(
    mut r: PassthroughRelay<E>,
) -> Result<Option<(Bytes, PassthroughRelay<E>)>, std::io::Error>
where
    E: std::error::Error + Send + Sync + 'static,
{
    let next = tokio::select! {
        biased;
        _ = wait_shutdown(&mut r.shutdown) => {
            return Err(std::io::Error::other("server shutting down"));
        }
        item = r.body.next() => item,
    };
    match next {
        Some(Ok(bytes)) => Ok(Some((bytes, r))),
        Some(Err(err)) => Err(std::io::Error::other(err)),
        None => Ok(None),
    }
}

/// `GET /api/hub/tube/hls/{sealed}`: rewritten HLS playlists and relayed live segments.
pub async fn hls_handler(
    State(state): State<Arc<AppState>>,
    auth: TubeAuthUser,
    Path(sealed): Path<String>,
) -> Response {
    let Some(token) = open_hls(&state.crypto, &sealed) else {
        return ApiError::NotFound("Unknown stream".into()).into_response();
    };
    if token.uid != auth.user_id {
        return ApiError::Forbidden("This stream belongs to another user".into()).into_response();
    }
    if now_unix() >= token.exp {
        return reextract_response("Stream token expired; re-extract the video");
    }
    let engine = &state.tube.engine;
    if token.is_playlist {
        let (body, final_url) = match engine
            .fetch_hls_playlist(&token.url, token.cl.as_deref())
            .await
        {
            Ok(found) => found,
            Err(YouTubeError::NotFound(_)) => {
                return reextract_response("Live playlist expired; re-extract the video")
            }
            Err(err) => return map_yt_error(err).into_response(),
        };
        let crypto = &state.crypto;
        let uid = auth.user_id.as_str();
        let client = token.cl.as_deref();
        let rewritten = rewrite_hls_playlist(&body, &final_url, |absolute| {
            validate_hls_manifest_url(absolute).ok()?;
            hls_proxy_url(
                crypto,
                uid,
                absolute,
                client,
                looks_like_hls_playlist(absolute),
            )
        });
        let mut resp = (StatusCode::OK, rewritten).into_response();
        let h = resp.headers_mut();
        h.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/vnd.apple.mpegurl"),
        );
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
        h.insert(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        );
        return resp;
    }

    let Ok(url) = validate_hls_manifest_url(&token.url) else {
        return ApiError::NotFound("Unknown stream".into()).into_response();
    };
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
    let mut req = engine.media_http().get(url).header("Accept", "*/*");
    if let Some(profile) = token.cl.as_deref().and_then(|c| engine.client_profile(c)) {
        for (k, v) in profile.media_headers() {
            req = req.header(k, v);
        }
    }
    let resp = match req.send().await {
        Ok(resp) => resp,
        Err(err) => {
            return ApiError::BadGateway(format!("Upstream segment request failed: {err}"))
                .into_response()
        }
    };
    let status = resp.status().as_u16();
    match classify_media_status(status) {
        MediaStatus::Ok => {}
        MediaStatus::Expired => return reextract_response("Live segment expired"),
        MediaStatus::RateLimited => {
            return retry_later_response("YouTube is rate limiting media requests")
        }
        _ => {
            return ApiError::BadGateway(format!("Upstream segment request failed (HTTP {status})"))
                .into_response()
        }
    }
    let upstream_type = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase())
        .filter(|v| SEGMENT_MIME_ALLOWLIST.contains(&v.as_str()))
        .unwrap_or_else(|| "video/mp2t".to_string());
    let content_length = resp.content_length();
    let relay = PassthroughRelay {
        body: resp.bytes_stream().boxed(),
        shutdown,
        _permit: permit,
    };
    let mut out = Response::new(Body::from_stream(futures::stream::try_unfold(
        relay,
        relay_passthrough_next,
    )));
    let h = out.headers_mut();
    h.insert(header::CONTENT_TYPE, header_str(&upstream_type));
    if let Some(len) = content_length {
        h.insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    }
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private"));
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    out
}

// =============================================================================================
// GET /captions/{video_id}/{lang}
// =============================================================================================

#[derive(Debug, Default, Deserialize)]
pub struct CaptionQuery {
    #[serde(default)]
    pub auto: Option<String>,
}

fn vtt_response(body: Bytes) -> Response {
    let mut resp = (StatusCode::OK, body).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/vtt; charset=utf-8"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

/// `GET /api/hub/tube/captions/{video_id}/{lang}[?auto=1]`: normalized WebVTT.
pub async fn captions_handler(
    State(state): State<Arc<AppState>>,
    _auth: TubeAuthUser,
    Path((video_id, lang)): Path<(String, String)>,
    Query(query): Query<CaptionQuery>,
) -> ApiResult<Response> {
    if !is_valid_yt_video_id(&video_id) {
        return Err(ApiError::BadRequest("Invalid YouTube video id".into()));
    }
    let lang = lang.trim().to_string();
    if lang.is_empty() || lang.len() > 32 {
        return Err(ApiError::BadRequest("Invalid caption language".into()));
    }
    let want_auto = query
        .auto
        .as_deref()
        .is_some_and(|v| matches!(v, "1" | "true" | "yes"));
    if state.config.demo_mode {
        if let Some(asset) = demo::demo_media_asset(&video_id, Some(demo::DEMO_CAPTIONS_ASSET)) {
            return Ok(vtt_response(Bytes::from_static(asset.bytes)));
        }
    }
    let engine = &state.tube.engine;
    let watch = engine
        .extract_play(&video_id, Lane::Playback)
        .await
        .map_err(map_yt_error)?;
    let tracks = &watch.player.captions;
    let track = tracks
        .iter()
        .find(|t| t.lang.eq_ignore_ascii_case(&lang) && t.is_auto == want_auto)
        .or_else(|| tracks.iter().find(|t| t.lang.eq_ignore_ascii_case(&lang)))
        .ok_or_else(|| ApiError::NotFound("Caption track not found".into()))?;
    // Kept as converted: subtitles are switched on and off, and shared between viewers.
    let key = format!("vtt:{video_id}:{}:{}", track.lang, track.is_auto);
    let (engine, url) = (engine.clone(), track.vtt_url.clone());
    let fetch = move || async move {
        let vtt = engine
            .fetch_caption_vtt(&url)
            .await
            .map_err(caption_error)?;
        Ok(Upstream {
            len: Some(vtt.len() as u64),
            content_type: None,
            body: futures::stream::iter([Ok(Bytes::from(vtt))]).boxed(),
        })
    };
    let vtt = async {
        let body = state.tube.media.open(&key, Intent::Play, fetch).await?;
        body.bytes().await
    };
    vtt.await.map(vtt_response).map_err(|err| match err {
        MediaFetchError::NotFound => ApiError::NotFound("Captions are not available".into()),
        MediaFetchError::RateLimited => {
            ApiError::ServiceUnavailable("YouTube is rate limiting caption requests".into())
        }
        err => ApiError::BadGateway(format!("Captions could not be loaded: {err}")),
    })
}

fn caption_error(err: YouTubeError) -> MediaFetchError {
    match err {
        YouTubeError::NotFound(_) => MediaFetchError::NotFound,
        err if err.is_bot_or_rate_limit() => MediaFetchError::RateLimited,
        err => MediaFetchError::Upstream(err.to_string()),
    }
}

// =============================================================================================
// GET /img/{kind}/{id}?sig=...
// =============================================================================================

#[derive(Debug, Default, Deserialize)]
pub struct ImageQuery {
    #[serde(default)]
    pub sig: Option<String>,
    #[serde(default)]
    pub q: Option<String>,
}

/// Magic-byte sniffing for the remote image allowlist.
pub fn sniff_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else if bytes.len() >= 12
        && &bytes[4..8] == b"ftyp"
        && matches!(&bytes[8..12], b"avif" | b"avis")
    {
        Some("image/avif")
    } else {
        None
    }
}

fn image_response(bytes: Bytes, content_type: &'static str) -> Response {
    let mut resp = (StatusCode::OK, bytes).into_response();
    let h = resp.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(IMMUTABLE_IMG_CACHE),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp
}

fn svg_response(svg: String) -> Response {
    let mut resp = (StatusCode::OK, svg).into_response();
    let h = resp.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml"),
    );
    h.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(IMMUTABLE_IMG_CACHE),
    );
    h.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(SVG_CSP),
    );
    resp
}

async fn fetch_remote_image(
    state: &AppState,
    upstream: &str,
) -> Result<(Bytes, &'static str), u16> {
    let resp = state
        .tube
        .engine
        .media_http()
        .get(upstream)
        .header("Accept", "image/avif,image/webp,image/png,image/jpeg")
        .timeout(IMAGE_FETCH_TIMEOUT)
        .send()
        .await
        .map_err(|_| 502u16)?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Err(404);
    }
    if !status.is_success() {
        return Err(502);
    }
    let declared = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .map(|v| v.trim().to_ascii_lowercase())
        .unwrap_or_default();
    if !IMG_MIME_ALLOWLIST.contains(&declared.as_str()) {
        return Err(502);
    }
    if resp
        .content_length()
        .is_some_and(|len| len > MAX_PROXIED_IMAGE_BYTES as u64)
    {
        return Err(502);
    }
    let mut buf = Vec::new();
    let mut body = resp.bytes_stream();
    while let Some(item) = body.next().await {
        let chunk = item.map_err(|_| 502u16)?;
        if buf.len() + chunk.len() > MAX_PROXIED_IMAGE_BYTES {
            return Err(502);
        }
        buf.extend_from_slice(&chunk);
    }
    let sniffed = sniff_image_mime(&buf).ok_or(502u16)?;
    Ok((Bytes::from(buf), sniffed))
}

async fn cached_or_fetch_image(
    state: &AppState,
    cache_key: &str,
    upstream: &str,
) -> Result<Response, u16> {
    if let Some(bytes) = state.tube.thumbs.get(cache_key).await {
        if let Some(mime) = sniff_image_mime(&bytes) {
            return Ok(image_response(bytes, mime));
        }
    }
    let (bytes, mime) = fetch_remote_image(state, upstream).await?;
    if let Err(err) = state.tube.thumbs.put(cache_key, bytes.clone()).await {
        tracing::debug!(error = %err, "Failed to cache proxied image");
    }
    Ok(image_response(bytes, mime))
}

fn image_error(status: u16) -> Response {
    match status {
        404 => ApiError::NotFound("Image not found".into()).into_response(),
        _ => ApiError::BadGateway("Image unavailable".into()).into_response(),
    }
}

/// `GET /api/hub/tube/img/{kind}/{id}?sig=...[&q=mq|hq|maxres]`: cookie-free signed images.
pub async fn image_handler(
    State(state): State<Arc<AppState>>,
    Path((kind, id)): Path<(String, String)>,
    Query(query): Query<ImageQuery>,
) -> Response {
    let sig = query.sig.as_deref().unwrap_or_default();
    if sig.is_empty() || !verify_img_sig(&state.crypto, &kind, &id, sig) {
        return ApiError::Forbidden("Invalid image signature".into()).into_response();
    }
    match kind.as_str() {
        IMG_KIND_DEMO_AVATAR | IMG_KIND_DEMO_BANNER => match demo::demo_image_svg(&kind, &id) {
            Some(svg) => svg_response(svg),
            None => ApiError::NotFound("Image not found".into()).into_response(),
        },
        IMG_KIND_VIDEO => {
            if !is_valid_yt_video_id(&id) {
                return ApiError::BadRequest("Invalid YouTube video id".into()).into_response();
            }
            if demo::is_demo_video(&id) {
                return match demo::demo_image_svg(&kind, &id) {
                    Some(svg) => svg_response(svg),
                    None => ApiError::NotFound("Image not found".into()).into_response(),
                };
            }
            let quality = match query.q.as_deref().map(str::trim) {
                Some("hq") => "hq",
                Some("maxres") => "maxres",
                _ => "mq",
            };
            let upstream = format!("https://i.ytimg.com/vi/{id}/{quality}default.jpg");
            if validate_yt_image_url(&upstream).is_err() {
                return ApiError::BadRequest("Invalid image".into()).into_response();
            }
            match cached_or_fetch_image(&state, &format!("vi/{id}/{quality}"), &upstream).await {
                Ok(resp) => resp,
                Err(404) if quality == "maxres" => {
                    let fallback = format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg");
                    cached_or_fetch_image(&state, &format!("vi/{id}/hq"), &fallback)
                        .await
                        .unwrap_or_else(image_error)
                }
                Err(status) => image_error(status),
            }
        }
        IMG_KIND_REMOTE => {
            let Some(upstream) = decode_remote_img_ref(&id) else {
                return ApiError::BadRequest("Invalid image reference".into()).into_response();
            };
            match cached_or_fetch_image(&state, &format!("r/{upstream}"), &upstream).await {
                Ok(resp) => resp,
                Err(status) => image_error(status),
            }
        }
        _ => ApiError::NotFound("Image not found".into()).into_response(),
    }
}

// =============================================================================================
// GET /demo-media/{video_id}[/{asset}]
// =============================================================================================

fn serve_static_ranged(
    bytes: &'static [u8],
    content_type: &'static str,
    headers: &HeaderMap,
    method: &Method,
) -> Response {
    let len = bytes.len() as u64;
    let spec = match resolve_range(range_header(headers), len, None) {
        Ok(spec) => spec,
        Err(RangeUnsatisfiable) => return range_not_satisfiable(len),
    };
    let (status, mut out_headers) = ranged_response_head(spec, len, content_type);
    out_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    if *method == Method::HEAD {
        return (status, out_headers).into_response();
    }
    let body = match spec {
        RangeSpec::Full => Bytes::from_static(bytes),
        RangeSpec::Partial { start, end } => {
            let (s, e) = (
                usize::try_from(start).unwrap_or(0),
                usize::try_from(end).unwrap_or(0),
            );
            Bytes::from_static(&bytes[s..=e])
        }
    };
    (status, out_headers, body).into_response()
}

async fn demo_media_response(
    state: &AppState,
    video_id: &str,
    asset: Option<&str>,
    headers: &HeaderMap,
    method: &Method,
) -> Response {
    if !state.config.demo_mode {
        return ApiError::NotFound("Demo media is only available in demo mode".into())
            .into_response();
    }
    match demo::demo_media_asset(video_id, asset) {
        Some(found) => serve_static_ranged(found.bytes, found.content_type, headers, method),
        None => ApiError::NotFound("Demo media not found".into()).into_response(),
    }
}

/// `GET /api/hub/tube/demo-media/{video_id}`: the embedded demo MP4 with `Range` support.
pub async fn demo_media_handler(
    State(state): State<Arc<AppState>>,
    _auth: TubeAuthUser,
    method: Method,
    headers: HeaderMap,
    Path(video_id): Path<String>,
) -> Response {
    demo_media_response(&state, &video_id, None, &headers, &method).await
}

/// `GET /api/hub/tube/demo-media/{video_id}/{asset}` (`captions.en.vtt` | `storyboard.jpg`).
pub async fn demo_media_asset_handler(
    State(state): State<Arc<AppState>>,
    _auth: TubeAuthUser,
    method: Method,
    headers: HeaderMap,
    Path((video_id, asset)): Path<(String, String)>,
) -> Response {
    demo_media_response(&state, &video_id, Some(&asset), &headers, &method).await
}

/// Seals every selected DASH format of a watch for `user_id` (`None` if any cannot be sealed).
pub fn seal_selection(
    crypto: &Crypto,
    user_id: &str,
    watch: &mchub_youtube::ExtractedWatch,
) -> Option<std::collections::HashMap<(u32, String), String>> {
    let video_id = watch.video_id();
    let client = watch.client_profile.key.as_str();
    let mut out = std::collections::HashMap::new();
    for format in watch
        .selection
        .video
        .iter()
        .chain(watch.selection.audio.iter())
    {
        let url = format_stream_url(crypto, user_id, video_id, client, format)?;
        out.insert((format.itag, format.xtags_hash()), url);
    }
    Some(out)
}

/// Loads the caller's prefs on the blocking pool (fallback: defaults).
pub async fn load_prefs_or_default(
    state: &Arc<AppState>,
    user_id: &str,
) -> mchub_models::TubePrefs {
    let st = Arc::clone(state);
    let uid = user_id.to_string();
    blocking(move || st.tube.account.get_prefs(&uid))
        .await
        .map(|env| env.prefs)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_broadcast_that_is_off_the_air_has_its_own_code() {
        let code = |status: &str, reason: &str| {
            let error = map_yt_error(YouTubeError::Playability {
                status: status.into(),
                reason: reason.into(),
            });
            let text = format!("{error:?}");
            assert!(text.contains(reason), "{text}");
            (error.into_response().status().as_u16(), text)
        };
        let (status, text) = code("LIVE_STREAM_OFFLINE", "Starts in 2 hours");
        assert_eq!(status, 451);
        assert!(text.contains("tube_live_offline"), "{text}");
        let (status, text) = code("LOGIN_REQUIRED", "Sign in to confirm your age");
        assert_eq!(status, 451);
        assert!(text.contains("tube_not_playable"), "{text}");
        // How some clients answer for every broadcast; the next attempt may get another client.
        assert_eq!(code("UNPLAYABLE", "The page needs to be reloaded.").0, 503);
    }

    #[test]
    fn range_parsing_covers_forms_and_bounds() {
        let len = 1_000;
        assert_eq!(resolve_range(None, len, None), Ok(RangeSpec::Full));
        assert_eq!(
            resolve_range(Some("bytes=0-99"), len, None),
            Ok(RangeSpec::Partial { start: 0, end: 99 })
        );
        assert_eq!(
            resolve_range(Some("bytes=900-5000"), len, None),
            Ok(RangeSpec::Partial {
                start: 900,
                end: 999
            })
        );
        assert_eq!(
            resolve_range(Some("bytes=100-"), len, Some(50)),
            Ok(RangeSpec::Partial {
                start: 100,
                end: 149
            })
        );
        assert_eq!(
            resolve_range(Some("bytes=-10"), len, None),
            Ok(RangeSpec::Partial {
                start: 990,
                end: 999
            })
        );
        assert_eq!(
            resolve_range(Some("bytes=-5000"), len, None),
            Ok(RangeSpec::Partial { start: 0, end: 999 })
        );
        assert_eq!(
            resolve_range(Some("bytes=1000-"), len, None),
            Err(RangeUnsatisfiable)
        );
        assert_eq!(
            resolve_range(Some("bytes=0-1,5-6"), len, None),
            Err(RangeUnsatisfiable)
        );
        assert_eq!(
            resolve_range(Some("bytes=-0"), len, None),
            Err(RangeUnsatisfiable)
        );
        // Malformed / foreign units are ignored.
        assert_eq!(
            resolve_range(Some("items=0-1"), len, None),
            Ok(RangeSpec::Full)
        );
        assert_eq!(
            resolve_range(Some("bytes=9-3"), len, None),
            Ok(RangeSpec::Full)
        );
        assert_eq!(
            resolve_range(Some("bytes=x-3"), len, None),
            Ok(RangeSpec::Full)
        );
    }

    #[test]
    fn sealed_tokens_roundtrip_and_never_embed_urls() {
        let crypto = super::super::test_crypto();
        let token = SealedFormat {
            k: FORMAT_TOKEN_KIND.into(),
            uid: "u1".into(),
            vid: "dQw4w9WgXcQ".into(),
            itag: 251,
            xh: "0".into(),
            cl: "visionos".into(),
            mime: "audio/webm".into(),
            len: 1234,
            exp: now_unix() + 60,
        };
        let sealed = seal_json(&crypto, &token).expect("seal");
        assert!(!sealed.contains('/') && !sealed.contains('+') && !sealed.contains('='));
        assert_eq!(open_format(&crypto, &sealed), Some(token));
        // HLS tokens never open as format tokens.
        assert!(open_hls(&crypto, &sealed).is_none());
        assert!(open_format(&crypto, "not-a-token").is_none());
        let mut tampered = sealed.clone().into_bytes();
        let last = tampered.len() - 2;
        tampered[last] = if tampered[last] == b'A' { b'B' } else { b'A' };
        assert!(open_format(&crypto, &String::from_utf8(tampered).unwrap()).is_none());

        let hls = hls_proxy_url(
            &crypto,
            "u1",
            "https://manifest.googlevideo.com/api/manifest/hls_variant/x/y",
            Some("tv_simply"),
            true,
        )
        .expect("hls url");
        let sealed_hls = hls.trim_start_matches("/api/hub/tube/hls/");
        let opened = open_hls(&crypto, sealed_hls).expect("open hls");
        assert!(opened.is_playlist);
        assert!(hls_proxy_url(&crypto, "u1", "https://evil.example/x.m3u8", None, true).is_none());
    }

    #[test]
    fn sniffs_allowlisted_images_only() {
        assert_eq!(
            sniff_image_mime(&[0xFF, 0xD8, 0xFF, 0xE0]),
            Some("image/jpeg")
        );
        assert_eq!(
            sniff_image_mime(b"\x89PNG\r\n\x1a\nrest"),
            Some("image/png")
        );
        assert_eq!(
            sniff_image_mime(b"RIFF\0\0\0\0WEBPVP8 "),
            Some("image/webp")
        );
        assert_eq!(
            sniff_image_mime(b"\0\0\0\x1cftypavif\0\0"),
            Some("image/avif")
        );
        assert_eq!(
            sniff_image_mime(b"<svg xmlns='http://www.w3.org/2000/svg'/>"),
            None
        );
        assert!(looks_like_hls_playlist(
            "https://manifest.googlevideo.com/api/manifest/hls_playlist/a/index.m3u8"
        ));
        assert!(!looks_like_hls_playlist(
            "https://rr1---sn-abc.googlevideo.com/videoplayback/id/x/sq/5"
        ));
    }

    use crate::tube::ranges::fake::{FakeFile, FakeUpstream, Step};
    use crate::tube::relay::tests::{setup, upstream};
    use crate::tube::service::TubeStreamGuard;

    /// One viewer with one streaming slot.
    struct Player {
        up: Arc<FakeUpstream>,
        relay: Relay,
        guard: TubeStreamGuard,
        shutdown: watch::Sender<bool>,
    }

    impl Player {
        fn new(up: FakeUpstream) -> Self {
            let (up, relay) = setup(up);
            Self {
                up,
                relay,
                guard: TubeStreamGuard::with_wait(1, 1, 1, Duration::from_millis(10)),
                shutdown: watch::Sender::new(false),
            }
        }

        fn file(&self) -> &FakeFile {
            self.up.file(140)
        }

        async fn ask(&self, method: Method, range: Option<&str>) -> Response {
            let slot = self.guard.acquire("u", "s");
            let shutdown = self.shutdown.subscribe();
            let file = &self.file().file;
            let mime = "audio/mp4";
            serve_file(&self.relay, file, mime, "s", method, range, shutdown, slot).await
        }

        async fn get(&self, range: &str) -> Response {
            self.ask(Method::GET, Some(range)).await
        }
    }

    fn head<'a>(resp: &'a Response, name: &str) -> &'a str {
        resp.headers().get(name).map_or("", |v| v.to_str().unwrap())
    }

    async fn body(resp: Response) -> Result<Bytes, axum::Error> {
        axum::body::to_bytes(resp.into_body(), usize::MAX).await
    }

    #[tokio::test]
    async fn media_is_answered_by_range() {
        let player = Player::new(upstream());
        let len = player.file().file.len;

        let resp = player.ask(Method::HEAD, Some("bytes=10-19")).await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(head(&resp, "content-length"), "10");
        let past_the_end = player.get(&format!("bytes={len}-")).await;
        assert_eq!(past_the_end.status(), StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(player.up.asked(), [], "neither needs YouTube");

        let resp = player.get("bytes=300000-300999").await;
        assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(head(&resp, "content-type"), "audio/mp4");
        assert_eq!(head(&resp, "content-length"), "1000");
        assert_eq!(head(&resp, "cache-control"), "private");
        assert_eq!(head(&resp, "x-content-type-options"), "nosniff");
        let wanted = format!("bytes 300000-300999/{len}");
        assert_eq!(head(&resp, "content-range"), wanted);
        assert_eq!(
            body(resp).await.unwrap(),
            player.file().bytes(300_000, 300_999)
        );

        let resp = player.ask(Method::GET, None).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(body(resp).await.unwrap(), player.file().bytes(0, len - 1));
    }

    #[tokio::test]
    async fn the_last_segment_is_found_without_its_end() {
        let player = Player::new(upstream());
        let len = player.file().file.len;
        let (index_start, index_end) = player.file().index();
        let resp = player
            .get(&format!("bytes={index_start}-{index_end}"))
            .await;
        body(resp).await.unwrap();
        let start = len - 80_000;
        for _ in 0..2 {
            let resp = player.get(&format!("bytes={start}-")).await;
            assert_eq!(head(&resp, "content-length"), "80000");
            assert_eq!(
                body(resp).await.unwrap(),
                player.file().bytes(start, len - 1)
            );
        }
        let asked = player.up.ranges(140).into_iter();
        let same: Vec<_> = asked.filter(|r| r.1 == len - 1).collect();
        assert_eq!(
            same,
            [(start, len - 1)],
            "one entry, like every other segment"
        );
    }

    #[tokio::test]
    async fn failures_become_what_the_player_understands() {
        let range = "bytes=300000-300999";
        for (step, status) in [
            (Step::Status(416), StatusCode::RANGE_NOT_SATISFIABLE),
            (Step::Status(429), StatusCode::SERVICE_UNAVAILABLE),
            (Step::Status(500), StatusCode::BAD_GATEWAY),
        ] {
            let player = Player::new(upstream());
            player.up.script([step; 20]);
            let resp = player.get(range).await;
            assert_eq!(resp.status(), status);
            let text = String::from_utf8(body(resp).await.unwrap().to_vec()).unwrap();
            assert!(!text.contains("500"), "{text}");
        }
        let player = Player::new(upstream());
        player.up.dead(&[1, 2, 3]);
        let resp = player.get(range).await;
        assert_eq!(resp.status(), StatusCode::GONE);
        assert_eq!(head(&resp, "x-tube-reextract"), "1");
    }

    #[tokio::test]
    async fn a_slot_is_held_until_the_last_byte_or_shutdown() {
        let (up, _gate) = upstream().gated();
        let player = Player::new(up);
        let first = player.get("bytes=300000-309999").await;
        assert_eq!(player.guard.active_count(), 1);
        let busy = player.get("bytes=300000-309999").await;
        assert_eq!(busy.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(head(&busy, "retry-after"), "2");

        let sent = tokio::spawn(body(first));
        player.shutdown.send_replace(true);
        assert!(sent.await.unwrap().is_err(), "cut off, not left hanging");
        assert_eq!(player.guard.active_count(), 0);
        let late = player.get("bytes=300000-309999").await;
        assert_eq!(late.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
}
