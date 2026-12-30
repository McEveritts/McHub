pub mod account;
pub mod admin;
pub mod announcements;
pub mod attachments;
pub mod auth;
pub mod backup;
pub mod chat;
pub mod chores;
pub mod config;
pub mod crypto;
pub mod db;
pub mod epg;
pub mod error;
pub mod ingest;
pub mod issues;
pub mod jellyfin;
pub mod library;
pub mod media;
pub mod metrics;
pub mod moderation;
pub mod music;
pub mod notifications;
pub mod player;
pub mod push_devices;
pub mod requests;
pub mod s3_ops;
pub mod seerr;
pub mod state;
pub mod supervisor;
pub mod sync;
pub mod syncplay;
pub mod tube;
pub mod upcoming;
pub mod updater;
pub mod webhooks;
pub mod webpush;

use crate::error::ApiError;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::{Bytes, BytesMut};
use mchub_models::PublicConfig;
use std::ffi::OsString;
use std::fs::Metadata;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;
use tokio::io::AsyncReadExt;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::compression::CompressionLayer;

const HUB_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const STATIC_STREAM_CHUNK_BYTES: usize = 262_144;

pub fn build_strict_csp(public_origin: Option<&str>) -> String {
    let ws_origin = public_origin.and_then(|origin| {
        if let Some(rest) = origin.strip_prefix("https://") {
            Some(format!("wss://{rest}"))
        } else {
            origin
                .strip_prefix("http://")
                .map(|rest| format!("ws://{rest}"))
        }
    });
    let connect_src = match ws_origin {
        Some(ws) => format!("'self' {ws}"),
        None => "'self'".to_string(),
    };
    format!(
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self'; connect-src {connect_src}; frame-src 'none'; frame-ancestors 'none'; manifest-src 'self'; worker-src 'self'; base-uri 'self'; object-src 'none'; form-action 'self'"
    )
}

pub fn build_router(state: Arc<AppState>) -> Router {
    let hub_api = Router::new()
        .route("/health", get(health_handler))
        .route("/ready", get(ready_handler))
        .route("/config", get(config_handler))
        .merge(auth::router())
        .merge(media::router())
        .nest("/seerr", seerr::api_router())
        .nest("/requests", requests::api_router())
        .nest("/chat", chat::api_router())
        .route("/ws", get(chat::ws_handler))
        .nest("/sync", sync::api_router())
        .nest("/issues", issues::api_router())
        .nest("/announcements", announcements::api_router())
        .nest("/notifications", notifications::api_router())
        .nest("/account", account::api_router())
        .nest("/admin", admin::api_router())
        .nest("/push-devices", push_devices::router())
        .nest("/epg", epg::router())
        .nest("/syncplay", syncplay::router())
        .nest("/tube", tube::routes::api_router())
        .nest("/music", music::api_router())
        .route(
            "/webhooks/seerr",
            post(notifications::seerr_webhook_handler),
        )
        .route(
            "/webhooks/just-added",
            post(ingest::just_added_webhook_handler),
        )
        .route(
            "/webhooks/github-release",
            post(updater::github_release_webhook_handler),
        )
        .layer(middleware::from_fn(image_conditional_headers_middleware))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth::csrf_origin_middleware,
        ))
        .layer(DefaultBodyLimit::max(HUB_MAX_BODY_BYTES));

    let screenshot_routes = Router::new()
        .route(
            "/api/hub/issues/{id}/screenshot",
            axum::routing::get(issues::get_screenshot)
                .post(issues::upload_screenshot)
                .delete(issues::delete_screenshot),
        )
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            auth::csrf_origin_middleware,
        ))
        .layer(DefaultBodyLimit::max(
            mchub_models::MAX_SCREENSHOT_BYTES + 4096,
        ));

    let static_fallback = Router::new()
        .fallback(spa_fallback)
        .layer(
            CompressionLayer::new()
                .gzip(true)
                .br(true)
                .quality(tower_http::CompressionLevel::Fastest),
        )
        .with_state(Arc::clone(&state));

    let routes = Router::new()
        .route("/metrics", get(metrics::metrics_handler))
        .nest("/api/hub", hub_api)
        .merge(screenshot_routes)
        .fallback_service(static_fallback);
    with_server_layers(routes, state)
}

/// Wraps every route in the layers all responses go through.
fn with_server_layers(routes: Router<Arc<AppState>>, state: Arc<AppState>) -> Router {
    let strict_csp = HeaderValue::from_str(&build_strict_csp(state.config.public_origin.as_deref()))
        .unwrap_or_else(|_| {
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self'; connect-src 'self'; frame-src 'none'; frame-ancestors 'none'; manifest-src 'self'; worker-src 'self'; base-uri 'self'; object-src 'none'; form-action 'self'",
            )
        });

    routes
        // Innermost, so the `500` for a crashed handler still gets its headers, log line and metrics.
        .layer(CatchPanicLayer::custom(supervisor::crashed_request))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            strip_untrusted_proxy_headers_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            strict_csp,
            security_headers_middleware,
        ))
        .layer(tower_http::trace::TraceLayer::new_for_http())
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            metrics::request_id_and_metrics_middleware,
        ))
        .with_state(state)
}

async fn health_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    Json(serde_json::json!({
        "status": "ok",
        "demo_mode": state.config.demo_mode,
    }))
}

async fn ready_handler(State(state): State<Arc<AppState>>) -> impl IntoResponse {
    let db = state.db.clone();
    let db_check = tokio::task::spawn_blocking(move || db.ping())
        .await
        .map_err(|e| format!("blocking task failed: {e}"))
        .and_then(|res| res.map_err(|e| format!("{e}")));

    let index_path = state.config.dist_dir.join("index.html");
    let frontend_ok = tokio::fs::metadata(&index_path)
        .await
        .is_ok_and(|m| m.is_file());

    let mut reasons = Vec::new();
    let db_status = match db_check {
        Ok(()) => "ok".to_string(),
        Err(err) => {
            tracing::warn!(error = %err, "Readiness database check failed");
            reasons.push("database unavailable".to_string());
            "error".to_string()
        }
    };
    let frontend_status = if frontend_ok {
        "ok".to_string()
    } else {
        reasons.push("frontend bundle dist/index.html is missing".to_string());
        "missing dist/index.html".to_string()
    };

    if reasons.is_empty() {
        (
            StatusCode::OK,
            Json(serde_json::json!({
                "status": "ready",
                "checks": {
                    "database": db_status,
                    "frontend": frontend_status,
                }
            })),
        )
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(serde_json::json!({
                "status": "not_ready",
                "reason": reasons.join("; "),
                "checks": {
                    "database": db_status,
                    "frontend": frontend_status,
                }
            })),
        )
    }
}

async fn config_handler(State(state): State<Arc<AppState>>) -> Json<PublicConfig> {
    Json(state.config.public_config())
}

async fn image_conditional_headers_middleware(req: Request, next: Next) -> Response {
    if *req.method() == Method::GET {
        let path = req
            .extensions()
            .get::<axum::extract::OriginalUri>()
            .map(|u| u.0.path())
            .unwrap_or_else(|| req.uri().path());
        if path.starts_with("/api/hub/media/image/") || path.starts_with("/media/image/") {
            let cond = jellyfin::ConditionalImageHeaders::from_headers(req.headers());
            if !cond.is_empty() {
                return jellyfin::IMAGE_CONDITIONAL_HEADERS
                    .scope(cond, next.run(req))
                    .await;
            }
        }
    }
    next.run(req).await
}

async fn strip_untrusted_proxy_headers_middleware(
    State(state): State<Arc<AppState>>,
    mut req: Request,
    next: Next,
) -> Response {
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|c| c.0);
    if !state.config.is_trusted_proxy(peer) {
        let headers = req.headers_mut();
        headers.remove("x-forwarded-for");
        headers.remove("x-real-ip");
        headers.remove("x-forwarded-proto");
        headers.remove("x-forwarded-host");
        headers.remove("forwarded");
    }
    next.run(req).await
}

async fn security_headers_middleware(
    State(strict_csp): State<HeaderValue>,
    req: Request,
    next: Next,
) -> Response {
    let mut resp = next.run(req).await;
    let headers = resp.headers_mut();

    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("same-origin"),
    );
    headers.insert(
        HeaderName::from_static("permissions-policy"),
        HeaderValue::from_static("camera=(), microphone=(), geolocation=()"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
        headers.insert(header::CONTENT_SECURITY_POLICY, strict_csp);
    }

    resp
}

async fn spa_fallback(State(state): State<Arc<AppState>>, req: Request) -> Response {
    let method = req.method().clone();
    let path = req.uri().path().to_string();

    if path == "/api" || path.starts_with("/api/") {
        return ApiError::NotFound("API endpoint not found".into()).into_response();
    }

    if method != Method::GET && method != Method::HEAD {
        return StatusCode::METHOD_NOT_ALLOWED.into_response();
    }

    let fallback_canonical;
    let canonical_dist: &Path = match state.canonical_dist_dir.as_deref() {
        Some(dir) => dir,
        None => {
            let Ok(dir) = tokio::fs::canonicalize(&state.config.dist_dir).await else {
                return (StatusCode::NOT_FOUND, "Not found").into_response();
            };
            fallback_canonical = dir;
            &fallback_canonical
        }
    };

    let head_only = method == Method::HEAD;

    let Some(rel_path) = sanitize_relative_path(&path) else {
        return (StatusCode::BAD_REQUEST, "Invalid path").into_response();
    };

    if !rel_path.as_os_str().is_empty() {
        let candidate = canonical_dist.join(&rel_path);
        if let Some(resp) =
            try_serve_contained_file(canonical_dist, &candidate, req.headers(), head_only).await
        {
            return resp;
        }

        let is_spa_route_prefix = path == "/youtube"
            || path.starts_with("/youtube/")
            || path == "/music"
            || path.starts_with("/music/")
            || path.starts_with("/@")
            || path.starts_with("/shorts/")
            || path.starts_with("/channel/")
            || path.starts_with("/feed/")
            || path == "/playlist"
            || path == "/results";
        let has_extension = !is_spa_route_prefix
            && rel_path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|name| name.contains('.'));
        if has_extension {
            return (StatusCode::NOT_FOUND, "Asset not found").into_response();
        }
    }

    let index_candidate = canonical_dist.join("index.html");
    if let Some(resp) =
        try_serve_contained_file(canonical_dist, &index_candidate, req.headers(), head_only).await
    {
        return resp;
    }

    (StatusCode::NOT_FOUND, "Frontend bundle not built").into_response()
}

fn sanitize_relative_path(uri_path: &str) -> Option<PathBuf> {
    let trimmed = uri_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Some(PathBuf::new());
    }

    let mut out = PathBuf::new();
    for raw_seg in trimmed.split('/') {
        if raw_seg.is_empty() {
            continue;
        }
        let decoded = urlencoding::decode(raw_seg).ok()?;
        let seg = decoded.as_ref();
        if seg == "."
            || seg == ".."
            || seg.contains('/')
            || seg.contains('\\')
            || seg.contains('\0')
        {
            return None;
        }
        out.push(seg);
    }

    Some(out)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PrecompressedEncoding {
    Brotli,
    Gzip,
}

impl PrecompressedEncoding {
    fn extension_suffix(self) -> &'static str {
        match self {
            Self::Brotli => ".br",
            Self::Gzip => ".gz",
        }
    }

    fn header_value(self) -> &'static str {
        match self {
            Self::Brotli => "br",
            Self::Gzip => "gzip",
        }
    }

    fn etag_suffix(self) -> &'static str {
        match self {
            Self::Brotli => "-br",
            Self::Gzip => "-gz",
        }
    }
}

fn parse_encoding_qvalue(params: std::str::Split<'_, char>) -> Option<f32> {
    let mut q: f32 = 1.0;
    for param in params {
        let trimmed = param.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some((key, val)) = trimmed.split_once('=') {
            if key.trim().eq_ignore_ascii_case("q") {
                let parsed = val.trim().parse::<f32>().ok()?;
                if !parsed.is_finite() || !(0.0..=1.0).contains(&parsed) {
                    return None;
                }
                q = parsed;
            }
        }
    }
    Some(q)
}

fn negotiate_precompressed_encodings(headers: &HeaderMap) -> Vec<PrecompressedEncoding> {
    let mut br_q: Option<f32> = None;
    let mut gzip_q: Option<f32> = None;

    for value in headers.get_all(header::ACCEPT_ENCODING) {
        let Ok(raw) = value.to_str() else {
            continue;
        };
        for part in raw.split(',') {
            let mut segments = part.split(';');
            let Some(coding) = segments.next().map(str::trim) else {
                continue;
            };
            let target = if coding.eq_ignore_ascii_case("br") {
                &mut br_q
            } else if coding.eq_ignore_ascii_case("gzip") {
                &mut gzip_q
            } else {
                continue;
            };
            let Some(q) = parse_encoding_qvalue(segments) else {
                continue;
            };
            *target = Some(q);
        }
    }

    match (br_q.filter(|&q| q > 0.0), gzip_q.filter(|&q| q > 0.0)) {
        (Some(bq), Some(gq)) if bq >= gq => {
            vec![PrecompressedEncoding::Brotli, PrecompressedEncoding::Gzip]
        }
        (Some(_), Some(_)) => {
            vec![PrecompressedEncoding::Gzip, PrecompressedEncoding::Brotli]
        }
        (Some(_), None) => vec![PrecompressedEncoding::Brotli],
        (None, Some(_)) => vec![PrecompressedEncoding::Gzip],
        (None, None) => Vec::new(),
    }
}

fn is_compressible_extension(ext: Option<&str>) -> bool {
    !matches!(
        ext,
        Some(
            "woff2"
                | "woff"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "ico"
                | "avif"
                | "br"
                | "gz"
                | "zip"
        )
    )
}

async fn resolve_precompressed_sidecar(
    canonical_dist: &Path,
    canonical_file: &Path,
    preferred: &[PrecompressedEncoding],
) -> Option<(PathBuf, Metadata, PrecompressedEncoding)> {
    for &encoding in preferred {
        let mut sidecar_os = OsString::from(canonical_file.as_os_str());
        sidecar_os.push(encoding.extension_suffix());
        let sidecar_path = PathBuf::from(sidecar_os);
        let Ok(sidecar_canonical) = tokio::fs::canonicalize(&sidecar_path).await else {
            continue;
        };
        if !sidecar_canonical.starts_with(canonical_dist) {
            continue;
        }
        let Ok(sidecar_meta) = tokio::fs::metadata(&sidecar_canonical).await else {
            continue;
        };
        if sidecar_meta.is_file() && sidecar_meta.len() > 0 {
            return Some((sidecar_canonical, sidecar_meta, encoding));
        }
    }
    None
}

fn build_weak_etag(meta: &Metadata, encoding: Option<PrecompressedEncoding>) -> String {
    let (secs, nanos) = meta
        .modified()
        .ok()
        .and_then(|mtime| mtime.duration_since(UNIX_EPOCH).ok())
        .map(|dur| (dur.as_secs(), dur.subsec_nanos()))
        .unwrap_or((0, 0));
    let suffix = encoding.map_or("", PrecompressedEncoding::etag_suffix);
    format!("W/\"{:x}-{secs:x}-{nanos:x}{suffix}\"", meta.len())
}

fn strip_weak_prefix(tag: &str) -> Option<&str> {
    let opaque = tag.strip_prefix("W/").unwrap_or(tag);
    if opaque.len() >= 2 && opaque.starts_with('"') && opaque.ends_with('"') {
        Some(opaque)
    } else {
        None
    }
}

fn etag_matches_if_none_match(header_value: &str, current_etag: &str) -> bool {
    let trimmed = header_value.trim();
    if trimmed == "*" {
        return true;
    }
    let Some(current_opaque) = strip_weak_prefix(current_etag.trim()) else {
        return false;
    };

    let mut in_quotes = false;
    let mut start = 0;
    for (idx, ch) in trimmed.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                let candidate = trimmed[start..idx].trim();
                if strip_weak_prefix(candidate) == Some(current_opaque) {
                    return true;
                }
                start = idx + 1;
            }
            _ => {}
        }
    }

    if in_quotes {
        return false;
    }
    strip_weak_prefix(trimmed[start..].trim()) == Some(current_opaque)
}

fn file_body_stream(file: tokio::fs::File) -> Body {
    let state = (file, BytesMut::with_capacity(STATIC_STREAM_CHUNK_BYTES));
    let stream = futures::stream::try_unfold(state, |(mut file, mut buf)| async move {
        if buf.capacity() == 0 {
            buf.reserve(STATIC_STREAM_CHUNK_BYTES);
        }
        let read = file.read_buf(&mut buf).await?;
        if read == 0 {
            Ok::<_, std::io::Error>(None)
        } else {
            let chunk: Bytes = buf.split().freeze();
            Ok(Some((chunk, (file, buf))))
        }
    });
    Body::from_stream(stream)
}

async fn try_serve_contained_file(
    canonical_dist: &Path,
    candidate: &Path,
    req_headers: &HeaderMap,
    head_only: bool,
) -> Option<Response> {
    let canonical_file = tokio::fs::canonicalize(candidate).await.ok()?;
    if !canonical_file.starts_with(canonical_dist) {
        return None;
    }
    let base_meta = tokio::fs::metadata(&canonical_file).await.ok()?;
    if !base_meta.is_file() {
        return None;
    }

    let mime = mime_guess::from_path(&canonical_file).first_or_octet_stream();
    let ext = canonical_file
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase);
    let file_name = canonical_file
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let is_html = ext.as_deref() == Some("html");
    let is_sw = file_name == "sw.js";
    let is_manifest = ext.as_deref() == Some("webmanifest");
    let is_player_vendor = canonical_file
        .strip_prefix(canonical_dist)
        .ok()
        .is_some_and(|rel| {
            let mut comps = rel.components();
            matches!(
                (comps.next(), comps.next()),
                (
                    Some(std::path::Component::Normal(a)),
                    Some(std::path::Component::Normal(b)),
                ) if a == "player" && b == "vendor"
            )
        });
    // `/snippets/<crate>-<hash>/js/*.js` are the JavaScript bridges. The folder hash is made from
    // the crate name and version, not from the content. `scripts/finalize_dist.py` appends a
    // content hash to each bridge filename so browsers can cache it as immutable; any unhashed
    // bridge file must still revalidate every time (`no-cache`) so an update cannot serve a stale
    // copy.
    let is_unhashed_bridge = canonical_file
        .strip_prefix(canonical_dist)
        .is_ok_and(|rel| rel.starts_with("snippets"))
        && !is_trunk_hashed_asset(file_name);
    let is_no_cache_asset =
        is_html || is_sw || is_manifest || is_unhashed_bridge || file_name == "pwa-register.js";
    let is_compressible = is_compressible_extension(ext.as_deref());

    let cache_control = if is_no_cache_asset {
        "no-cache"
    } else if is_player_vendor || is_trunk_hashed_asset(file_name) {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=3600"
    };

    let content_type = if is_html {
        "text/html; charset=utf-8".to_string()
    } else if is_sw {
        "application/javascript; charset=utf-8".to_string()
    } else if is_manifest {
        "application/manifest+json; charset=utf-8".to_string()
    } else if matches!(ext.as_deref(), Some("mjs" | "js")) {
        "text/javascript".to_string()
    } else if ext.as_deref() == Some("wasm") {
        "application/wasm".to_string()
    } else if ext.as_deref() == Some("woff2") {
        "font/woff2".to_string()
    } else {
        mime.essence_str().to_string()
    };

    let (serve_path, stat_meta, selected_encoding) = if is_compressible {
        let preferred = negotiate_precompressed_encodings(req_headers);
        if let Some((path, sidecar_meta, encoding)) =
            resolve_precompressed_sidecar(canonical_dist, &canonical_file, &preferred).await
        {
            (path, sidecar_meta, Some(encoding))
        } else {
            (canonical_file, base_meta, None)
        }
    } else {
        (canonical_file, base_meta, None)
    };

    // Check conditional If-None-Match BEFORE calling File::open so 304 responses avoid opening
    // the file descriptor altogether.
    let stat_etag = build_weak_etag(&stat_meta, selected_encoding);
    let not_modified = req_headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .any(|v| etag_matches_if_none_match(v, &stat_etag));

    if not_modified {
        let mut builder = Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(header::ETAG, stat_etag)
            .header(header::CACHE_CONTROL, cache_control);

        if is_compressible {
            builder = builder.header(header::VARY, "Accept-Encoding");
        }
        if let Some(encoding) = selected_encoding {
            builder = builder.header(header::CONTENT_ENCODING, encoding.header_value());
        }
        if is_sw {
            builder = builder.header("Service-Worker-Allowed", "/");
        }

        return builder.body(Body::empty()).ok();
    }

    if head_only {
        let mut builder = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CACHE_CONTROL, cache_control)
            .header(header::ETAG, stat_etag)
            .header(header::CONTENT_LENGTH, stat_meta.len());

        if is_compressible {
            builder = builder.header(header::VARY, "Accept-Encoding");
        }
        if let Some(encoding) = selected_encoding {
            builder = builder.header(header::CONTENT_ENCODING, encoding.header_value());
        }
        if is_sw {
            builder = builder.header("Service-Worker-Allowed", "/");
        }

        return builder.body(Body::empty()).ok();
    }

    let serve_file = tokio::fs::File::open(&serve_path).await.ok()?;
    let open_meta = serve_file.metadata().await.ok()?;
    if !open_meta.is_file() {
        return None;
    }
    let etag = build_weak_etag(&open_meta, selected_encoding);
    let body = file_body_stream(serve_file);

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control)
        .header(header::ETAG, etag)
        .header(header::CONTENT_LENGTH, open_meta.len());

    if is_compressible {
        builder = builder.header(header::VARY, "Accept-Encoding");
    }
    if let Some(encoding) = selected_encoding {
        builder = builder.header(header::CONTENT_ENCODING, encoding.header_value());
    }
    if is_sw {
        builder = builder.header("Service-Worker-Allowed", "/");
    }

    builder.body(body).ok()
}

/// Returns true for content-hashed static bundles produced by Trunk and `finalize_dist.py`
/// (e.g. `mchub-web-0123456789abcdef.js`, `mchub-web-0123456789abcdef_bg.wasm`,
/// `mchub-0123456789abcdef.css`, `boot-0123456789abcdef.js`).
fn is_trunk_hashed_asset(file_name: &str) -> bool {
    let Some((stem, ext)) = file_name.rsplit_once('.') else {
        return false;
    };
    let ext_lower = ext.to_ascii_lowercase();
    if !matches!(ext_lower.as_str(), "js" | "wasm" | "css") {
        return false;
    }
    let stem = if ext_lower == "wasm" {
        stem.strip_suffix("_bg").unwrap_or(stem)
    } else {
        stem
    };
    let Some((prefix, hash)) = stem.rsplit_once('-') else {
        return false;
    };
    !prefix.is_empty()
        && (16..=64).contains(&hash.len())
        && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    #[tokio::test]
    async fn crashed_handler_answers_500_and_the_next_request_works() {
        use tower::ServiceExt;

        async fn boom() -> &'static str {
            panic!("boom")
        }
        let dir = tempfile::tempdir().expect("tempdir");
        let config = config::Config::default_for_tests(
            "127.0.0.1:0".parse().expect("addr"),
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
        );
        let state = AppState::new(config).expect("state");
        let routes = Router::new()
            .route("/boom", get(boom))
            .route("/health", get(health_handler));
        let app = with_server_layers(routes, state);
        let request = |path: &str| {
            Request::builder()
                .uri(path)
                .body(Body::empty())
                .expect("request")
        };

        let resp = app.clone().oneshot(request("/boom")).await.expect("reply");
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(resp.headers().contains_key("x-request-id"));
        assert!(resp.headers().contains_key(header::CONTENT_SECURITY_POLICY));
        let body = axum::body::to_bytes(resp.into_body(), 4096)
            .await
            .expect("body");
        let error: mchub_models::ApiErrorResponse = serde_json::from_slice(&body).expect("json");
        assert_eq!(error.error, "Internal server error");

        let resp = app.oneshot(request("/health")).await.expect("reply");
        assert_eq!(resp.status(), StatusCode::OK);
    }

    fn headers_with_accept_encoding(values: &[&str]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for value in values {
            headers.append(
                header::ACCEPT_ENCODING,
                HeaderValue::from_str(value).expect("valid header value"),
            );
        }
        headers
    }

    #[test]
    fn negotiate_precompressed_encodings_respects_preference_and_weights() {
        assert_eq!(
            negotiate_precompressed_encodings(&headers_with_accept_encoding(&[
                "gzip, deflate, br"
            ])),
            vec![PrecompressedEncoding::Brotli, PrecompressedEncoding::Gzip]
        );
        assert_eq!(
            negotiate_precompressed_encodings(&headers_with_accept_encoding(&[
                "br;q=0.8, gzip;q=0.8"
            ])),
            vec![PrecompressedEncoding::Brotli, PrecompressedEncoding::Gzip]
        );
        assert_eq!(
            negotiate_precompressed_encodings(&headers_with_accept_encoding(&[
                "br;q=0.5, gzip;q=0.9"
            ])),
            vec![PrecompressedEncoding::Gzip, PrecompressedEncoding::Brotli]
        );
        assert_eq!(
            negotiate_precompressed_encodings(&headers_with_accept_encoding(&["br;q=0, gzip"])),
            vec![PrecompressedEncoding::Gzip]
        );
        assert_eq!(
            negotiate_precompressed_encodings(&headers_with_accept_encoding(&[
                "br;q=0.0, gzip;q=0"
            ])),
            Vec::new()
        );
        assert_eq!(
            negotiate_precompressed_encodings(&headers_with_accept_encoding(&[
                "br;q=invalid, gzip;q=1.5, GZIP; q=0.6"
            ])),
            vec![PrecompressedEncoding::Gzip]
        );
        assert_eq!(
            negotiate_precompressed_encodings(&HeaderMap::new()),
            Vec::new()
        );
    }

    #[test]
    fn etag_matches_if_none_match_handles_rfc9110_weak_comparison() {
        let current = "W/\"400-65000000-12ab-br\"";
        assert!(etag_matches_if_none_match("*", current));
        assert!(etag_matches_if_none_match(" * ", current));
        assert!(etag_matches_if_none_match(current, current));
        assert!(etag_matches_if_none_match(
            "\"400-65000000-12ab-br\"",
            current
        ));
        assert!(etag_matches_if_none_match(
            "\"other\", W/\"400-65000000-12ab-br\", \"tail\"",
            current
        ));
        assert!(etag_matches_if_none_match(
            "\"has,comma\", W/\"400-65000000-12ab-br\"",
            current
        ));
        assert!(etag_matches_if_none_match(
            "\"has,comma\", \"other\"",
            "W/\"has,comma\""
        ));
        assert!(!etag_matches_if_none_match(
            "W/\"400-65000000-12ab-gz\"",
            current
        ));
        assert!(!etag_matches_if_none_match(
            "W/\"400-65000000-12ab\"",
            current
        ));
        assert!(!etag_matches_if_none_match(
            "w/\"400-65000000-12ab-br\"",
            current
        ));
        assert!(!etag_matches_if_none_match("\"different\"", current));
        assert!(!etag_matches_if_none_match("", current));
        assert!(!etag_matches_if_none_match("\"unterminated", current));
    }

    #[test]
    fn build_weak_etag_encodes_length_and_representation_suffix() {
        let file = NamedTempFile::new().expect("create temp file");
        std::fs::write(file.path(), b"hello mchub static asset").expect("write temp file");
        let meta = std::fs::metadata(file.path()).expect("read temp metadata");

        let identity = build_weak_etag(&meta, None);
        let brotli = build_weak_etag(&meta, Some(PrecompressedEncoding::Brotli));
        let gzip = build_weak_etag(&meta, Some(PrecompressedEncoding::Gzip));

        let expected_prefix = format!("W/\"{:x}-", meta.len());
        assert!(identity.starts_with(&expected_prefix));
        let stem = identity.strip_suffix('"').expect("closing quote");
        assert_eq!(brotli, format!("{stem}-br\""));
        assert_eq!(gzip, format!("{stem}-gz\""));
        assert_ne!(identity, brotli);
        assert_ne!(brotli, gzip);
    }
}
