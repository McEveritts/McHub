use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use mchub_models::{LoginRequest, UpdateMode};
use mchub_server::{
    build_router,
    config::Config,
    db::{Db, LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION},
    metrics::REQUEST_ID_HEADER,
    state::AppState,
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tower::ServiceExt;

struct TestServer {
    origin: String,
    data_dir: PathBuf,
    _state: Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

async fn spawn_test_server(customize: impl FnOnce(&mut Config, &std::path::Path)) -> TestServer {
    let temp = tempfile::tempdir().expect("create tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&dist_dir).expect("create dist dir");
    std::fs::write(dist_dir.join("index.html"), "<!doctype html><html></html>")
        .expect("write index.html");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral listener");
    let addr = listener.local_addr().expect("local addr");

    let mut config = Config::default_for_tests(addr, data_dir.clone(), dist_dir);
    config.public_origin = Some(format!("http://{addr}"));
    customize(&mut config, temp.path());

    let state = AppState::new(config).expect("init app state");
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    TestServer {
        origin: format!("http://{addr}"),
        data_dir,
        _state: state,
        _temp: temp,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build reqwest client")
}

async fn login_admin(client: &reqwest::Client, srv: &TestServer) -> String {
    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header("Origin", &srv.origin)
        .json(&LoginRequest {
            username: "admin".to_string(),
            password: "admin".to_string(),
        })
        .send()
        .await
        .expect("login request");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(';').next())
        .expect("session cookie")
        .to_string()
}

fn sign_github_body(secret: &str, body: &[u8]) -> String {
    let mut key_block = [0u8; 64];
    let key_bytes = secret.as_bytes();
    if key_bytes.len() > 64 {
        let digest = Sha256::digest(key_bytes);
        key_block[..32].copy_from_slice(&digest);
    } else {
        key_block[..key_bytes.len()].copy_from_slice(key_bytes);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(body);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    format!("sha256={}", hex::encode(outer.finalize()))
}

#[tokio::test]
async fn fts5_chat_and_issue_search_migration_triggers_and_archival() {
    let srv = spawn_test_server(|_, _| {}).await;
    let client = http_client();
    let cookie = login_admin(&client, &srv).await;

    // Fresh DB reaches LATEST_SCHEMA_VERSION with additive min_reader_version = 10.
    const { assert!(LATEST_SCHEMA_VERSION >= 12) };
    assert_eq!(MIN_READER_SCHEMA_VERSION, 10);
    assert_eq!(
        srv._state.db.schema_version().expect("version"),
        LATEST_SCHEMA_VERSION
    );
    assert_eq!(
        srv._state
            .db
            .schema_min_reader_version()
            .expect("min reader"),
        10
    );

    // Post a root message + reply (nullable fields left NULL) and a punctuation-only message.
    let root_resp = client
        .post(srv.url("/api/hub/chat/channels/movies/messages"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "body": "Nebula overdrive transcoding hiccup on Shield"
        }))
        .send()
        .await
        .expect("send root");
    assert_eq!(root_resp.status(), StatusCode::CREATED);
    let root_json: serde_json::Value = root_resp.json().await.expect("root json");
    let root_id = root_json["id"].as_str().expect("root id").to_string();

    let reply_resp = client
        .post(srv.url("/api/hub/chat/channels/movies/messages"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "body": "Confirmed chronosync drift inside nested reply",
            "parent_id": root_id,
        }))
        .send()
        .await
        .expect("send reply");
    assert_eq!(reply_resp.status(), StatusCode::CREATED);

    let emoji_resp = client
        .post(srv.url("/api/hub/chat/channels/movies/messages"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({ "body": "???!!!" }))
        .send()
        .await
        .expect("send emoji");
    assert_eq!(emoji_resp.status(), StatusCode::CREATED);

    // Multi-word out-of-order prefix search via FTS5.
    let search_resp = client
        .get(srv.url("/api/hub/chat/search?q=shield+neb"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("search chat");
    assert_eq!(search_resp.status(), StatusCode::OK);
    let search_json: serde_json::Value = search_resp.json().await.expect("search json");
    let msgs = search_json["messages"].as_array().expect("messages array");
    assert!(msgs.iter().any(|m| m["id"].as_str() == Some(&root_id)));

    // Global chat search matches thread replies too.
    let reply_search: serde_json::Value = client
        .get(srv.url("/api/hub/chat/search?q=chronosync"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("search reply")
        .json()
        .await
        .expect("reply search json");
    assert_eq!(
        reply_search["messages"]
            .as_array()
            .expect("messages array")
            .len(),
        1
    );

    // Punctuation-only query falls back to escaped LIKE instead of failing.
    let punct_resp = client
        .get(srv.url("/api/hub/chat/search?q=%3F%3F%3F!"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("punct search");
    assert_eq!(punct_resp.status(), StatusCode::OK);
    let punct_json: serde_json::Value = punct_resp.json().await.expect("punct json");
    assert_eq!(
        punct_json["messages"]
            .as_array()
            .expect("messages array")
            .len(),
        1
    );

    // FTS5 syntax/operator injection is safely neutralized and never returns 500.
    let inject_resp = client
        .get(srv.url("/api/hub/chat/search"))
        .header("Cookie", &cookie)
        .query(&[("q", "foo OR bar NOT baz NEAR/2 (a:b) \"c\"-d*")])
        .send()
        .await
        .expect("inject search");
    assert_eq!(inject_resp.status(), StatusCode::OK);

    // Empty search query is rejected.
    let empty_resp = client
        .get(srv.url("/api/hub/chat/search?q=+++"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("empty search");
    assert_eq!(empty_resp.status(), StatusCode::BAD_REQUEST);

    // Edit updates chat_messages_fts cleanly (old token gone, new token found).
    let edit_resp = client
        .patch(srv.url(&format!("/api/hub/chat/messages/{root_id}")))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "body": "Quasar directplay smooth on Shield"
        }))
        .send()
        .await
        .expect("edit root");
    assert_eq!(edit_resp.status(), StatusCode::OK);

    let old_hits: serde_json::Value = client
        .get(srv.url("/api/hub/chat/search?q=overdrive"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("old hit search")
        .json()
        .await
        .expect("old hit json");
    assert_eq!(old_hits["messages"].as_array().expect("array").len(), 0);

    let new_hits: serde_json::Value = client
        .get(srv.url("/api/hub/chat/search?q=quasar+direct"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("new hit search")
        .json()
        .await
        .expect("new hit json");
    assert!(new_hits["messages"]
        .as_array()
        .expect("array")
        .iter()
        .any(|m| m["id"].as_str() == Some(&root_id)));

    // Create channel, post unique term, archive it: excluded globally, included when scoped.
    let create_ch = client
        .post(srv.url("/api/hub/admin/channels"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "name": "Vault",
            "slug": "vault",
            "description": "Archive check",
            "icon": "film"
        }))
        .send()
        .await
        .expect("create channel");
    assert_eq!(create_ch.status(), StatusCode::CREATED);

    let vault_msg = client
        .post(srv.url("/api/hub/chat/channels/vault/messages"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({ "body": "Zephyr archival token" }))
        .send()
        .await
        .expect("send vault msg");
    assert_eq!(vault_msg.status(), StatusCode::CREATED);

    let archive_resp = client
        .patch(srv.url("/api/hub/admin/channels/vault"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({ "archived": true }))
        .send()
        .await
        .expect("archive channel");
    assert_eq!(archive_resp.status(), StatusCode::OK);

    let global_archived: serde_json::Value = client
        .get(srv.url("/api/hub/chat/search?q=zephyr"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("global archived search")
        .json()
        .await
        .expect("global archived json");
    assert_eq!(
        global_archived["messages"].as_array().expect("array").len(),
        0
    );

    let scoped_archived: serde_json::Value = client
        .get(srv.url("/api/hub/chat/search?q=zephyr&channel=vault"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("scoped archived search")
        .json()
        .await
        .expect("scoped archived json");
    assert_eq!(
        scoped_archived["messages"].as_array().expect("array").len(),
        1
    );

    // Delete root message (cascading reply) and verify reply token is removed from FTS5.
    let del_resp = client
        .delete(srv.url(&format!("/api/hub/chat/messages/{root_id}")))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("delete root");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let cascaded_reply_hits: serde_json::Value = client
        .get(srv.url("/api/hub/chat/search?q=chronosync"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("search cascaded reply")
        .json()
        .await
        .expect("cascaded reply json");
    assert_eq!(
        cascaded_reply_hits["messages"]
            .as_array()
            .expect("array")
            .len(),
        0
    );

    // Issue creation & multi-word FTS5 search.
    let issue_resp = client
        .post(srv.url("/api/hub/issues"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "platform": "apple_tv",
            "media_kind": "movie",
            "media_title": "Solstice Horizon",
            "summary": "Dolby Atmos audio stutter after chapter skip",
            "description": "Reproduces reliably around minute forty.",
            "severity": "normal"
        }))
        .send()
        .await
        .expect("create issue");
    assert_eq!(issue_resp.status(), StatusCode::CREATED);

    let issue_search: serde_json::Value = client
        .get(srv.url("/api/hub/issues?q=solstice+stut"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("search issue")
        .json()
        .await
        .expect("issue search json");
    assert_eq!(
        issue_search["issues"]
            .as_array()
            .expect("issues array")
            .len(),
        1
    );

    // Simulate opening a pre-v11 database (drop FTS objects and reset user_version to 10)
    // to confirm pre-migration snapshot creation, full backfill, and FTS5 integrity-check.
    let db_path = srv.data_dir.join("mchub.sqlite");
    {
        let raw = Connection::open(&db_path).expect("open raw sqlite");
        raw.execute_batch(
            "INSERT INTO chat_messages_fts(chat_messages_fts, rank) VALUES('integrity-check', 1);
             INSERT INTO issues_fts(issues_fts, rank) VALUES('integrity-check', 1);
             DROP TRIGGER chat_messages_fts_ai;
             DROP TRIGGER chat_messages_fts_ad;
             DROP TRIGGER chat_messages_fts_au;
             DROP TABLE chat_messages_fts;
             DROP TRIGGER issues_fts_ai;
             DROP TRIGGER issues_fts_ad;
             DROP TRIGGER issues_fts_au;
             DROP TABLE issues_fts;
             UPDATE schema_meta SET schema_version = 10, min_reader_version = 10 WHERE id = 1;
             PRAGMA user_version = 10;",
        )
        .expect("simulate v10 db");
    }

    let upgraded = Db::open(&db_path).expect("upgrade v10 -> latest");
    assert_eq!(
        upgraded.schema_version().expect("upgraded ver"),
        LATEST_SCHEMA_VERSION
    );
    assert_eq!(
        upgraded
            .schema_min_reader_version()
            .expect("upgraded min reader"),
        10
    );
    let (vault_hits, _) = upgraded
        .search_chat_messages("zephyr", Some("vault"), 10, 0, "")
        .expect("rebuilt chat fts lookup");
    assert_eq!(vault_hits.len(), 1);
    let backups: Vec<String> = std::fs::read_dir(srv.data_dir.join("backups"))
        .expect("read backups dir")
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    let expected_prefix = format!("pre-migration-v10-to-v{LATEST_SCHEMA_VERSION}-");
    assert!(
        backups
            .iter()
            .any(|name| name.starts_with(&expected_prefix)),
        "expected {expected_prefix} snapshot in {backups:?}"
    );
    let verify_raw = Connection::open(&db_path).expect("reopen raw sqlite");
    verify_raw
        .execute_batch(
            "INSERT INTO chat_messages_fts(chat_messages_fts, rank) VALUES('integrity-check', 1);
             INSERT INTO issues_fts(issues_fts, rank) VALUES('integrity-check', 1);",
        )
        .expect("fts5 integrity-check after v10->v11 rebuild");
}

#[tokio::test]
async fn request_id_echo_and_metrics_access_control() {
    let client = http_client();

    // 1. Disabled by default (404); untrusted peers always receive a generated UUID v4 x-request-id.
    let disabled = spawn_test_server(|_, _| {}).await;
    let untrusted_resp = client
        .get(disabled.url("/api/hub/health"))
        .header(REQUEST_ID_HEADER, "client-spoofed-id")
        .send()
        .await
        .expect("health with untrusted req id");
    assert_eq!(untrusted_resp.status(), StatusCode::OK);
    let minted = untrusted_resp
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .expect("minted request id");
    assert_ne!(minted, "client-spoofed-id");
    assert!(uuid::Uuid::parse_str(minted).is_ok());

    let metrics_off = client
        .get(disabled.url("/metrics"))
        .send()
        .await
        .expect("metrics disabled");
    assert_eq!(metrics_off.status(), StatusCode::NOT_FOUND);

    // 2a. Enabled without token and trust_proxy=false (default): direct loopback succeeds,
    //     but any forwarding header (even stripped before the handler) is rejected with 403.
    let default_proxy_off = spawn_test_server(|cfg, _| {
        cfg.metrics_enabled = true;
        cfg.trust_proxy = false;
    })
    .await;
    let direct_ok = client
        .get(default_proxy_off.url("/metrics"))
        .send()
        .await
        .expect("direct loopback metrics");
    assert_eq!(direct_ok.status(), StatusCode::OK);
    let proxied_off_denied = client
        .get(default_proxy_off.url("/metrics"))
        .header("x-forwarded-for", "203.0.113.9")
        .send()
        .await
        .expect("proxied metrics with trust_proxy=false");
    assert_eq!(proxied_off_denied.status(), StatusCode::FORBIDDEN);

    // 2b. Trusted proxy echoes sanitized x-request-id and still cannot access token-less /metrics
    //     when forwarding headers are present; missing ConnectInfo (oneshot) fails closed (403).
    let loopback_srv = spawn_test_server(|cfg, _| {
        cfg.metrics_enabled = true;
        cfg.trust_proxy = true;
    })
    .await;
    let echoed_resp = client
        .get(loopback_srv.url("/api/hub/health"))
        .header(REQUEST_ID_HEADER, "trace-abc_1.2")
        .send()
        .await
        .expect("health with trusted req id");
    assert_eq!(
        echoed_resp
            .headers()
            .get(REQUEST_ID_HEADER)
            .and_then(|v| v.to_str().ok()),
        Some("trace-abc_1.2")
    );
    let bad_id_resp = client
        .get(loopback_srv.url("/api/hub/health"))
        .header(REQUEST_ID_HEADER, "bad/id with spaces")
        .send()
        .await
        .expect("health with bad trusted req id");
    let generated = bad_id_resp
        .headers()
        .get(REQUEST_ID_HEADER)
        .and_then(|v| v.to_str().ok())
        .expect("generated request id");
    assert!(uuid::Uuid::parse_str(generated).is_ok());

    let ok_loopback = client
        .get(loopback_srv.url("/metrics"))
        .send()
        .await
        .expect("loopback metrics");
    assert_eq!(ok_loopback.status(), StatusCode::OK);

    let proxied_denied = client
        .get(loopback_srv.url("/metrics"))
        .header("x-forwarded-for", "203.0.113.9")
        .send()
        .await
        .expect("proxied metrics");
    assert_eq!(proxied_denied.status(), StatusCode::FORBIDDEN);

    let oneshot_resp = build_router(Arc::clone(&loopback_srv._state))
        .oneshot(
            Request::builder()
                .uri("/metrics")
                .body(Body::empty())
                .expect("build oneshot req"),
        )
        .await
        .expect("oneshot response");
    assert_eq!(oneshot_resp.status(), StatusCode::FORBIDDEN);

    // 3. Enabled with bearer token.
    let token_srv = spawn_test_server(|cfg, _| {
        cfg.metrics_enabled = true;
        cfg.metrics_token = Some("prom-scrape-secret-token-at-least-32-chars".to_string());
    })
    .await;
    let _ = client
        .get(token_srv.url("/api/hub/health"))
        .send()
        .await
        .expect("seed health request");

    let unauth = client
        .get(token_srv.url("/metrics"))
        .send()
        .await
        .expect("unauth metrics");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);
    assert!(unauth.headers().contains_key("www-authenticate"));

    let wrong = client
        .get(token_srv.url("/metrics"))
        .header("authorization", "Bearer wrong-token")
        .send()
        .await
        .expect("wrong token metrics");
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);

    let authed = client
        .get(token_srv.url("/metrics"))
        .header(
            "authorization",
            "Bearer prom-scrape-secret-token-at-least-32-chars",
        )
        .send()
        .await
        .expect("authed metrics");
    assert_eq!(authed.status(), StatusCode::OK);
    assert_eq!(
        authed
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("text/plain; version=0.0.4; charset=utf-8")
    );
    assert_eq!(
        authed
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body = authed.text().await.expect("metrics body");
    assert!(body.contains("mchub_build_info{"));
    assert!(body.contains("mchub_http_requests_total{"));
    assert!(body.contains("mchub_http_request_duration_seconds_bucket{"));
    assert!(body.contains("mchub_ws_connections_active "));
    assert!(body.contains("mchub_alert_outbox_rows{"));
}

#[tokio::test]
async fn github_release_webhook_hmac_and_filtering() {
    let client = http_client();

    // Unconfigured secret fails closed with 503 and bypasses CSRF Origin enforcement.
    let unconfigured = spawn_test_server(|_, _| {}).await;
    let resp = client
        .post(unconfigured.url("/api/hub/webhooks/github-release"))
        .body("{}")
        .send()
        .await
        .expect("unconfigured webhook");
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Configured secret pointing at a stub loopback GitHub API listener.
    let stub = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind stub api");
    let stub_addr = stub.local_addr().expect("stub addr");
    let stub_router = axum::Router::new()
        .fallback(|| async { (StatusCode::OK, [("content-type", "application/json")], "[]") });
    tokio::spawn(async move {
        let _ = axum::serve(stub, stub_router).await;
    });

    let secret = "gh-webhook-hmac-test-secret";
    let srv = spawn_test_server(|cfg, _| {
        cfg.demo_mode = false;
        cfg.jellyfin_url = Some(format!("http://{stub_addr}"));
        cfg.update_mode_override = Some(UpdateMode::Notify);
        cfg.update_repo = "McEveritts/McHub".to_string();
        cfg.update_api_base = format!("http://{stub_addr}");
        cfg.update_download_base = format!("http://{stub_addr}");
        cfg.update_allow_insecure_loopback = true;
        cfg.update_webhook_secret = Some(secret.to_string());
    })
    .await;

    // Missing / invalid signature -> 401.
    let bad_sig = client
        .post(srv.url("/api/hub/webhooks/github-release"))
        .header("x-github-event", "ping")
        .header("x-hub-signature-256", "sha256=deadbeef")
        .body("{}")
        .send()
        .await
        .expect("bad sig");
    assert_eq!(bad_sig.status(), StatusCode::UNAUTHORIZED);

    // Valid ping -> 200.
    let ping_body = br#"{"zen":"keep it simple"}"#;
    let ping_resp = client
        .post(srv.url("/api/hub/webhooks/github-release"))
        .header("x-github-event", "ping")
        .header("x-hub-signature-256", sign_github_body(secret, ping_body))
        .body(ping_body.as_slice())
        .send()
        .await
        .expect("ping");
    assert_eq!(ping_resp.status(), StatusCode::OK);
    let ping_json: serde_json::Value = ping_resp.json().await.expect("ping json");
    assert_eq!(ping_json["event"], "ping");

    // Wrong repository -> 200 ignored.
    let wrong_repo = br#"{"action":"published","repository":{"full_name":"other/fork"},"release":{"prerelease":true,"draft":false}}"#;
    let wrong_resp: serde_json::Value = client
        .post(srv.url("/api/hub/webhooks/github-release"))
        .header("x-github-event", "release")
        .header("x-hub-signature-256", sign_github_body(secret, wrong_repo))
        .body(wrong_repo.as_slice())
        .send()
        .await
        .expect("wrong repo")
        .json()
        .await
        .expect("wrong repo json");
    assert_eq!(wrong_resp["ignored"], true);
    assert_eq!(wrong_resp["reason"], "repository_mismatch");

    // Draft release -> 200 ignored.
    let draft_body = br#"{"action":"published","repository":{"full_name":"mceveritts/mchub"},"release":{"prerelease":true,"draft":true}}"#;
    let draft_resp: serde_json::Value = client
        .post(srv.url("/api/hub/webhooks/github-release"))
        .header("x-github-event", "release")
        .header("x-hub-signature-256", sign_github_body(secret, draft_body))
        .body(draft_body.as_slice())
        .send()
        .await
        .expect("draft release")
        .json()
        .await
        .expect("draft json");
    assert_eq!(draft_resp["ignored"], true);

    // Missing repository -> 200 ignored (repository_mismatch).
    let missing_repo = br#"{"action":"published","release":{"prerelease":true,"draft":false}}"#;
    let missing_resp: serde_json::Value = client
        .post(srv.url("/api/hub/webhooks/github-release"))
        .header("x-github-event", "release")
        .header(
            "x-hub-signature-256",
            sign_github_body(secret, missing_repo),
        )
        .body(missing_repo.as_slice())
        .send()
        .await
        .expect("missing repo")
        .json()
        .await
        .expect("missing repo json");
    assert_eq!(missing_resp["ignored"], true);
    assert_eq!(missing_resp["reason"], "repository_mismatch");

    // Published nightly prerelease -> 202 queued for nightly channel, duplicate delivery ignored.
    let release_body = br#"{"action":"prereleased","repository":{"full_name":"McEveritts/McHub"},"release":{"prerelease":true,"draft":false,"tag_name":"v0.1.8-nightly.1.1"}}"#;
    let rel_sig = sign_github_body(secret, release_body);
    let rel_resp = client
        .post(srv.url("/api/hub/webhooks/github-release"))
        .header("x-github-event", "release")
        .header("x-github-delivery", "delivery-uuid-1")
        .header("x-hub-signature-256", &rel_sig)
        .body(release_body.as_slice())
        .send()
        .await
        .expect("release webhook");
    assert_eq!(rel_resp.status(), StatusCode::ACCEPTED);
    let rel_json: serde_json::Value = rel_resp.json().await.expect("rel json");
    assert_eq!(rel_json["queued"], true);
    assert_eq!(rel_json["channel"], "nightly");

    let dup_resp: serde_json::Value = client
        .post(srv.url("/api/hub/webhooks/github-release"))
        .header("x-github-event", "release")
        .header("x-github-delivery", "delivery-uuid-1")
        .header("x-hub-signature-256", &rel_sig)
        .body(release_body.as_slice())
        .send()
        .await
        .expect("duplicate delivery")
        .json()
        .await
        .expect("duplicate json");
    assert_eq!(dup_resp["ignored"], true);
    assert_eq!(dup_resp["reason"], "duplicate_delivery");
}

#[test]
fn passphrase_salt_restores_from_sqlite_into_fresh_data_dir() {
    let dir_a = tempfile::tempdir().expect("dir_a");
    let dir_b = tempfile::tempdir().expect("dir_b");
    let dist = dir_a.path().join("dist");
    std::fs::create_dir_all(&dist).expect("create dist");
    let passphrase = "correct-horse-battery-staple-passphrase-2026".to_string();

    let mut cfg_a = Config::default_for_tests(
        "127.0.0.1:0".parse().expect("addr"),
        dir_a.path().to_path_buf(),
        dist.clone(),
    );
    cfg_a.session_secret = Some(passphrase.clone());
    let state_a = AppState::new(cfg_a).expect("init state_a");
    let salt_a =
        std::fs::read_to_string(dir_a.path().join("passphrase.salt")).expect("read salt_a");
    let ciphertext = state_a
        .crypto
        .encrypt_str("jellyfin-secret-token")
        .expect("encrypt token");
    let backup_info =
        mchub_server::backup::run_backup(&state_a, None).expect("create sqlite backup");
    drop(state_a);

    // Copy only the SQLite snapshot (without passphrase.salt) into a fresh data dir.
    let backup_src = dir_a.path().join("backups").join(&backup_info.filename);
    std::fs::copy(&backup_src, dir_b.path().join("mchub.sqlite")).expect("copy backup");
    assert!(!dir_b.path().join("passphrase.salt").exists());

    let mut cfg_b = Config::default_for_tests(
        "127.0.0.1:0".parse().expect("addr"),
        dir_b.path().to_path_buf(),
        dist,
    );
    cfg_b.session_secret = Some(passphrase);
    let state_b = AppState::new(cfg_b).expect("init state_b from restored db");
    let salt_b =
        std::fs::read_to_string(dir_b.path().join("passphrase.salt")).expect("read restored salt");
    assert_eq!(salt_a.trim(), salt_b.trim());
    let decrypted = state_b
        .crypto
        .decrypt_str(&ciphertext)
        .expect("decrypt original ciphertext after restore");
    assert_eq!(decrypted, "jellyfin-secret-token");
    drop(state_b);

    // Mismatched passphrase.salt next to a restored SQLite DB refuses to boot and NEVER
    // overwrites the authoritative salt stored inside app_settings.
    std::fs::write(
        dir_b.path().join("passphrase.salt"),
        "00000000000000000000000000000000\n",
    )
    .expect("write mismatched salt");
    let mut cfg_mismatch = Config::default_for_tests(
        "127.0.0.1:0".parse().expect("addr"),
        dir_b.path().to_path_buf(),
        dir_a.path().join("dist"),
    );
    cfg_mismatch.session_secret = Some("correct-horse-battery-staple-passphrase-2026".to_string());
    assert!(AppState::new(cfg_mismatch).is_err());
    let preserved =
        Db::peek_app_setting(&dir_b.path().join("mchub.sqlite"), "crypto_passphrase_salt")
            .expect("salt preserved in sqlite");
    assert_eq!(preserved.trim(), salt_a.trim());
}

#[tokio::test]
async fn web_push_subscribe_dispatch_prune_and_unsubscribe() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::sync::Mutex;

    let client = http_client();

    // Disabled by default.
    let disabled = spawn_test_server(|_, _| {}).await;
    let disabled_cookie = login_admin(&client, &disabled).await;
    let cfg_off: serde_json::Value = client
        .get(disabled.url("/api/hub/notifications/push/config"))
        .header("Cookie", &disabled_cookie)
        .send()
        .await
        .expect("push config off")
        .json()
        .await
        .expect("push config off json");
    assert_eq!(cfg_off["enabled"], false);
    assert_eq!(cfg_off["subscription_count"], 0);

    // Stub push endpoint: first delivery returns 201 Created, second returns 410 Gone.
    let calls = Arc::new(AtomicUsize::new(0));
    let captured: Arc<Mutex<Option<(String, String, usize)>>> = Arc::new(Mutex::new(None));
    let calls_cl = Arc::clone(&calls);
    let captured_cl = Arc::clone(&captured);
    let push_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind push stub");
    let push_addr = push_listener.local_addr().expect("push stub addr");
    let push_router = axum::Router::new().fallback(
        move |headers: axum::http::HeaderMap, body: axum::body::Bytes| {
            let calls = Arc::clone(&calls_cl);
            let captured = Arc::clone(&captured_cl);
            async move {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                let enc = headers
                    .get("content-encoding")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default()
                    .to_string();
                if n == 0 {
                    *captured.lock().await = Some((enc, auth, body.len()));
                    StatusCode::CREATED
                } else {
                    StatusCode::GONE
                }
            }
        },
    );
    tokio::spawn(async move {
        let _ = axum::serve(push_listener, push_router).await;
    });

    let srv = spawn_test_server(|cfg, _| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let cookie = login_admin(&client, &srv).await;

    let cfg_on: serde_json::Value = client
        .get(srv.url("/api/hub/notifications/push/config"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("push config on")
        .json()
        .await
        .expect("push config on json");
    assert_eq!(cfg_on["enabled"], true);
    let pub_key = cfg_on["public_key"].as_str().expect("vapid public key");
    assert_eq!(pub_key.len(), 87);

    // Valid RFC 8291 Appendix A uncompressed P-256 recipient public key and 16-byte auth secret.
    let p256dh =
        "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
    let auth_secret = "BTBZMqHH6r4Tts7J_aSIgg";

    // Metadata IP endpoint is rejected by SSRF validation even with loopback test mode enabled.
    let ssrf_resp = client
        .post(srv.url("/api/hub/notifications/push/subscribe"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "endpoint": "https://169.254.169.254/latest/meta-data",
            "keys": { "p256dh": p256dh, "auth": auth_secret }
        }))
        .send()
        .await
        .expect("ssrf subscribe");
    assert_eq!(ssrf_resp.status(), StatusCode::BAD_REQUEST);

    // Subscribe to loopback stub push endpoint.
    let endpoint = format!("http://{push_addr}/push/sub-1");
    let sub_resp = client
        .post(srv.url("/api/hub/notifications/push/subscribe"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "endpoint": endpoint,
            "keys": { "p256dh": p256dh, "auth": auth_secret }
        }))
        .send()
        .await
        .expect("subscribe");
    assert_eq!(sub_resp.status(), StatusCode::OK);
    let sub_json: serde_json::Value = sub_resp.json().await.expect("sub json");
    assert_eq!(sub_json["subscription_count"], 1);

    // Fetch admin user id and trigger first notification -> 201 Created with aes128gcm + vapid.
    let me: serde_json::Value = client
        .get(srv.url("/api/hub/auth/me"))
        .header("Cookie", &cookie)
        .send()
        .await
        .expect("auth me")
        .json()
        .await
        .expect("me json");
    let admin_id = me["user"]["id"].as_str().expect("admin id").to_string();

    let state_1 = Arc::clone(&srv._state);
    let uid_1 = admin_id.clone();
    tokio::task::spawn_blocking(move || {
        mchub_server::notifications::notify_user(
            &state_1,
            &uid_1,
            mchub_models::NotificationKind::Mention,
            "Mentioned in #movies",
            "Check out the 4K stream",
            "/discuss",
            None,
        );
    })
    .await
    .expect("notify 1");

    for _ in 0..40 {
        if captured.lock().await.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let (enc, auth_hdr, body_len) = captured
        .lock()
        .await
        .clone()
        .expect("expected push delivery");
    assert_eq!(enc, "aes128gcm");
    assert!(auth_hdr.starts_with("vapid t="));
    assert!(auth_hdr.contains(&format!(", k={pub_key}")));
    assert!(body_len > 86);

    // Second notification receives 410 Gone and automatically prunes the subscription.
    let state_2 = Arc::clone(&srv._state);
    tokio::task::spawn_blocking(move || {
        mchub_server::notifications::notify_user(
            &state_2,
            &admin_id,
            mchub_models::NotificationKind::Mention,
            "Second ping",
            "Should trigger prune",
            "/discuss",
            None,
        );
    })
    .await
    .expect("notify 2");

    let mut pruned = false;
    for _ in 0..40 {
        let count = srv
            ._state
            .db
            .count_web_push_subscriptions(me["user"]["id"].as_str().expect("uid"))
            .expect("count subs");
        if count == 0 {
            pruned = true;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert!(pruned, "expected HTTP 410 Gone to prune stale subscription");

    // Re-subscribe and unsubscribe cleanly via REST endpoint.
    let resub = client
        .post(srv.url("/api/hub/notifications/push/subscribe"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "endpoint": endpoint,
            "keys": { "p256dh": p256dh, "auth": auth_secret }
        }))
        .send()
        .await
        .expect("resubscribe");
    assert_eq!(resub.status(), StatusCode::OK);

    let unsub: serde_json::Value = client
        .post(srv.url("/api/hub/notifications/push/unsubscribe"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({ "endpoint": endpoint }))
        .send()
        .await
        .expect("unsubscribe")
        .json()
        .await
        .expect("unsub json");
    assert_eq!(unsub["ok"], true);
    assert_eq!(unsub["subscription_count"], 0);
}
