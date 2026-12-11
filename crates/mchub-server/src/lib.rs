pub mod account;
pub mod admin;
pub mod announcements;
pub mod attachments;
pub mod auth;
pub mod backup;
pub mod chat;
pub mod config;
pub mod crypto;
pub mod db;
pub mod error;
pub mod ingest;
pub mod issues;
pub mod jellyfin;
pub mod media;
pub mod moderation;
pub mod notifications;
pub mod player;
pub mod seerr;
pub mod state;
pub mod sync;
pub mod upcoming;
pub mod webhooks;

use crate::error::ApiError;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Request, State};
use axum::http::{header, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{any, get, post};
use axum::{Json, Router};
use mchub_models::PublicConfig;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tower_http::compression::CompressionLayer;

const HUB_MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const SEERR_PROXY_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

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
        "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self'; connect-src {connect_src}; frame-src 'self'; frame-ancestors 'none'; manifest-src 'self'; worker-src 'self'; base-uri 'self'; object-src 'none'; form-action 'self'"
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
        .nest("/chat", chat::api_router())
        .route("/ws", get(chat::ws_handler))
        .nest("/sync", sync::api_router())
        .nest("/issues", issues::api_router())
        .nest("/announcements", announcements::api_router())
        .nest("/notifications", notifications::api_router())
        .nest("/account", account::api_router())
        .nest("/admin", admin::api_router())
        .route(
            "/webhooks/seerr",
            post(notifications::seerr_webhook_handler),
        )
        .route(
            "/webhooks/just-added",
            post(ingest::just_added_webhook_handler),
        )
        .layer(DefaultBodyLimit::max(HUB_MAX_BODY_BYTES));

    let screenshot_routes = Router::new()
        .route(
            "/api/hub/issues/{id}/screenshot",
            axum::routing::get(issues::get_screenshot)
                .post(issues::upload_screenshot)
                .delete(issues::delete_screenshot),
        )
        .layer(DefaultBodyLimit::max(
            mchub_models::MAX_SCREENSHOT_BYTES + 4096,
        ));

    let seerr_proxy = Router::new()
        .route("/seerr-proxy", any(seerr::proxy_root))
        .route("/seerr-proxy/", any(seerr::proxy_root))
        .route("/seerr-proxy/{*path}", any(seerr::proxy_subpath))
        .route("/_next/{*path}", any(seerr::root_passthrough))
        .route("/api/v1/{*path}", any(seerr::root_passthrough))
        .route("/imageproxy/{*path}", any(seerr::root_passthrough))
        .route("/avatarproxy/{*path}", any(seerr::root_passthrough))
        .route("/images/{*path}", any(seerr::root_passthrough))
        .layer(DefaultBodyLimit::max(SEERR_PROXY_MAX_BODY_BYTES));

    let strict_csp = HeaderValue::from_str(&build_strict_csp(state.config.public_origin.as_deref()))
        .unwrap_or_else(|_| {
            HeaderValue::from_static(
                "default-src 'self'; script-src 'self' 'wasm-unsafe-eval'; style-src 'self'; img-src 'self' data: blob:; media-src 'self' blob:; font-src 'self'; connect-src 'self'; frame-src 'self'; frame-ancestors 'none'; manifest-src 'self'; worker-src 'self'; base-uri 'self'; object-src 'none'; form-action 'self'",
            )
        });

    let static_fallback = Router::new()
        .fallback(spa_fallback)
        .layer(CompressionLayer::new().gzip(true).br(true))
        .with_state(Arc::clone(&state));

    Router::new()
        .nest("/api/hub", hub_api)
        .merge(screenshot_routes)
        .merge(seerr_proxy)
        .fallback_service(static_fallback)
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state),
            strip_untrusted_proxy_headers_middleware,
        ))
        .layer(middleware::from_fn_with_state(
            strict_csp,
            security_headers_middleware,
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
            reasons.push(format!("database unavailable: {err}"));
            format!("error: {err}")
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

fn is_seerr_route(path: &str) -> bool {
    path == "/seerr-proxy"
        || path.starts_with("/seerr-proxy/")
        || path.starts_with("/_next/")
        || path.starts_with("/api/v1/")
        || path.starts_with("/imageproxy/")
        || path.starts_with("/avatarproxy/")
        || path.starts_with("/images/")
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
    let seerr_route = is_seerr_route(req.uri().path());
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

    if !seerr_route {
        headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
        if !headers.contains_key(header::CONTENT_SECURITY_POLICY) {
            headers.insert(header::CONTENT_SECURITY_POLICY, strict_csp);
        }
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

    let Ok(canonical_dist) = tokio::fs::canonicalize(&state.config.dist_dir).await else {
        return (StatusCode::NOT_FOUND, "Not found").into_response();
    };

    let head_only = method == Method::HEAD;

    let Some(rel_path) = sanitize_relative_path(&path) else {
        return (StatusCode::BAD_REQUEST, "Invalid path").into_response();
    };

    if !rel_path.as_os_str().is_empty() {
        let candidate = canonical_dist.join(&rel_path);
        if let Some(resp) = try_serve_contained_file(&canonical_dist, &candidate, head_only).await {
            return resp;
        }

        let has_extension = rel_path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| name.contains('.'));
        if has_extension {
            return (StatusCode::NOT_FOUND, "Asset not found").into_response();
        }
    }

    let index_candidate = canonical_dist.join("index.html");
    if let Some(resp) = try_serve_contained_file(&canonical_dist, &index_candidate, head_only).await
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

async fn try_serve_contained_file(
    canonical_dist: &Path,
    candidate: &Path,
    head_only: bool,
) -> Option<Response> {
    let canonical_file = tokio::fs::canonicalize(candidate).await.ok()?;
    if !canonical_file.starts_with(canonical_dist) {
        return None;
    }
    let meta = tokio::fs::metadata(&canonical_file).await.ok()?;
    if !meta.is_file() {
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
    let is_no_cache_asset = is_html
        || is_sw
        || is_manifest
        || file_name == "pwa-register.js"
        || file_name == "seerr-bridge.js";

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

    let body = if head_only {
        Body::empty()
    } else {
        let bytes = tokio::fs::read(&canonical_file).await.ok()?;
        Body::from(bytes)
    };

    let mut builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CACHE_CONTROL, cache_control);

    if is_sw {
        builder = builder.header("Service-Worker-Allowed", "/");
    }

    if head_only {
        builder = builder.header(header::CONTENT_LENGTH, meta.len());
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
