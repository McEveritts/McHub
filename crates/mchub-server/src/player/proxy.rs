//! Streaming media proxies with strict request/response header allowlists, per-user and global
//! concurrency caps, response size limits, Range passthrough, HLS playlist sanitization, and the
//! deterministic incompressible bitrate-test endpoint (`docs/NATIVE_PLAYER.md` §3, §4.5–§4.8).

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::jellyfin::build_auth_header;
use crate::player::hls::{
    join_path_and_query, rewrite_hls_playlist, sanitize_hls_client_query, validate_hls_subpath,
};
use crate::player::registry::{MediaConcurrencyPermit, StreamHandle, UpstreamStream};
use crate::player::{bad_gateway, service_unavailable, too_many_requests};
use crate::state::AppState;
use axum::body::Body;
use axum::http::response::Builder as ResponseBuilder;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures::{Stream, StreamExt};
use mchub_models::MAX_BITRATE_TEST_BYTES;
use std::pin::Pin;
use std::task::{Context, Poll};

pub const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SUBTITLE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_TRICKPLAY_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MIN_BITRATE_TEST_BYTES: u64 = 64 * 1024;
pub const DEFAULT_BITRATE_TEST_BYTES: u64 = 512 * 1024;
const MAX_TRICKPLAY_WIDTH: u32 = 1920;
const MAX_MEDIA_TILE_INDEX: u32 = 9999;

const FORWARDED_REQUEST_HEADERS: [HeaderName; 5] = [
    header::RANGE,
    header::IF_RANGE,
    header::IF_NONE_MATCH,
    header::IF_MODIFIED_SINCE,
    header::ACCEPT,
];

const PASSTHROUGH_RESPONSE_HEADERS: [HeaderName; 5] = [
    header::CONTENT_LENGTH,
    header::CONTENT_RANGE,
    header::ACCEPT_RANGES,
    header::ETAG,
    header::LAST_MODIFIED,
];

fn jellyfin_base(state: &AppState) -> ApiResult<&str> {
    state
        .config
        .jellyfin_url
        .as_deref()
        .map(|s| s.trim_end_matches('/'))
        .ok_or_else(|| service_unavailable("Jellyfin server URL is not configured"))
}

fn acquire_permit(state: &AppState, user_id: &str) -> ApiResult<MediaConcurrencyPermit> {
    state
        .media_concurrency
        .try_acquire(user_id)
        .ok_or_else(|| too_many_requests("Too many concurrent media requests"))
}

fn is_safe_msid_segment(msid: &str) -> bool {
    !msid.is_empty()
        && msid.len() <= 128
        && !msid.contains("..")
        && msid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn apply_forwarded_headers(
    mut req: reqwest::RequestBuilder,
    incoming: &HeaderMap,
) -> reqwest::RequestBuilder {
    for name in &FORWARDED_REQUEST_HEADERS {
        if let Some(val) = incoming.get(name) {
            req = req.header(name, val);
        }
    }
    req
}

fn apply_allowed_response_headers(
    mut builder: ResponseBuilder,
    upstream: &HeaderMap,
    content_type: Option<&str>,
    cache_control: &'static str,
) -> ResponseBuilder {
    for name in &PASSTHROUGH_RESPONSE_HEADERS {
        if let Some(val) = upstream.get(name) {
            builder = builder.header(name, val);
        }
    }
    if let Some(ct) = content_type {
        builder = builder.header(header::CONTENT_TYPE, ct);
    }
    builder
        .header(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        )
        .header(
            HeaderName::from_static("cross-origin-resource-policy"),
            HeaderValue::from_static("same-origin"),
        )
        .header(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        )
}

fn upstream_content_type_essence(headers: &HeaderMap) -> String {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| {
            ct.split(';')
                .next()
                .unwrap_or("")
                .trim()
                .to_ascii_lowercase()
        })
        .unwrap_or_default()
}

fn map_media_status(status: StatusCode, allow_range: bool) -> ApiResult<StatusCode> {
    match status {
        StatusCode::OK | StatusCode::NOT_MODIFIED => Ok(status),
        StatusCode::PARTIAL_CONTENT | StatusCode::RANGE_NOT_SATISFIABLE if allow_range => {
            Ok(status)
        }
        StatusCode::NOT_FOUND => Err(ApiError::NotFound("Media resource not found".into())),
        StatusCode::UNAUTHORIZED => Err(ApiError::Unauthorized(
            "Jellyfin session expired or invalid".into(),
        )),
        StatusCode::FORBIDDEN => Err(ApiError::with_code(
            StatusCode::FORBIDDEN,
            "not_allowed",
            "Access denied by Jellyfin",
        )),
        other => {
            tracing::warn!(status = other.as_u16(), "Unexpected upstream media status");
            Err(bad_gateway(format!(
                "Upstream media request failed (HTTP {})",
                other.as_u16()
            )))
        }
    }
}

/// Wraps an upstream response body stream so the held [`MediaConcurrencyPermit`] stays active
/// until the stream finishes or the downstream client disconnects (dropping the body).
struct PermitStream<S> {
    inner: S,
    _permit: MediaConcurrencyPermit,
}

impl<S> Stream for PermitStream<S>
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Unpin,
{
    type Item = Result<Bytes, std::io::Error>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.inner).poll_next(cx)
    }
}

fn body_from_upstream(
    resp: reqwest::Response,
    max_bytes: Option<usize>,
    permit: MediaConcurrencyPermit,
) -> Body {
    let mut seen: usize = 0;
    let mapped = resp.bytes_stream().map(move |chunk| match chunk {
        Ok(bytes) => {
            if let Some(cap) = max_bytes {
                seen = seen.saturating_add(bytes.len());
                if seen > cap {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "Upstream response exceeded size limit",
                    ));
                }
            }
            Ok(bytes)
        }
        Err(err) => {
            tracing::debug!(error = %err.without_url(), "Upstream media stream interrupted");
            Err(std::io::Error::other("Upstream media stream failed"))
        }
    });
    Body::from_stream(PermitStream {
        inner: Box::pin(mapped),
        _permit: permit,
    })
}

async fn read_bounded(resp: reqwest::Response, max_bytes: usize) -> ApiResult<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(ApiError::PayloadTooLarge(
                "Upstream media payload exceeds size limit".into(),
            ));
        }
    }
    let mut buf = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Failed reading upstream media payload");
            bad_gateway("Failed reading response from Jellyfin")
        })?;
        if buf.len().saturating_add(bytes.len()) > max_bytes {
            return Err(ApiError::PayloadTooLarge(
                "Upstream media payload exceeds size limit".into(),
            ));
        }
        buf.extend_from_slice(&bytes);
    }
    Ok(buf)
}

pub async fn proxy_direct(
    state: &AppState,
    handle: &StreamHandle,
    incoming_headers: &HeaderMap,
    head_only: bool,
) -> ApiResult<Response> {
    let UpstreamStream::Direct {
        ref path_and_query,
        ref mime_type,
    } = handle.upstream
    else {
        return Err(ApiError::NotFound(
            "Direct stream is not available for this playback handle".into(),
        ));
    };

    let base = jellyfin_base(state)?;
    let permit = acquire_permit(state, &handle.user_id)?;
    let auth_header = build_auth_header(&handle.jf_device_id, Some(&handle.jf_access_token));
    let url = format!("{base}{path_and_query}");
    let method = if head_only { Method::HEAD } else { Method::GET };
    let req = apply_forwarded_headers(
        state
            .media_http
            .request(method, &url)
            .header("Authorization", &auth_header),
        incoming_headers,
    );
    let resp = req.send().await.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "Upstream direct stream request failed");
        bad_gateway("Failed to stream media from Jellyfin")
    })?;

    let status = map_media_status(resp.status(), true)?;
    let upstream_headers = resp.headers().clone();
    let essence = upstream_content_type_essence(&upstream_headers);
    let content_type =
        if status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE {
            None
        } else if essence.starts_with("video/")
            || essence.starts_with("audio/")
            || essence == "application/octet-stream"
        {
            Some(essence.as_str())
        } else {
            Some(mime_type.as_str())
        };

    let builder = apply_allowed_response_headers(
        Response::builder().status(status),
        &upstream_headers,
        content_type,
        "private, no-store",
    );
    let body = if head_only
        || status == StatusCode::NOT_MODIFIED
        || status == StatusCode::RANGE_NOT_SATISFIABLE
    {
        drop(permit);
        Body::empty()
    } else {
        body_from_upstream(resp, None, permit)
    };
    builder
        .body(body)
        .map_err(|e| ApiError::Internal(format!("Failed to build direct stream response: {e}")))
}

pub async fn proxy_hls(
    state: &AppState,
    handle: &StreamHandle,
    subpath: &str,
    raw_query: Option<&str>,
    incoming_headers: &HeaderMap,
) -> ApiResult<Response> {
    let UpstreamStream::Hls {
        ref base_path,
        ref master_path,
        ref master_query,
    } = handle.upstream
    else {
        return Err(ApiError::NotFound(
            "HLS stream is not available for this playback handle".into(),
        ));
    };

    let kind = validate_hls_subpath(subpath)
        .ok_or_else(|| ApiError::NotFound("HLS path not found".into()))?;
    let base = jellyfin_base(state)?;
    let upstream_rel = match kind {
        crate::player::hls::HlsPathKind::Master => join_path_and_query(master_path, master_query),
        other => {
            let clean_query = sanitize_hls_client_query(
                other,
                raw_query,
                &handle.jf_device_id,
                &handle.play_session_id,
                handle.live_stream_id.as_deref(),
            )
            .map_err(|msg| ApiError::BadRequest(msg.into()))?;
            join_path_and_query(&format!("{base_path}{subpath}"), &clean_query)
        }
    };

    let permit = acquire_permit(state, &handle.user_id)?;
    let auth_header = build_auth_header(&handle.jf_device_id, Some(&handle.jf_access_token));
    let url = format!("{base}{upstream_rel}");
    let req = apply_forwarded_headers(
        state
            .media_http
            .get(&url)
            .header("Authorization", &auth_header),
        incoming_headers,
    );
    let resp = req.send().await.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "Upstream HLS request failed");
        bad_gateway("Failed to fetch HLS stream from Jellyfin")
    })?;

    let is_playlist_response =
        kind.is_playlist() || upstream_content_type_essence(resp.headers()).contains("mpegurl");
    let status = map_media_status(resp.status(), !is_playlist_response)?;
    let upstream_headers = resp.headers().clone();

    if status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE {
        drop(permit);
        let cache = if is_playlist_response {
            "no-store"
        } else {
            "private, no-store"
        };
        return apply_allowed_response_headers(
            Response::builder().status(status),
            &upstream_headers,
            None,
            cache,
        )
        .body(Body::empty())
        .map_err(|e| ApiError::Internal(format!("Failed to build HLS response: {e}")));
    }

    if is_playlist_response {
        let raw_bytes = read_bounded(resp, MAX_PLAYLIST_BYTES).await?;
        drop(permit);
        let text = String::from_utf8(raw_bytes)
            .map_err(|_| bad_gateway("Upstream HLS playlist is not valid UTF-8"))?;
        let rewritten = rewrite_hls_playlist(&text).map_err(|reason| {
            tracing::warn!(reason, "Rejected unsafe HLS playlist from upstream");
            bad_gateway(reason)
        })?;
        let bytes = rewritten.into_bytes();
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "application/vnd.apple.mpegurl")
            .header(header::CONTENT_LENGTH, bytes.len())
            .header(header::CACHE_CONTROL, "no-store")
            .header(
                HeaderName::from_static("cross-origin-resource-policy"),
                HeaderValue::from_static("same-origin"),
            )
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(Body::from(bytes))
            .map_err(|e| {
                ApiError::Internal(format!("Failed to build HLS playlist response: {e}"))
            });
    }

    let forced_mime = kind
        .forced_segment_mime()
        .unwrap_or("application/octet-stream");
    apply_allowed_response_headers(
        Response::builder().status(status),
        &upstream_headers,
        Some(forced_mime),
        "private, no-store",
    )
    .body(body_from_upstream(resp, None, permit))
    .map_err(|e| ApiError::Internal(format!("Failed to build HLS segment response: {e}")))
}

pub async fn proxy_subtitle(
    state: &AppState,
    handle: &StreamHandle,
    index: i32,
    raw_ext: &str,
    incoming_headers: &HeaderMap,
) -> ApiResult<Response> {
    let ext = raw_ext.to_ascii_lowercase();
    let (content_type, is_bitmap_req) = match ext.as_str() {
        "js" => ("application/json", false),
        "vtt" => ("text/vtt; charset=utf-8", false),
        "ass" | "ssa" => ("text/plain; charset=utf-8", false),
        "sup" | "sub" => ("application/octet-stream", true),
        _ => return Err(ApiError::NotFound("Unsupported subtitle format".into())),
    };

    let track = handle
        .subtitles
        .get(&index)
        .ok_or_else(|| ApiError::NotFound("Subtitle track not found".into()))?;
    let upstream_rel = if is_bitmap_req {
        if !track.is_bitmap {
            return Err(ApiError::NotFound("Track is not a bitmap subtitle".into()));
        }
        track
            .delivery_url
            .clone()
            .ok_or_else(|| ApiError::NotFound("Bitmap subtitle delivery URL unavailable".into()))?
    } else {
        if !track.is_text {
            return Err(ApiError::NotFound("Track is not a text subtitle".into()));
        }
        if !is_safe_msid_segment(&handle.media_source_id) {
            return Err(bad_gateway("Invalid media source identifier on handle"));
        }
        format!(
            "/Videos/{}/{}/Subtitles/{index}/0/Stream.{ext}",
            handle.item_id, handle.media_source_id
        )
    };

    let base = jellyfin_base(state)?;
    let permit = acquire_permit(state, &handle.user_id)?;
    let auth_header = build_auth_header(&handle.jf_device_id, Some(&handle.jf_access_token));
    let url = format!("{base}{upstream_rel}");
    let mut req = state
        .media_http
        .get(&url)
        .header("Authorization", &auth_header);
    if is_bitmap_req {
        req = apply_forwarded_headers(req, incoming_headers);
    } else if let Some(val) = incoming_headers.get(header::IF_NONE_MATCH) {
        req = req.header(header::IF_NONE_MATCH, val);
    }

    let resp = req.send().await.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "Upstream subtitle request failed");
        bad_gateway("Failed to fetch subtitle from Jellyfin")
    })?;

    let status = map_media_status(resp.status(), is_bitmap_req)?;
    if let Some(len) = resp.content_length() {
        if len > MAX_SUBTITLE_BYTES as u64 {
            return Err(ApiError::PayloadTooLarge(
                "Upstream subtitle exceeds 20 MiB limit".into(),
            ));
        }
    }
    let upstream_headers = resp.headers().clone();
    let body = if status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE
    {
        drop(permit);
        Body::empty()
    } else {
        body_from_upstream(resp, Some(MAX_SUBTITLE_BYTES), permit)
    };
    let ct = if status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE {
        None
    } else {
        Some(content_type)
    };
    apply_allowed_response_headers(
        Response::builder().status(status),
        &upstream_headers,
        ct,
        "private, max-age=300",
    )
    .body(body)
    .map_err(|e| ApiError::Internal(format!("Failed to build subtitle response: {e}")))
}

pub async fn proxy_attachment(
    state: &AppState,
    handle: &StreamHandle,
    index: i32,
) -> ApiResult<Response> {
    let stored_url = handle
        .font_attachments
        .get(&index)
        .ok_or_else(|| ApiError::NotFound("Font attachment not found".into()))?;
    let upstream_rel = match stored_url {
        Some(rel) => rel.clone(),
        None => {
            if !is_safe_msid_segment(&handle.media_source_id) {
                return Err(bad_gateway("Invalid media source identifier on handle"));
            }
            format!(
                "/Videos/{}/{}/Attachments/{index}",
                handle.item_id, handle.media_source_id
            )
        }
    };

    let base = jellyfin_base(state)?;
    let permit = acquire_permit(state, &handle.user_id)?;
    let auth_header = build_auth_header(&handle.jf_device_id, Some(&handle.jf_access_token));
    let url = format!("{base}{upstream_rel}");
    let resp = state
        .media_http
        .get(&url)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Upstream attachment request failed");
            bad_gateway("Failed to fetch font attachment from Jellyfin")
        })?;

    let status = map_media_status(resp.status(), false)?;
    if let Some(len) = resp.content_length() {
        if len > MAX_ATTACHMENT_BYTES as u64 {
            return Err(ApiError::PayloadTooLarge(
                "Upstream font attachment exceeds 50 MiB limit".into(),
            ));
        }
    }
    let upstream_headers = resp.headers().clone();
    let essence = upstream_content_type_essence(&upstream_headers);
    let content_type = if essence.starts_with("font/")
        || essence.starts_with("application/font-")
        || essence == "application/x-truetype-font"
        || essence == "application/vnd.ms-opentype"
    {
        essence.as_str()
    } else {
        "application/octet-stream"
    };

    apply_allowed_response_headers(
        Response::builder().status(status),
        &upstream_headers,
        Some(content_type),
        "private, max-age=3600",
    )
    .body(body_from_upstream(resp, Some(MAX_ATTACHMENT_BYTES), permit))
    .map_err(|e| ApiError::Internal(format!("Failed to build attachment response: {e}")))
}

pub async fn proxy_trickplay(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    width: u32,
    index: u32,
    msid: Option<&str>,
) -> ApiResult<Response> {
    if width == 0 || width > MAX_TRICKPLAY_WIDTH || index > MAX_MEDIA_TILE_INDEX {
        return Err(ApiError::BadRequest(
            "Trickplay width or tile index out of allowed range".into(),
        ));
    }
    let base = jellyfin_base(state)?;
    let permit = acquire_permit(state, &auth.session.user.id)?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let mut url = format!("{base}/Videos/{item_id}/Trickplay/{width}/{index}.jpg");
    if let Some(id) = msid.filter(|s| !s.is_empty()) {
        url.push_str("?mediaSourceId=");
        url.push_str(&urlencoding::encode(id));
    }
    let resp = state
        .media_http
        .get(&url)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Upstream trickplay request failed");
            bad_gateway("Failed to fetch trickplay sheet from Jellyfin")
        })?;

    let status = map_media_status(resp.status(), false)?;
    if let Some(len) = resp.content_length() {
        if len > MAX_TRICKPLAY_IMAGE_BYTES as u64 {
            return Err(ApiError::PayloadTooLarge(
                "Upstream trickplay sheet exceeds 8 MiB limit".into(),
            ));
        }
    }
    let upstream_headers = resp.headers().clone();
    let essence = upstream_content_type_essence(&upstream_headers);
    if status == StatusCode::OK && !matches!(essence.as_str(), "image/jpeg" | "image/jpg") {
        return Err(bad_gateway("Unexpected upstream trickplay content type"));
    }

    let ct = (status == StatusCode::OK).then_some("image/jpeg");
    let body = if status == StatusCode::OK {
        body_from_upstream(resp, Some(MAX_TRICKPLAY_IMAGE_BYTES), permit)
    } else {
        drop(permit);
        Body::empty()
    };
    apply_allowed_response_headers(
        Response::builder().status(status),
        &upstream_headers,
        ct,
        "private, max-age=3600",
    )
    .body(body)
    .map_err(|e| ApiError::Internal(format!("Failed to build trickplay response: {e}")))
}

pub async fn proxy_chapter_image(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    index: u32,
) -> ApiResult<Response> {
    if index > MAX_MEDIA_TILE_INDEX {
        return Err(ApiError::BadRequest(
            "Chapter image index out of allowed range".into(),
        ));
    }
    let base = jellyfin_base(state)?;
    let permit = acquire_permit(state, &auth.session.user.id)?;
    let auth_header = build_auth_header(&auth.session.jf_device_id, Some(&auth.jf_access_token));
    let url = format!("{base}/Items/{item_id}/Images/Chapter/{index}");
    let resp = state
        .media_http
        .get(&url)
        .header("Authorization", &auth_header)
        .send()
        .await
        .map_err(|err| {
            tracing::warn!(error = %err.without_url(), "Upstream chapter image request failed");
            bad_gateway("Failed to fetch chapter image from Jellyfin")
        })?;

    let status = map_media_status(resp.status(), false)?;
    if let Some(len) = resp.content_length() {
        if len > MAX_TRICKPLAY_IMAGE_BYTES as u64 {
            return Err(ApiError::PayloadTooLarge(
                "Upstream chapter image exceeds 8 MiB limit".into(),
            ));
        }
    }
    let upstream_headers = resp.headers().clone();
    let safe_mime = if status == StatusCode::OK {
        match upstream_content_type_essence(&upstream_headers).as_str() {
            "image/jpeg" | "image/jpg" => Some("image/jpeg"),
            "image/png" => Some("image/png"),
            "image/webp" => Some("image/webp"),
            "image/avif" => Some("image/avif"),
            _ => return Err(bad_gateway("Unsupported upstream chapter image type")),
        }
    } else {
        None
    };

    let body = if status == StatusCode::OK {
        body_from_upstream(resp, Some(MAX_TRICKPLAY_IMAGE_BYTES), permit)
    } else {
        drop(permit);
        Body::empty()
    };
    apply_allowed_response_headers(
        Response::builder().status(status),
        &upstream_headers,
        safe_mime,
        "private, max-age=3600",
    )
    .body(body)
    .map_err(|e| ApiError::Internal(format!("Failed to build chapter image response: {e}")))
}

/// Streams deterministic pseudo-random (xorshift64*) incompressible bytes to measure the
/// client <-> McHub bandwidth hop. Size is clamped to 64 KiB..=10 MiB.
pub fn bitrate_test_response(requested_size: Option<u64>) -> ApiResult<Response> {
    let total = requested_size
        .unwrap_or(DEFAULT_BITRATE_TEST_BYTES)
        .clamp(MIN_BITRATE_TEST_BYTES, MAX_BITRATE_TEST_BYTES);

    let stream = futures::stream::unfold(
        (total, 0x9e37_79b9_7f4a_7c15_u64),
        |(remaining, mut state)| async move {
            if remaining == 0 {
                return None;
            }
            let chunk_len = remaining.min(64 * 1024) as usize;
            let mut buf = vec![0u8; chunk_len];
            let mut i = 0;
            while i < chunk_len {
                state ^= state >> 12;
                state ^= state << 25;
                state ^= state >> 27;
                let word = state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes();
                let take = (chunk_len - i).min(8);
                buf[i..i + take].copy_from_slice(&word[..take]);
                i += take;
            }
            Some((
                Ok::<Bytes, std::io::Error>(Bytes::from(buf)),
                (remaining - chunk_len as u64, state),
            ))
        },
    );

    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "application/octet-stream")
        .header(header::CONTENT_LENGTH, total)
        .header(header::CACHE_CONTROL, "no-store, no-transform")
        .header(
            HeaderName::from_static("cross-origin-resource-policy"),
            HeaderValue::from_static("same-origin"),
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from_stream(stream))
        .map_err(|e| ApiError::Internal(format!("Failed to build bitrate test response: {e}")))
}

/// Serves a static in-memory byte slice honoring single HTTP byte `Range` requests (`200`, `206`,
/// or `416`) and `HEAD`, with standard media security headers.
pub fn serve_static_bytes_with_range(
    data: &'static [u8],
    content_type: &'static str,
    cache_control: &'static str,
    incoming_headers: &HeaderMap,
    head_only: bool,
) -> ApiResult<Response> {
    let total = data.len();
    let corp = HeaderName::from_static("cross-origin-resource-policy");

    let range_header = incoming_headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok())
        .map(str::trim);

    let Some(raw_range) = range_header else {
        let body = if head_only {
            Body::empty()
        } else {
            Body::from(Bytes::from_static(data))
        };
        return Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, total)
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, cache_control)
            .header(corp, "same-origin")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(body)
            .map_err(|e| {
                ApiError::Internal(format!("Failed to build static media response: {e}"))
            });
    };

    match parse_single_byte_range(raw_range, total) {
        Some((start, end)) => {
            let len = end - start + 1;
            let body = if head_only {
                Body::empty()
            } else {
                Body::from(Bytes::from_static(&data[start..=end]))
            };
            Response::builder()
                .status(StatusCode::PARTIAL_CONTENT)
                .header(header::CONTENT_TYPE, content_type)
                .header(header::CONTENT_LENGTH, len)
                .header(
                    header::CONTENT_RANGE,
                    format!("bytes {start}-{end}/{total}"),
                )
                .header(header::ACCEPT_RANGES, "bytes")
                .header(header::CACHE_CONTROL, cache_control)
                .header(corp, "same-origin")
                .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
                .body(body)
                .map_err(|e| ApiError::Internal(format!("Failed to build range response: {e}")))
        }
        None => Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{total}"))
            .header(header::ACCEPT_RANGES, "bytes")
            .header(header::CACHE_CONTROL, cache_control)
            .header(corp, "same-origin")
            .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
            .body(Body::empty())
            .map_err(|e| ApiError::Internal(format!("Failed to build 416 response: {e}"))),
    }
}

fn parse_single_byte_range(header_val: &str, total: usize) -> Option<(usize, usize)> {
    if total == 0 {
        return None;
    }
    let spec = header_val.strip_prefix("bytes=")?.trim();
    if spec.contains(',') {
        return None;
    }
    let (start_s, end_s) = spec.split_once('-')?;
    let start_s = start_s.trim();
    let end_s = end_s.trim();
    if start_s.is_empty() {
        let suffix: usize = end_s.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = total.saturating_sub(suffix);
        Some((start, total - 1))
    } else if end_s.is_empty() {
        let start: usize = start_s.parse().ok()?;
        if start >= total {
            return None;
        }
        Some((start, total - 1))
    } else {
        let start: usize = start_s.parse().ok()?;
        let end: usize = end_s.parse().ok()?;
        if start > end || start >= total {
            return None;
        }
        Some((start, end.min(total - 1)))
    }
}
