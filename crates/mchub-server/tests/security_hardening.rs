use axum::extract::State as AxumState;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use axum::{Json, Router};
use base64::Engine as _;
use mchub_models::{LoginRequest, SeerrAuthType, SeerrConnectRequest};
use mchub_server::attachments::sanitize_screenshot;
use mchub_server::auth::{self, AuthUser};
use mchub_server::build_router;
use mchub_server::config::Config;
use mchub_server::crypto::Crypto;
use mchub_server::jellyfin::JellyfinAuthResult;
use mchub_server::seerr::SeerrAuthOutcome;
use mchub_server::state::AppState;
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::net::TcpListener;

struct TestServer {
    addr: SocketAddr,
    origin: String,
    state: Arc<AppState>,
    _temp: TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

async fn spawn_server<F>(demo_mode: bool, customize: F) -> TestServer
where
    F: FnOnce(&mut Config),
{
    let temp = TempDir::new().expect("create tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&dist_dir).expect("create dist dir");
    std::fs::write(
        dist_dir.join("index.html"),
        "<!doctype html><html><head><title>McHub</title></head><body></body></html>",
    )
    .expect("write index.html");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("local addr");
    let origin = format!("http://{addr}");

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_url = origin.clone();
    config.public_origin = Some(origin.clone());
    config.demo_mode = demo_mode;
    customize(&mut config);

    let state = AppState::new(config).expect("init AppState");
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve test server");
    });

    TestServer {
        addr,
        origin,
        state,
        _temp: temp,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client")
}

async fn login_cookie(
    client: &reqwest::Client,
    srv: &TestServer,
    username: &str,
    password: &str,
) -> (String, serde_json::Value) {
    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({ "username": username, "password": password }))
        .send()
        .await
        .expect("login request");
    assert_eq!(resp.status(), StatusCode::OK, "login failed for {username}");
    let cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .find_map(|v| v.to_str().ok())
        .and_then(|s| s.split(';').next())
        .expect("session cookie")
        .to_string();
    let body: serde_json::Value = resp.json().await.expect("login json");
    (cookie, body)
}

#[tokio::test]
async fn s01_login_rate_limiter_isolated_and_immune_to_eviction_flush() {
    let srv = spawn_server(true, |_| {}).await;
    let client = http_client();

    // Exhaust per-(ip, account) login window (10 attempts) on admin.
    for _ in 0..10 {
        let resp = client
            .post(srv.url("/api/hub/auth/login"))
            .header("Origin", &srv.origin)
            .json(&serde_json::json!({ "username": "admin", "password": "wrong" }))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    // 11th attempt must be 429.
    let blocked = client
        .post(srv.url("/api/hub/auth/login"))
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({ "username": "admin", "password": "wrong" }))
        .send()
        .await
        .unwrap();
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);

    // Spray distinct usernames from the same IP; should hit per-IP limit and NOT evict admin.
    let mut saw_429_spray = false;
    for i in 0..30 {
        let resp = client
            .post(srv.url("/api/hub/auth/login"))
            .header("Origin", &srv.origin)
            .json(&serde_json::json!({ "username": format!("spray{i}"), "password": "x" }))
            .send()
            .await
            .unwrap();
        if resp.status() == StatusCode::TOO_MANY_REQUESTS {
            saw_429_spray = true;
            break;
        }
    }
    assert!(saw_429_spray, "single-IP spray must hit per-IP rate limit");

    // Admin remains locked out.
    let still_blocked = client
        .post(srv.url("/api/hub/auth/login"))
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({ "username": "admin", "password": "admin" }))
        .send()
        .await
        .unwrap();
    assert_eq!(still_blocked.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn s06_trusted_proxy_cidr_enforced_and_rightmost_hops_used() {
    // 1) Unit-level checks on client_ip_key & request_is_secure_for_peer
    let mut cfg = Config::default_for_tests(
        "127.0.0.1:8080".parse().unwrap(),
        std::path::PathBuf::from("/tmp/d"),
        std::path::PathBuf::from("/tmp/s"),
    );
    cfg.trust_proxy = true;
    // Default trusted_proxies = [127.0.0.0/8, ::1/128]
    let trusted_peer: SocketAddr = "127.0.0.1:45678".parse().unwrap();
    let untrusted_peer: SocketAddr = "203.0.113.50:45678".parse().unwrap();

    let mut headers = HeaderMap::new();
    headers.insert(
        "x-forwarded-for",
        "198.51.100.1, 203.0.113.9, 127.0.0.2".parse().unwrap(),
    );
    headers.insert("x-real-ip", "not-an-ip".parse().unwrap());
    headers.insert("x-forwarded-proto", "http, https".parse().unwrap());

    // Trusted peer picks right-most untrusted XFF hop and right-most X-Forwarded-Proto.
    assert_eq!(
        auth::client_ip_key(&cfg, &headers, Some(trusted_peer)),
        "203.0.113.9"
    );
    assert!(auth::request_is_secure_for_peer(
        &cfg,
        &headers,
        Some(trusted_peer)
    ));

    // Untrusted peer ignores all forwarded headers.
    assert_eq!(
        auth::client_ip_key(&cfg, &headers, Some(untrusted_peer)),
        "203.0.113.50"
    );
    assert!(!auth::request_is_secure_for_peer(
        &cfg,
        &headers,
        Some(untrusted_peer)
    ));

    // 2) End-to-end HTTP test: trust_proxy=true with trusted_proxies=[10.0.0.0/8] rejects
    //    forwarded headers from 127.0.0.1 (peer outside CIDR).
    let srv = spawn_server(true, |c| {
        c.trust_proxy = true;
        c.trusted_proxies = vec!["10.0.0.0/8".parse().unwrap()];
    })
    .await;
    let client = http_client();
    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header("Origin", &srv.origin)
        .header("X-Forwarded-Proto", "https")
        .header("X-Real-IP", "198.51.100.44")
        .json(&serde_json::json!({ "username": "alex", "password": "demo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let set_cookie = resp
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        !set_cookie.contains("; Secure"),
        "untrusted peer must not be able to force Secure cookie via X-Forwarded-Proto"
    );

    // 3) Trusted loopback proxy with X-Forwarded-Proto: http, https -> Secure cookie set.
    let srv_trusted = spawn_server(true, |c| {
        c.trust_proxy = true;
    })
    .await;
    let resp_trusted = client
        .post(srv_trusted.url("/api/hub/auth/login"))
        .header("Origin", &srv_trusted.origin)
        .header("X-Forwarded-Proto", "http, https")
        .json(&serde_json::json!({ "username": "alex", "password": "demo" }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp_trusted.status(), StatusCode::OK);
    let set_cookie_trusted = resp_trusted
        .headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        set_cookie_trusted.contains("; Secure"),
        "trusted proxy rightmost X-Forwarded-Proto=https must set Secure cookie"
    );
}

#[tokio::test]
async fn s15_s19_demo_guard_live_override_prevention_and_privacy_cleanup() {
    // Non-loopback demo mode must be refused without MCHUB_DEMO_ALLOW_PUBLIC.
    let tmp = TempDir::new().unwrap();
    let mut bad_cfg = Config::default_for_tests(
        "0.0.0.0:8080".parse().unwrap(),
        tmp.path().join("data"),
        tmp.path().join("dist"),
    );
    bad_cfg.demo_mode = true;
    bad_cfg.demo_allow_public = false;
    assert!(AppState::new(bad_cfg).is_err());

    // When both demo_mode=true AND jellyfin_url=Some(...), demo seed must NOT run.
    let srv_live = spawn_server(true, |c| {
        c.jellyfin_url = Some("http://127.0.0.1:1".to_string());
    })
    .await;
    let users = srv_live.state.db.list_users().unwrap();
    assert!(
        users.is_empty(),
        "demo users must not be seeded when JELLYFIN_URL is configured"
    );

    // Pure demo mode must seed only neutral placeholder accounts and hardware-agnostic audit copy.
    let srv_demo = spawn_server(true, |_| {}).await;
    let demo_users = srv_demo.state.db.list_users().unwrap();
    let mut display_names: Vec<&str> = demo_users.iter().map(|u| u.display_name.as_str()).collect();
    display_names.sort_unstable();
    assert_eq!(
        display_names,
        vec!["Alex Rivera", "Sam Chen", "Taylor (Admin)"],
        "demo users must match the exact neutral placeholder set"
    );
    let admin_user = demo_users
        .iter()
        .find(|u| u.username == "admin")
        .expect("demo admin exists");
    assert_eq!(admin_user.display_name, "Taylor (Admin)");

    let audit = srv_demo.state.db.list_audit_entries(50).unwrap();
    assert!(!audit.is_empty(), "demo audit log should be seeded");
    for entry in &audit {
        assert_eq!(
            entry.actor_name, "Taylor (Admin)",
            "seeded audit actor must be the neutral demo admin"
        );
        assert!(
            !entry.summary.to_ascii_lowercase().contains("intel arc"),
            "seeded audit summary must not reference specific host GPU hardware"
        );
    }
}

#[tokio::test]
async fn s04_legacy_sha256_session_decrypts_and_reencrypts_with_hkdf() {
    let passphrase = "legacy-upgrade-test-passphrase-at-least-32-chars";
    let srv = spawn_server(true, |c| {
        c.session_secret = Some(passphrase.to_string());
    })
    .await;
    let client = http_client();
    let (cookie, _) = login_cookie(&client, &srv, "alex", "demo").await;
    let raw_token = cookie.strip_prefix("mchub_session=").unwrap();
    let token_hash = Crypto::hash_token(raw_token);

    // Simulate a legacy v0.1 session blob encrypted with the old unsalted SHA-256 key.
    let mut hasher = Sha256::new();
    hasher.update(b"mchub-session-key-v1:");
    hasher.update(passphrase.as_bytes());
    let mut legacy_key = [0u8; 32];
    legacy_key.copy_from_slice(&hasher.finalize());
    let legacy_crypto = Crypto::from_key_bytes(legacy_key);
    let legacy_blob = legacy_crypto.encrypt_str("demo-token-alex").unwrap();
    srv.state
        .db
        .update_session_jf_token(&token_hash, &legacy_blob)
        .unwrap();

    // Calling /api/hub/auth/me must still succeed AND transparently re-encrypt the DB blob.
    let me = client
        .get(srv.url("/api/hub/auth/me"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);

    let updated_sess = srv.state.db.get_session(&token_hash).unwrap().unwrap();
    let (plain, used_legacy) = srv
        .state
        .crypto
        .decrypt_str_checked(&updated_sess.jf_token_enc)
        .unwrap();
    assert_eq!(plain, "demo-token-alex");
    assert!(
        !used_legacy,
        "legacy ciphertext must be re-encrypted with HKDF primary key"
    );
}

#[tokio::test]
async fn s02_s05_s18_s21_seerr_proxy_canonicalization_redirects_cache_and_errors() {
    // Mock Jellyseerr returning active HTML on imageproxy, a traversal redirect,
    // an API JSON response, and an immutable /_next/static asset.
    let mock_seerr = Router::new()
        .route(
            "/api/v1/auth/jellyfin",
            post(|| async {
                let mut resp = (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "username": "alex",
                        "email": "alex@example.com"
                    })),
                )
                    .into_response();
                resp.headers_mut().insert(
                    header::SET_COOKIE,
                    "connect.sid=mock-sid; Path=/; HttpOnly".parse().unwrap(),
                );
                resp
            }),
        )
        .route(
            "/{*path}",
            get(|req: axum::extract::Request| async move {
                let path = req.uri().path().to_string();
                if path.to_ascii_lowercase().starts_with("/imageproxy/") {
                    return (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                        "<html><head></head><body><script>alert(1)</script></body></html>",
                    )
                        .into_response();
                }
                if path == "/redirect-escape" {
                    return (
                        StatusCode::FOUND,
                        [(header::LOCATION, "/../api/hub/auth/logout")],
                        "",
                    )
                        .into_response();
                }
                if path.starts_with("/_next/static/") {
                    return (
                        StatusCode::OK,
                        [
                            (header::CONTENT_TYPE, "application/javascript"),
                            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
                        ],
                        "console.log('ok');",
                    )
                        .into_response();
                }
                (
                    StatusCode::OK,
                    [
                        (header::CONTENT_TYPE, "application/json"),
                        (header::CACHE_CONTROL, "public, max-age=60"),
                    ],
                    r#"{"user":"alex"}"#,
                )
                    .into_response()
            }),
        );

    let seerr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seerr_addr = seerr_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(seerr_listener, mock_seerr).await.unwrap();
    });

    let srv = spawn_server(true, |c| {
        c.jellyseerr_url = Some(format!("http://{seerr_addr}"));
    })
    .await;
    let client = http_client();
    let (cookie, _) = login_cookie(&client, &srv, "alex", "demo").await;

    // 1. Single-dot segment bypass attempts (raw TCP `/./` and `/%2e/`, plus double-encoded `/%252e/`)
    //    must be rejected with 400 Bad Request.
    for raw_path in [
        "/seerr-proxy/./imageproxy/test",
        "/seerr-proxy/%2e/imageproxy/test",
    ] {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(srv.addr).await.unwrap();
        let raw_req = format!(
            "GET {raw_path} HTTP/1.1\r\nHost: {}\r\nCookie: {cookie}\r\nConnection: close\r\n\r\n",
            srv.addr
        );
        stream.write_all(raw_req.as_bytes()).await.unwrap();
        let mut resp_buf = Vec::new();
        stream.read_to_end(&mut resp_buf).await.unwrap();
        let status_line = String::from_utf8_lossy(&resp_buf)
            .lines()
            .next()
            .unwrap_or("")
            .to_string();
        assert!(
            status_line.contains("400"),
            "raw {raw_path} must return 400, got: {status_line}"
        );
    }

    let dot_double_encoded_resp = client
        .get(srv.url("/seerr-proxy/%252e/imageproxy/test"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(dot_double_encoded_resp.status(), StatusCode::BAD_REQUEST);

    // 2. Mixed-case ImageProxy and percent-encoded %69mageproxy must keep sandbox CSP
    //    and MUST NOT inject /seerr-bridge.js.
    for path in [
        "/seerr-proxy/ImageProxy/test",
        "/seerr-proxy/%69mageproxy/test",
    ] {
        let resp = client
            .get(srv.url(path))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "path {path}");
        let csp = resp
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .unwrap()
            .to_str()
            .unwrap();
        assert_eq!(
            csp, "default-src 'none'; sandbox; frame-ancestors 'self'",
            "path {path} must keep sandbox CSP"
        );
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .unwrap()
                .to_str()
                .unwrap(),
            "private, no-store"
        );
        let body = resp.text().await.unwrap();
        assert!(
            !body.contains("/seerr-bridge.js"),
            "media proxy path {path} must not inject seerr-bridge.js"
        );
    }

    // 3. Upstream redirect escaping /seerr-proxy/ onto /api/hub/* must be blocked (502).
    let redir = client
        .get(srv.url("/seerr-proxy/redirect-escape"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(redir.status(), StatusCode::BAD_GATEWAY);

    // 4. Authenticated /api/v1/* gets private, no-store and tightened CSP.
    let api_resp = client
        .get(srv.url("/seerr-proxy/api/v1/user"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(api_resp.status(), StatusCode::OK);
    assert_eq!(
        api_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .unwrap()
            .to_str()
            .unwrap(),
        "private, no-store"
    );
    let api_csp = api_resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(api_csp.contains("connect-src 'self'"));

    // 5. Immutable /_next/static/* preserves upstream immutable cache header.
    let static_resp = client
        .get(srv.url("/_next/static/app.js"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(static_resp.status(), StatusCode::OK);
    assert!(static_resp
        .headers()
        .get(header::CACHE_CONTROL)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("immutable"));

    // 6. S-18: Internal Jellyseerr URL is not leaked in connect error responses.
    let srv_down = spawn_server(true, |c| {
        c.jellyseerr_url = Some("http://127.0.0.1:1/internal-seerr-path".to_string());
    })
    .await;
    let (cookie2, _) = login_cookie(&client, &srv_down, "alex", "demo").await;
    let fail_connect = client
        .post(srv_down.url("/api/hub/seerr/connect"))
        .header("Origin", &srv_down.origin)
        .header(header::COOKIE, &cookie2)
        .json(&serde_json::json!({
            "username": "alex",
            "password": "pw",
            "auth_type": "jellyfin"
        }))
        .send()
        .await
        .unwrap();
    let err_text = fail_connect.text().await.unwrap();
    assert!(
        !err_text.contains("internal-seerr-path") && !err_text.contains("127.0.0.1:1"),
        "internal Jellyseerr URL must not leak in error: {err_text}"
    );
}

#[tokio::test]
async fn seerr_proxy_keeps_turbopack_next_chunks_unprefixed_and_serves_root_passthrough() {
    let chunk_path = "/_next/static/chunks/turbopack-2c3mg3r-05n1w.js";
    let chunk_body = "globalThis.TURBOPACK = globalThis.TURBOPACK || [];";

    let mock_seerr = Router::new()
        .route(
            "/api/v1/auth/jellyfin",
            post(|| async {
                let mut resp = (
                    StatusCode::OK,
                    Json(serde_json::json!({
                        "username": "alex",
                        "email": "alex@example.com"
                    })),
                )
                    .into_response();
                resp.headers_mut().insert(
                    header::SET_COOKIE,
                    "connect.sid=mock-sid; Path=/; HttpOnly".parse().unwrap(),
                );
                resp
            }),
        )
        .route(
            "/",
            get(move || async move {
                let html = format!(
                    concat!(
                        r#"<!doctype html><html><head>"#,
                        r#"<link rel="preload" href="/_next/static/chunks/app.css" as="style"/>"#,
                        r#"<link rel="stylesheet" href="/_next/static/chunks/app.css" data-n-g=""/>"#,
                        r#"<script src="{chunk_path}" defer=""></script>"#,
                        r#"</head><body><a href="/discover">Discover</a></body></html>"#
                    ),
                    chunk_path = chunk_path,
                );
                (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
                    html,
                )
                    .into_response()
            }),
        )
        .route(
            "/_next/static/chunks/{*rest}",
            get(move |req: axum::extract::Request| async move {
                if req.uri().path() != chunk_path {
                    return StatusCode::NOT_FOUND.into_response();
                }
                (
                    StatusCode::OK,
                    [
                        (
                            header::CONTENT_TYPE,
                            "application/javascript; charset=utf-8",
                        ),
                        (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
                    ],
                    chunk_body,
                )
                    .into_response()
            }),
        );

    let seerr_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let seerr_addr = seerr_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(seerr_listener, mock_seerr).await.unwrap();
    });

    let srv = spawn_server(true, |c| {
        c.jellyseerr_url = Some(format!("http://{seerr_addr}"));
    })
    .await;
    let client = http_client();
    let (cookie, _) = login_cookie(&client, &srv, "alex", "demo").await;

    let html_resp = client
        .get(srv.url("/seerr-proxy/"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(html_resp.status(), StatusCode::OK);
    let html = html_resp.text().await.unwrap();
    assert!(
        html.contains(&format!(r#"<script src="{chunk_path}" defer=""></script>"#)),
        "expected unprefixed Turbopack chunk script tag in proxied HTML, got: {html}"
    );
    assert!(
        html.contains(r#"<link rel="preload" href="/_next/static/chunks/app.css" as="style"/>"#),
        "expected unprefixed /_next/ preload link in proxied HTML, got: {html}"
    );
    assert!(
        !html.contains("/seerr-proxy/_next/"),
        "proxied HTML must not prefix /_next/ asset URLs: {html}"
    );
    assert!(
        html.contains(r#"href="/seerr-proxy/discover""#),
        "non-/_next/ links must still be prefixed: {html}"
    );
    assert!(
        html.contains(r#"<script src="/seerr-bridge.js"></script>"#),
        "seerr-bridge.js must still be injected: {html}"
    );

    let chunk_resp = client
        .get(srv.url(chunk_path))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(chunk_resp.status(), StatusCode::OK);
    assert_eq!(chunk_resp.text().await.unwrap(), chunk_body);
}

#[tokio::test]
async fn s07_outbound_webhook_errors_redact_urls_and_tokens() {
    let srv = spawn_server(true, |c| {
        c.alert_telegram_api_base = Some("http://127.0.0.1:1".to_string());
        c.alert_telegram_bot_token = Some("999999:SUPER_SECRET_TELEGRAM_TOKEN".to_string());
        c.alert_telegram_chat_id = Some("12345".to_string());
        c.alert_discord_webhook_url =
            Some("http://127.0.0.1:1/api/webhooks/111/SUPER_SECRET_DISCORD_TOKEN".to_string());
    })
    .await;
    let client = http_client();
    let (admin_cookie, _) = login_cookie(&client, &srv, "admin", "admin").await;

    let resp = client
        .post(srv.url("/api/hub/admin/alerts/test"))
        .header("Origin", &srv.origin)
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let text = resp.text().await.unwrap();
    assert!(
        !text.contains("SUPER_SECRET_TELEGRAM_TOKEN"),
        "Telegram token leaked in alert test error: {text}"
    );
    assert!(
        !text.contains("SUPER_SECRET_DISCORD_TOKEN"),
        "Discord webhook token leaked in alert test error: {text}"
    );
}

#[tokio::test]
async fn s08_s13_l15_webhooks_reject_query_secret_accept_headers_basic_and_rate_limit() {
    let srv = spawn_server(true, |c| {
        c.ingest_webhook_secret = Some("top-secret-ingest-key".to_string());
        c.seerr_webhook_secret = Some("top-secret-seerr-key".to_string());
    })
    .await;
    let client = http_client();

    // 1. ?secret= query parameter must be rejected (401).
    let query_auth = client
        .post(srv.url("/api/hub/webhooks/just-added?secret=top-secret-ingest-key"))
        .json(&serde_json::json!({ "kind": "movie", "title": "Nope" }))
        .send()
        .await
        .unwrap();
    assert_eq!(query_auth.status(), StatusCode::UNAUTHORIZED);

    // 2. X-McHub-Secret, Authorization: Bearer, and Authorization: Basic password all work.
    let via_header = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header("X-McHub-Secret", "top-secret-ingest-key")
        .json(&serde_json::json!({
            "NotificationType": "ItemAdded",
            "ItemType": "Season",
            "SeriesName": "Andor",
            "IndexNumber": 2
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(via_header.status(), StatusCode::OK);
    let body: serde_json::Value = via_header.json().await.unwrap();
    assert_eq!(body["ignored"], true);
    assert_eq!(body["queued"], 0);

    let via_bearer = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header(header::AUTHORIZATION, "Bearer top-secret-ingest-key")
        .json(&serde_json::json!({ "kind": "movie", "title": "Arrival", "year": 2016 }))
        .send()
        .await
        .unwrap();
    assert_eq!(via_bearer.status(), StatusCode::ACCEPTED);

    let basic = base64::engine::general_purpose::STANDARD.encode("sonarr:top-secret-ingest-key");
    let via_basic = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header(header::AUTHORIZATION, format!("Basic {basic}"))
        .json(&serde_json::json!({ "kind": "movie", "title": "Dune", "year": 2021 }))
        .send()
        .await
        .unwrap();
    assert_eq!(via_basic.status(), StatusCode::ACCEPTED);

    // 3. Unsafe item_id rejected with 400.
    let bad_id = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header("X-McHub-Secret", "top-secret-ingest-key")
        .json(&serde_json::json!({
            "kind": "movie",
            "title": "Bad",
            "item_id": "../../etc/passwd"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);

    // 4. Repeated bad webhook auth attempts hit 429 rate limit.
    let mut hit_429 = false;
    for _ in 0..12 {
        let r = client
            .post(srv.url("/api/hub/webhooks/seerr"))
            .header("X-McHub-Secret", "wrong-secret")
            .json(&serde_json::json!({ "event": "test" }))
            .send()
            .await
            .unwrap();
        if r.status() == StatusCode::TOO_MANY_REQUESTS {
            hit_429 = true;
            break;
        }
    }
    assert!(hit_429, "repeated failed webhook auth must trigger 429");
}

#[tokio::test]
async fn s11_l05_chat_edit_enforces_mute_and_rate_limit() {
    let srv = spawn_server(true, |c| {
        c.chat_rate_limit_max = 3;
        c.chat_rate_limit_window_secs = 60;
    })
    .await;
    let client = http_client();
    let (alex_cookie, _) = login_cookie(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login_cookie(&client, &srv, "admin", "admin").await;

    // Alex posts a message.
    let created = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header("Origin", &srv.origin)
        .header(header::COOKIE, &alex_cookie)
        .json(&serde_json::json!({ "body": "Initial message" }))
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let msg: serde_json::Value = created.json().await.unwrap();
    let msg_id = msg["id"].as_str().unwrap().to_string();

    // Rate limit check on edits: 1 send already consumed 1 of 3 slots -> 2 edits succeed, 3rd gets 429.
    for i in 1..=2 {
        let edit_ok = client
            .patch(srv.url(&format!("/api/hub/chat/messages/{msg_id}")))
            .header("Origin", &srv.origin)
            .header(header::COOKIE, &alex_cookie)
            .json(&serde_json::json!({ "body": format!("Edit {i}") }))
            .send()
            .await
            .unwrap();
        assert_eq!(edit_ok.status(), StatusCode::OK);
    }
    let edit_throttled = client
        .patch(srv.url(&format!("/api/hub/chat/messages/{msg_id}")))
        .header("Origin", &srv.origin)
        .header(header::COOKIE, &alex_cookie)
        .json(&serde_json::json!({ "body": "Edit throttled" }))
        .send()
        .await
        .unwrap();
    assert_eq!(edit_throttled.status(), StatusCode::TOO_MANY_REQUESTS);

    // Admin mutes Alex -> editing must return 403 Forbidden.
    let mute = client
        .post(srv.url("/api/hub/admin/mutes"))
        .header("Origin", &srv.origin)
        .header(header::COOKIE, &admin_cookie)
        .json(&serde_json::json!({
            "user_id": "demo-alex",
            "duration_minutes": 15,
            "reason": "spam"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(mute.status(), StatusCode::OK);

    let edit_muted = client
        .patch(srv.url(&format!("/api/hub/chat/messages/{msg_id}")))
        .header("Origin", &srv.origin)
        .header(header::COOKIE, &alex_cookie)
        .json(&serde_json::json!({ "body": "Bypass mute" }))
        .send()
        .await
        .unwrap();
    assert_eq!(edit_muted.status(), StatusCode::FORBIDDEN);
}

#[derive(Clone)]
struct MockJfState {
    user_token_revoked: Arc<AtomicBool>,
    user_is_admin: Arc<AtomicBool>,
}

#[tokio::test]
async fn s09_session_revalidation_and_service_key_cannot_mask_revoked_user() {
    let jf_state = MockJfState {
        user_token_revoked: Arc::new(AtomicBool::new(false)),
        user_is_admin: Arc::new(AtomicBool::new(true)),
    };

    let mock_jf = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|AxumState(st): AxumState<MockJfState>| async move {
                Json(serde_json::json!({
                    "AccessToken": "user-token-live",
                    "User": {
                        "Id": "jf-admin-1",
                        "Name": "admin",
                        "Policy": {
                            "IsAdministrator": st.user_is_admin.load(Ordering::SeqCst),
                            "IsDisabled": false
                        }
                    }
                }))
            }),
        )
        .route(
            "/Users/Me",
            get(
                |AxumState(st): AxumState<MockJfState>, headers: HeaderMap| async move {
                    let auth_hdr = headers
                        .get("Authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    // Must NEVER receive the service API key on /Users/Me!
                    assert!(
                        !auth_hdr.contains("service-api-key-secret"),
                        "/Users/Me must validate caller token, not service API key"
                    );
                    if st.user_token_revoked.load(Ordering::SeqCst) {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    Json(serde_json::json!({
                        "Id": "jf-admin-1",
                        "Name": "admin",
                        "Policy": {
                            "IsAdministrator": st.user_is_admin.load(Ordering::SeqCst),
                            "IsDisabled": false
                        }
                    }))
                    .into_response()
                },
            ),
        )
        .route("/Sessions", get(|| async { Json(serde_json::json!([])) }))
        .route(
            "/LiveTv/Info",
            get(|| async { Json(serde_json::json!({ "IsEnabled": false, "Services": [] })) }),
        )
        .route(
            "/LiveTv/TunerHosts",
            get(|| async { Json(serde_json::json!([])) }),
        )
        .with_state(jf_state.clone());

    let jf_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jf_addr = jf_listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(jf_listener, mock_jf).await.unwrap();
    });

    let srv = spawn_server(false, |c| {
        c.jellyfin_url = Some(format!("http://{jf_addr}"));
        c.jellyfin_api_key = Some("service-api-key-secret".to_string());
    })
    .await;
    let client = http_client();

    // 1. Login as admin; /admin/pulse succeeds initially.
    let (cookie, _) = login_cookie(&client, &srv, "admin", "pw").await;
    let pulse_ok = client
        .get(srv.url("/api/hub/admin/pulse"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(pulse_ok.status(), StatusCode::OK);

    // 2. Demote admin in Jellyfin; expire revalidation cache -> /auth/me syncs is_admin=false
    //    and /admin/pulse returns 403 Forbidden even though JELLYFIN_API_KEY is configured.
    jf_state.user_is_admin.store(false, Ordering::SeqCst);
    let raw_token = cookie.strip_prefix("mchub_session=").unwrap();
    let token_hash = Crypto::hash_token(raw_token);
    srv.state
        .session_validation_cache
        .set_last_validated(&token_hash, Instant::now() - Duration::from_secs(20 * 60));

    let me = client
        .get(srv.url("/api/hub/auth/me"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(me.status(), StatusCode::OK);
    let me_json: serde_json::Value = me.json().await.unwrap();
    assert_eq!(me_json["user"]["is_admin"], false);

    let pulse_demoted = client
        .get(srv.url("/api/hub/admin/pulse"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(pulse_demoted.status(), StatusCode::FORBIDDEN);

    // 3. Re-promote & login again, then revoke caller's Jellyfin token:
    //    /admin/pulse must NOT succeed via JELLYFIN_API_KEY, and session must be revoked.
    jf_state.user_is_admin.store(true, Ordering::SeqCst);
    let (cookie2, _) = login_cookie(&client, &srv, "admin", "pw").await;
    let raw_token2 = cookie2.strip_prefix("mchub_session=").unwrap();
    let token_hash2 = Crypto::hash_token(raw_token2);
    jf_state.user_token_revoked.store(true, Ordering::SeqCst);

    let pulse_revoked = client
        .get(srv.url("/api/hub/admin/pulse"))
        .header(header::COOKIE, &cookie2)
        .send()
        .await
        .unwrap();
    assert_eq!(pulse_revoked.status(), StatusCode::UNAUTHORIZED);
    assert!(
        srv.state.db.get_session(&token_hash2).unwrap().is_none(),
        "revoked Jellyfin token must delete local McHub session"
    );
}

#[test]
fn s14_webp_sanitizer_uses_strict_chunk_allowlist_and_clears_vp8x_metadata_flags() {
    fn append_chunk(buf: &mut Vec<u8>, fourcc: &[u8; 4], data: &[u8]) {
        buf.extend_from_slice(fourcc);
        buf.extend_from_slice(&(data.len() as u32).to_le_bytes());
        buf.extend_from_slice(data);
        if data.len() % 2 == 1 {
            buf.push(0);
        }
    }

    let mut payload = Vec::new();
    payload.extend_from_slice(b"WEBP");

    // VP8X with ICCP (0x20), EXIF (0x08), XMP (0x04), and Alpha (0x10) set; 2x2 image.
    let vp8x = [0x20 | 0x10 | 0x08 | 0x04, 0, 0, 0, 1, 0, 0, 1, 0, 0];
    append_chunk(&mut payload, b"VP8X", &vp8x);

    // Metadata & arbitrary chunks that must be dropped.
    append_chunk(&mut payload, b"ICCP", b"fake-icc-profile");
    append_chunk(&mut payload, b"EXIF", b"GPSLatitude=37.77");
    append_chunk(&mut payload, b"XMP ", b"<x:xmpmeta>secret</x:xmpmeta>");
    append_chunk(&mut payload, b"LIST", b"INFOauthor=private");
    append_chunk(&mut payload, b"JUMB", b"c2pa-provenance-data");
    append_chunk(&mut payload, b"exif", b"lowercase-exif-bypass");

    // Minimal valid VP8L 2x2 frame header (0x2F followed by packed 14-bit width-1 / height-1).
    let bits: u32 = 1u32 | (1u32 << 14);
    let mut vp8l = vec![0x2F];
    vp8l.extend_from_slice(&bits.to_le_bytes());
    vp8l.extend_from_slice(&[0u8; 4]);
    append_chunk(&mut payload, b"VP8L", &vp8l);

    let mut raw = Vec::new();
    raw.extend_from_slice(b"RIFF");
    raw.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    raw.extend_from_slice(&payload);

    let sanitized = sanitize_screenshot(&raw).expect("valid webp");
    assert_eq!(sanitized.width, 2);
    assert_eq!(sanitized.height, 2);
    assert!(!sanitized.bytes.windows(4).any(|w| w == b"ICCP"));
    assert!(!sanitized.bytes.windows(4).any(|w| w == b"EXIF"));
    assert!(!sanitized.bytes.windows(4).any(|w| w == b"XMP "));
    assert!(!sanitized.bytes.windows(4).any(|w| w == b"LIST"));
    assert!(!sanitized.bytes.windows(4).any(|w| w == b"JUMB"));
    assert!(!sanitized.bytes.windows(4).any(|w| w == b"exif"));
    assert!(sanitized.bytes.windows(4).any(|w| w == b"VP8X"));
    assert!(sanitized.bytes.windows(4).any(|w| w == b"VP8L"));

    // Verify VP8X flags cleared ICCP/EXIF/XMP while preserving Alpha (0x10).
    let vp8x_pos = sanitized
        .bytes
        .windows(4)
        .position(|w| w == b"VP8X")
        .unwrap();
    let flags = sanitized.bytes[vp8x_pos + 8];
    assert_eq!(flags & (0x20 | 0x08 | 0x04), 0);
    assert_eq!(flags & 0x10, 0x10);
}

#[tokio::test]
async fn s17_csp_removes_bare_ws_and_wss_wildcards() {
    let srv = spawn_server(true, |c| {
        c.public_origin = Some("https://hub.example.com".to_string());
    })
    .await;
    let client = http_client();
    let resp = client.get(srv.url("/api/hub/health")).send().await.unwrap();
    let csp = resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(
        csp.contains("connect-src 'self' wss://hub.example.com"),
        "expected scoped wss origin in CSP, got: {csp}"
    );
    let connect_src = csp
        .split(';')
        .map(str::trim)
        .find(|d| d.starts_with("connect-src "))
        .expect("connect-src directive present");
    let tokens: Vec<&str> = connect_src.split_whitespace().collect();
    assert!(
        !tokens.contains(&"ws:") && !tokens.contains(&"wss:"),
        "bare ws:/wss: scheme wildcards must not appear in CSP: {connect_src}"
    );
}

#[test]
fn s20_debug_impls_redact_passwords_tokens_and_cookies() {
    let login = LoginRequest {
        username: "alex".to_string(),
        password: "super-secret-password".to_string(),
    };
    let seerr_req = SeerrConnectRequest {
        username: "alex".to_string(),
        password: "seerr-secret-password".to_string(),
        auth_type: SeerrAuthType::Jellyfin,
    };
    let jf = JellyfinAuthResult {
        user_id: "u1".to_string(),
        username: "alex".to_string(),
        display_name: "Alex".to_string(),
        is_admin: false,
        primary_image_tag: None,
        access_token: "jf-secret-token".to_string(),
        device_id: "dev-1".to_string(),
    };
    let seerr_out = SeerrAuthOutcome {
        cookie_header: "connect.sid=secret-cookie-value".to_string(),
        username: Some("alex".to_string()),
        email: None,
    };
    let auth_user = AuthUser {
        session: mchub_server::db::SessionRecord {
            token_hash: "session-hash-secret".to_string(),
            user: mchub_models::UserSummary {
                id: "u1".to_string(),
                username: "alex".to_string(),
                display_name: "Alex".to_string(),
                is_admin: false,
                has_avatar: false,
                avatar_url: None,
            },
            jf_token_enc: b"encrypted-jf-blob".to_vec(),
            jf_device_id: "dev-1".to_string(),
            seerr_cookies_enc: Some(b"encrypted-seerr-blob".to_vec()),
            seerr_username: None,
            seerr_email: None,
            seerr_last_error: None,
            expires_at: "2099-01-01T00:00:00Z".to_string(),
        },
        jf_access_token: "decrypted-jf-token-secret".to_string(),
        seerr_cookies: Some("connect.sid=decrypted-seerr-cookie".to_string()),
    };

    let all_dbg = format!("{login:?}\n{seerr_req:?}\n{jf:?}\n{seerr_out:?}\n{auth_user:?}");
    for forbidden in [
        "super-secret-password",
        "seerr-secret-password",
        "jf-secret-token",
        "secret-cookie-value",
        "session-hash-secret",
        "decrypted-jf-token-secret",
        "decrypted-seerr-cookie",
    ] {
        assert!(
            !all_dbg.contains(forbidden),
            "Debug output leaked secret '{forbidden}': {all_dbg}"
        );
    }
    assert!(all_dbg.contains("[REDACTED]"));
}
