//! Streaming media proxies with strict request/response header allowlists, per-user and global
//! concurrency caps, response size limits, Range passthrough, HLS playlist sanitization, and the
//! deterministic incompressible bitrate-test endpoint (`docs/NATIVE_PLAYER.md` §3, §4.5–§4.8).

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::jellyfin::build_auth_header;
pub(crate) use crate::player::hls::is_safe_msid_segment;
use crate::player::hls::{
    extract_hls_variants, join_path_and_query, rewrite_hls_playlist,
    sanitize_hls_client_query_with_suffix, validate_hls_subpath, HlsPathKind, HlsQueryError,
};
use crate::player::registry::{MediaConcurrencyPermit, StreamHandle, UpstreamStream};
use crate::player::{bad_gateway, handle_expired, rate_limited, service_unavailable};
use crate::state::AppState;
use axum::body::Body;
use axum::http::response::Builder as ResponseBuilder;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use futures::StreamExt;
use mchub_models::MAX_BITRATE_TEST_BYTES;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::sync::{mpsc, watch};

pub const MAX_PLAYLIST_BYTES: usize = 4 * 1024 * 1024;
pub const MAX_SUBTITLE_BYTES: usize = 20 * 1024 * 1024;
pub const MAX_ATTACHMENT_BYTES: usize = 50 * 1024 * 1024;
pub const MAX_TRICKPLAY_IMAGE_BYTES: usize = 8 * 1024 * 1024;
pub const MIN_BITRATE_TEST_BYTES: u64 = 64 * 1024;
pub const DEFAULT_BITRATE_TEST_BYTES: u64 = 512 * 1024;
pub const DOWNSTREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const STREAM_PUMP_CHANNEL_CAPACITY: usize = 64;
const MAX_TRICKPLAY_WIDTH: u32 = 1920;
const MAX_MEDIA_TILE_INDEX: u32 = 9999;

static BITRATE_TEST_BYTES: OnceLock<Bytes> = OnceLock::new();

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
        .ok_or_else(|| rate_limited("Too many concurrent media requests"))
}

fn apply_forwarded_headers(
    mut req: reqwest::RequestBuilder,
    incoming: &HeaderMap,
    forward_range: bool,
) -> reqwest::RequestBuilder {
    for name in &FORWARDED_REQUEST_HEADERS {
        if !forward_range && (*name == header::RANGE || *name == header::IF_RANGE) {
            continue;
        }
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

fn upstream_content_type_essence(headers: &HeaderMap) -> &str {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|ct| ct.split(';').next().unwrap_or("").trim())
        .unwrap_or("")
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.len() >= prefix.len() && s.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

fn contains_ignore_ascii_case(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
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

async fn wait_cancelled(rx: &mut watch::Receiver<bool>) {
    let _ = rx.wait_for(|&cancelled| cancelled).await;
}

async fn send_with_cancel(
    req: reqwest::RequestBuilder,
    cancel_rx: &mut watch::Receiver<bool>,
    log_msg: &'static str,
    user_msg: &'static str,
) -> ApiResult<reqwest::Response> {
    let sent = tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => return Err(handle_expired()),
        res = req.send() => res,
    };
    sent.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "{log_msg}");
        bad_gateway(user_msg)
    })
}

/// Pumps an upstream response body through a spawned task backed by a bounded channel.
/// Holds the [`MediaConcurrencyPermit`] until EOF, upstream error, size-cap breach, downstream
/// disconnect, downstream idle timeout ([`DOWNSTREAM_IDLE_TIMEOUT`]), or handle revocation.
fn body_from_upstream(
    resp: reqwest::Response,
    max_bytes: Option<usize>,
    permit: MediaConcurrencyPermit,
    mut cancel_rx: Option<watch::Receiver<bool>>,
    metrics: Option<(Arc<crate::metrics::Metrics>, &'static str)>,
) -> Body {
    let consumer_cancel = cancel_rx.clone();
    let aborted = Arc::new(AtomicBool::new(false));
    let pump_aborted = Arc::clone(&aborted);
    let (tx, rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(STREAM_PUMP_CHANNEL_CAPACITY);

    tokio::spawn(async move {
        let _permit = permit;
        let mut upstream = resp.bytes_stream();
        let mut seen: usize = 0;
        let idle_sleep = tokio::time::sleep(DOWNSTREAM_IDLE_TIMEOUT);
        tokio::pin!(idle_sleep);
        loop {
            let next_chunk = match cancel_rx.as_mut() {
                Some(crx) => {
                    tokio::select! {
                        biased;
                        _ = wait_cancelled(crx) => {
                            pump_aborted.store(true, Ordering::Release);
                            break;
                        }
                        _ = tx.closed() => break,
                        item = upstream.next() => item,
                    }
                }
                None => {
                    tokio::select! {
                        biased;
                        _ = tx.closed() => break,
                        item = upstream.next() => item,
                    }
                }
            };
            let Some(chunk) = next_chunk else {
                break;
            };
            let bytes = match chunk {
                Ok(bytes) => {
                    if let Some(cap) = max_bytes {
                        seen = seen.saturating_add(bytes.len());
                        if seen > cap {
                            pump_aborted.store(true, Ordering::Release);
                            if let Some((ref m, stage)) = metrics {
                                m.record_player_error(stage, "size_limit");
                            }
                            let _ = tx.try_send(Err(std::io::Error::new(
                                std::io::ErrorKind::InvalidData,
                                "Upstream response exceeded size limit",
                            )));
                            break;
                        }
                    }
                    bytes
                }
                Err(err) => {
                    tracing::debug!(error = %err.without_url(), "Upstream media stream interrupted");
                    pump_aborted.store(true, Ordering::Release);
                    if let Some((ref m, stage)) = metrics {
                        m.record_player_error(stage, "upstream_interrupted");
                    }
                    let _ = tx.try_send(Err(std::io::Error::other("Upstream media stream failed")));
                    break;
                }
            };
            // Fast path: non-blocking send avoids touching Tokio's timer wheel whenever the
            // bounded channel has capacity.
            match tx.try_send(Ok(bytes)) {
                Ok(()) => continue,
                Err(mpsc::error::TrySendError::Closed(_)) => break,
                Err(mpsc::error::TrySendError::Full(item)) => {
                    idle_sleep
                        .as_mut()
                        .reset(tokio::time::Instant::now() + DOWNSTREAM_IDLE_TIMEOUT);
                    let reserved = match cancel_rx.as_mut() {
                        Some(crx) => {
                            tokio::select! {
                                biased;
                                _ = wait_cancelled(crx) => {
                                    pump_aborted.store(true, Ordering::Release);
                                    break;
                                }
                                res = tx.reserve() => Some(res),
                                _ = &mut idle_sleep => None,
                            }
                        }
                        None => {
                            tokio::select! {
                                biased;
                                res = tx.reserve() => Some(res),
                                _ = &mut idle_sleep => None,
                            }
                        }
                    };
                    match reserved {
                        Some(Ok(permit)) => permit.send(item),
                        Some(Err(_)) => break,
                        None => {
                            tracing::debug!(
                                "Closing upstream media stream after downstream idle timeout"
                            );
                            pump_aborted.store(true, Ordering::Release);
                            if let Some((ref m, stage)) = metrics {
                                m.record_player_error(stage, "downstream_timeout");
                            }
                            break;
                        }
                    }
                }
            }
        }
    });

    let stream = futures::stream::unfold(
        (Some(rx), consumer_cancel, aborted),
        |(mut rx_opt, mut cancel_opt, aborted)| async move {
            let rx = rx_opt.as_mut()?;
            if cancel_opt.as_ref().is_some_and(|c| *c.borrow()) {
                drop(rx_opt.take());
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionAborted,
                        "Playback handle revoked",
                    )),
                    (None, cancel_opt, aborted),
                ));
            }
            let received = match cancel_opt.as_mut() {
                Some(crx) => {
                    tokio::select! {
                        biased;
                        _ = wait_cancelled(crx) => {
                            drop(rx_opt.take());
                            return Some((
                                Err(std::io::Error::new(
                                    std::io::ErrorKind::ConnectionAborted,
                                    "Playback handle revoked",
                                )),
                                (None, cancel_opt, aborted),
                            ));
                        }
                        item = rx.recv() => item,
                    }
                }
                None => rx.recv().await,
            };
            match received {
                Some(item) => {
                    if item.is_ok() && cancel_opt.as_ref().is_some_and(|c| *c.borrow()) {
                        drop(rx_opt.take());
                        return Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::ConnectionAborted,
                                "Playback handle revoked",
                            )),
                            (None, cancel_opt, aborted),
                        ));
                    }
                    let is_err = item.is_err();
                    if is_err {
                        drop(rx_opt.take());
                    }
                    Some((item, (rx_opt, cancel_opt, aborted)))
                }
                None => {
                    drop(rx_opt.take());
                    if aborted.load(Ordering::Acquire) {
                        Some((
                            Err(std::io::Error::new(
                                std::io::ErrorKind::ConnectionAborted,
                                "Upstream media stream aborted",
                            )),
                            (None, cancel_opt, aborted),
                        ))
                    } else {
                        None
                    }
                }
            }
        },
    );
    Body::from_stream(stream)
}

async fn read_bounded(
    resp: reqwest::Response,
    max_bytes: usize,
    cancel_rx: &mut watch::Receiver<bool>,
) -> ApiResult<Vec<u8>> {
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(ApiError::PayloadTooLarge(
                "Upstream media payload exceeds size limit".into(),
            ));
        }
    }
    let initial_cap = resp
        .content_length()
        .and_then(|n| usize::try_from(n).ok())
        .map_or(0, |n| n.min(max_bytes).min(256 * 1024));
    let mut buf = Vec::with_capacity(initial_cap);
    let mut stream = resp.bytes_stream();
    loop {
        let next = tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => return Err(handle_expired()),
            item = stream.next() => item,
        };
        let Some(chunk) = next else {
            break;
        };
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
    let mut cancel_rx = handle.subscribe_cancel();
    let url = format!("{base}{path_and_query}");
    let method = if head_only { Method::HEAD } else { Method::GET };
    let req = apply_forwarded_headers(
        state
            .media_http
            .request(method, &url)
            .header(header::AUTHORIZATION, handle.jf_auth_header.clone()),
        incoming_headers,
        true,
    );
    let resp = send_with_cancel(
        req,
        &mut cancel_rx,
        "Upstream direct stream request failed",
        "Failed to stream media from Jellyfin",
    )
    .await?;

    let status = map_media_status(resp.status(), true)?;
    let builder = {
        let upstream_headers = resp.headers();
        let essence = upstream_content_type_essence(upstream_headers);
        let content_type =
            if status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE {
                None
            } else if starts_with_ignore_ascii_case(essence, "video/")
                || starts_with_ignore_ascii_case(essence, "audio/")
                || essence.eq_ignore_ascii_case("application/octet-stream")
            {
                Some(essence)
            } else {
                Some(mime_type.as_str())
            };
        apply_allowed_response_headers(
            Response::builder().status(status),
            upstream_headers,
            content_type,
            "private, no-store",
        )
    };
    let body = if head_only
        || status == StatusCode::NOT_MODIFIED
        || status == StatusCode::RANGE_NOT_SATISFIABLE
    {
        drop(permit);
        Body::empty()
    } else {
        body_from_upstream(
            resp,
            None,
            permit,
            Some(cancel_rx),
            Some((Arc::clone(&state.metrics), "direct_stream")),
        )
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
        HlsPathKind::Master => join_path_and_query(master_path, master_query),
        other => {
            let variants_arc = handle.allowed_hls_variants_snapshot();
            let clean_query = sanitize_hls_client_query_with_suffix(
                other,
                subpath,
                raw_query,
                variants_arc.as_deref(),
                &handle.pinned_hls_query_suffix,
            )
            .map_err(|err| match err {
                HlsQueryError::BadRequest(msg) => ApiError::BadRequest(msg.into()),
                HlsQueryError::NotFound(msg) => ApiError::NotFound(msg.into()),
            })?;
            join_path_and_query(&format!("{base_path}{subpath}"), &clean_query)
        }
    };

    let permit = acquire_permit(state, &handle.user_id)?;
    let mut cancel_rx = handle.subscribe_cancel();
    let url = format!("{base}{upstream_rel}");
    let req = apply_forwarded_headers(
        state
            .media_http
            .get(&url)
            .header(header::AUTHORIZATION, handle.jf_auth_header.clone()),
        incoming_headers,
        !kind.is_playlist(),
    );
    let resp = send_with_cancel(
        req,
        &mut cancel_rx,
        "Upstream HLS request failed",
        "Failed to fetch HLS stream from Jellyfin",
    )
    .await?;

    let is_playlist_response = kind.is_playlist()
        || contains_ignore_ascii_case(upstream_content_type_essence(resp.headers()), "mpegurl");
    let status = map_media_status(resp.status(), !is_playlist_response)?;

    if status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE {
        drop(permit);
        let cache = if is_playlist_response {
            "no-store"
        } else {
            "private, no-store"
        };
        return apply_allowed_response_headers(
            Response::builder().status(status),
            resp.headers(),
            None,
            cache,
        )
        .body(Body::empty())
        .map_err(|e| ApiError::Internal(format!("Failed to build HLS response: {e}")));
    }

    if is_playlist_response {
        let raw_bytes = read_bounded(resp, MAX_PLAYLIST_BYTES, &mut cancel_rx).await?;
        drop(permit);
        let text = String::from_utf8(raw_bytes)
            .map_err(|_| bad_gateway("Upstream HLS playlist is not valid UTF-8"))?;
        let rewritten = rewrite_hls_playlist(&text).map_err(|reason| {
            tracing::warn!(reason, "Rejected unsafe HLS playlist from upstream");
            bad_gateway(reason)
        })?;
        if kind == HlsPathKind::Master {
            let variants = extract_hls_variants(&rewritten);
            if !state.player.set_hls_variants(
                &handle.handle,
                &handle.session_token_hash,
                &handle.user_id,
                &handle.item_id,
                variants,
            ) {
                return Err(handle_expired());
            }
        }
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
    let builder = apply_allowed_response_headers(
        Response::builder().status(status),
        resp.headers(),
        Some(forced_mime),
        "private, no-store",
    );
    builder
        .body(body_from_upstream(
            resp,
            None,
            permit,
            Some(cancel_rx),
            Some((Arc::clone(&state.metrics), "hls_stream")),
        ))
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
    let mut cancel_rx = handle.subscribe_cancel();
    let url = format!("{base}{upstream_rel}");
    let mut req = state
        .media_http
        .get(&url)
        .header(header::AUTHORIZATION, handle.jf_auth_header.clone());
    if is_bitmap_req {
        req = apply_forwarded_headers(req, incoming_headers, true);
    } else if let Some(val) = incoming_headers.get(header::IF_NONE_MATCH) {
        req = req.header(header::IF_NONE_MATCH, val);
    }

    let resp = send_with_cancel(
        req,
        &mut cancel_rx,
        "Upstream subtitle request failed",
        "Failed to fetch subtitle from Jellyfin",
    )
    .await?;

    let status = map_media_status(resp.status(), is_bitmap_req)?;
    if let Some(len) = resp.content_length() {
        if len > MAX_SUBTITLE_BYTES as u64 {
            return Err(ApiError::PayloadTooLarge(
                "Upstream subtitle exceeds 20 MiB limit".into(),
            ));
        }
    }
    let ct = if status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE {
        None
    } else {
        Some(content_type)
    };
    let builder = apply_allowed_response_headers(
        Response::builder().status(status),
        resp.headers(),
        ct,
        "private, max-age=300",
    );
    let body = if status == StatusCode::NOT_MODIFIED || status == StatusCode::RANGE_NOT_SATISFIABLE
    {
        drop(permit);
        Body::empty()
    } else {
        body_from_upstream(
            resp,
            Some(MAX_SUBTITLE_BYTES),
            permit,
            Some(cancel_rx),
            Some((Arc::clone(&state.metrics), "subtitles")),
        )
    };
    builder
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
    let mut cancel_rx = handle.subscribe_cancel();
    let url = format!("{base}{upstream_rel}");
    let req = state
        .media_http
        .get(&url)
        .header(header::AUTHORIZATION, handle.jf_auth_header.clone());
    let resp = send_with_cancel(
        req,
        &mut cancel_rx,
        "Upstream attachment request failed",
        "Failed to fetch font attachment from Jellyfin",
    )
    .await?;

    let status = map_media_status(resp.status(), false)?;
    if let Some(len) = resp.content_length() {
        if len > MAX_ATTACHMENT_BYTES as u64 {
            return Err(ApiError::PayloadTooLarge(
                "Upstream font attachment exceeds 50 MiB limit".into(),
            ));
        }
    }
    let builder = {
        let upstream_headers = resp.headers();
        let essence = upstream_content_type_essence(upstream_headers);
        let content_type = if starts_with_ignore_ascii_case(essence, "font/")
            || starts_with_ignore_ascii_case(essence, "application/font-")
            || essence.eq_ignore_ascii_case("application/x-truetype-font")
            || essence.eq_ignore_ascii_case("application/vnd.ms-opentype")
        {
            essence
        } else {
            "application/octet-stream"
        };
        apply_allowed_response_headers(
            Response::builder().status(status),
            upstream_headers,
            Some(content_type),
            "private, max-age=3600",
        )
    };

    builder
        .body(body_from_upstream(
            resp,
            Some(MAX_ATTACHMENT_BYTES),
            permit,
            Some(cancel_rx),
            Some((Arc::clone(&state.metrics), "attachments")),
        ))
        .map_err(|e| ApiError::Internal(format!("Failed to build attachment response: {e}")))
}

pub async fn proxy_trickplay(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    width: u32,
    index: u32,
    msid: Option<&str>,
    incoming_headers: &HeaderMap,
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
        if !is_safe_msid_segment(id) {
            return Err(ApiError::BadRequest("Invalid media source ID".into()));
        }
        url.push_str("?mediaSourceId=");
        url.push_str(&urlencoding::encode(id));
    }
    let req = apply_forwarded_headers(
        state
            .media_http
            .get(&url)
            .header(header::AUTHORIZATION, &auth_header),
        incoming_headers,
        false,
    );
    let resp = req.send().await.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "Upstream trickplay request failed");
        bad_gateway("Failed to fetch trickplay sheet from Jellyfin")
    })?;

    let status = map_media_status(resp.status(), false)?;
    if status == StatusCode::OK {
        if let Some(len) = resp.content_length() {
            if len > MAX_TRICKPLAY_IMAGE_BYTES as u64 {
                return Err(ApiError::PayloadTooLarge(
                    "Upstream trickplay sheet exceeds 8 MiB limit".into(),
                ));
            }
        }
        let essence = upstream_content_type_essence(resp.headers());
        if !essence.eq_ignore_ascii_case("image/jpeg") && !essence.eq_ignore_ascii_case("image/jpg")
        {
            return Err(bad_gateway("Unexpected upstream trickplay content type"));
        }
    }

    let ct = (status == StatusCode::OK).then_some("image/jpeg");
    let builder = apply_allowed_response_headers(
        Response::builder().status(status),
        resp.headers(),
        ct,
        "private, max-age=3600",
    );
    let body = if status == StatusCode::OK {
        body_from_upstream(resp, Some(MAX_TRICKPLAY_IMAGE_BYTES), permit, None, None)
    } else {
        drop(permit);
        Body::empty()
    };
    builder
        .body(body)
        .map_err(|e| ApiError::Internal(format!("Failed to build trickplay response: {e}")))
}

pub async fn proxy_chapter_image(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    index: u32,
    incoming_headers: &HeaderMap,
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
    let req = apply_forwarded_headers(
        state
            .media_http
            .get(&url)
            .header(header::AUTHORIZATION, &auth_header),
        incoming_headers,
        false,
    );
    let resp = req.send().await.map_err(|err| {
        tracing::warn!(error = %err.without_url(), "Upstream chapter image request failed");
        bad_gateway("Failed to fetch chapter image from Jellyfin")
    })?;

    let status = map_media_status(resp.status(), false)?;
    if status == StatusCode::OK {
        if let Some(len) = resp.content_length() {
            if len > MAX_TRICKPLAY_IMAGE_BYTES as u64 {
                return Err(ApiError::PayloadTooLarge(
                    "Upstream chapter image exceeds 8 MiB limit".into(),
                ));
            }
        }
    }
    let safe_mime = if status == StatusCode::OK {
        let essence = upstream_content_type_essence(resp.headers());
        if essence.eq_ignore_ascii_case("image/jpeg") || essence.eq_ignore_ascii_case("image/jpg") {
            Some("image/jpeg")
        } else if essence.eq_ignore_ascii_case("image/png") {
            Some("image/png")
        } else if essence.eq_ignore_ascii_case("image/webp") {
            Some("image/webp")
        } else if essence.eq_ignore_ascii_case("image/avif") {
            Some("image/avif")
        } else {
            return Err(bad_gateway("Unsupported upstream chapter image type"));
        }
    } else {
        None
    };

    let builder = apply_allowed_response_headers(
        Response::builder().status(status),
        resp.headers(),
        safe_mime,
        "private, max-age=3600",
    );
    let body = if status == StatusCode::OK {
        body_from_upstream(resp, Some(MAX_TRICKPLAY_IMAGE_BYTES), permit, None, None)
    } else {
        drop(permit);
        Body::empty()
    };
    builder
        .body(body)
        .map_err(|e| ApiError::Internal(format!("Failed to build chapter image response: {e}")))
}

fn bitrate_test_buffer() -> &'static Bytes {
    BITRATE_TEST_BYTES.get_or_init(|| {
        let total = MAX_BITRATE_TEST_BYTES as usize;
        let mut buf = vec![0u8; total];
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut i = 0;
        while i < total {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let word = state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes();
            let take = (total - i).min(8);
            buf[i..i + take].copy_from_slice(&word[..take]);
            i += take;
        }
        Bytes::from(buf)
    })
}

/// Serves deterministic pseudo-random (xorshift64*) incompressible bytes from a lazily initialized
/// zero-copy buffer to measure the client <-> McHub bandwidth hop. Size is clamped to 64 KiB..=10 MiB.
pub fn bitrate_test_response(requested_size: Option<u64>) -> ApiResult<Response> {
    let total = requested_size
        .unwrap_or(DEFAULT_BITRATE_TEST_BYTES)
        .clamp(MIN_BITRATE_TEST_BYTES, MAX_BITRATE_TEST_BYTES);

    let body = Body::from(bitrate_test_buffer().slice(0..total as usize));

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
        .body(body)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_test_static_buffer_is_deterministic_and_matches_xorshift64star() {
        let buf = bitrate_test_buffer();
        assert_eq!(buf.len(), MAX_BITRATE_TEST_BYTES as usize);

        // Verify the first 64 KiB + 32 bytes match the exact xorshift64* sequence.
        let mut state: u64 = 0x9e37_79b9_7f4a_7c15;
        let check_len = 64 * 1024 + 32;
        let mut expected = vec![0u8; check_len];
        let mut i = 0;
        while i < check_len {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            let word = state.wrapping_mul(0x2545_f491_4f6c_dd1d).to_le_bytes();
            let take = (check_len - i).min(8);
            expected[i..i + take].copy_from_slice(&word[..take]);
            i += take;
        }
        assert_eq!(&buf[..check_len], expected.as_slice());

        // Second call returns the exact same underlying buffer pointer (zero copy).
        assert_eq!(buf.as_ptr(), bitrate_test_buffer().as_ptr());
    }
}
