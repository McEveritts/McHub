use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use axum::http::{header, HeaderValue};
use futures::StreamExt;
use mchub_models::{
    AuthSessionsResponse, BackupFileInfo, LoginRequest, RevokeOtherSessionsResponse,
    RevokeSessionResponse, SessionResponse, WsServerEvent,
};
use mchub_server::{
    auth::{derive_device_label, truncate_ip_prefix},
    build_router,
    config::Config,
    crypto::Crypto,
    db::{Db, LATEST_SCHEMA_VERSION},
    state::AppState,
};
use rusqlite::Connection;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, protocol::frame::coding::CloseCode, Message as WsMsg,
};

struct TestServer {
    addr: SocketAddr,
    origin: String,
    data_dir: PathBuf,
    state: Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

async fn spawn_test_server(
    demo_mode: bool,
    customize: impl FnOnce(&mut Config, &std::path::Path),
) -> TestServer {
    let temp = tempfile::tempdir().expect("create tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&data_dir).expect("create data_dir");
    std::fs::create_dir_all(&dist_dir).expect("create dist_dir");
    std::fs::write(
        dist_dir.join("index.html"),
        "<!doctype html><html><head><title>McHub</title></head><body></body></html>",
    )
    .expect("write dummy index.html");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("listener addr");
    let origin = format!("http://{addr}");

    let mut config = Config::default_for_tests(addr, data_dir.clone(), dist_dir.clone());
    config.public_origin = Some(origin.clone());
    config.session_secret =
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = demo_mode;
    customize(&mut config, &dist_dir);

    let state = AppState::new(config).expect("init AppState");
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve test router");
    });

    TestServer {
        addr,
        origin,
        data_dir,
        state,
        _temp: temp,
    }
}

fn raw_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .build()
        .expect("build reqwest client")
}

fn extract_mchub_cookie(headers: &reqwest::header::HeaderMap) -> Option<String> {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(pair) = s.split(';').next() {
                if pair.starts_with("mchub_session=") {
                    return Some(pair.to_string());
                }
            }
        }
    }
    None
}

async fn login_with_headers(
    client: &reqwest::Client,
    srv: &TestServer,
    username: &str,
    password: &str,
    user_agent: Option<&str>,
    xff: Option<&str>,
) -> (String, SessionResponse) {
    let mut req = client
        .post(srv.url("/api/hub/auth/login"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        });
    if let Some(ua) = user_agent {
        req = req.header(reqwest::header::USER_AGENT, ua);
    }
    if let Some(ip) = xff {
        req = req.header("X-Forwarded-For", ip);
    }
    let resp = req.send().await.expect("login request");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let cookie = extract_mchub_cookie(resp.headers()).expect("session cookie");
    let session: SessionResponse = resp.json().await.expect("parse session response");
    (cookie, session)
}

async fn connect_ws(
    srv: &TestServer,
    cookie: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let ws_url = format!("ws://{}/api/hub/ws", srv.addr);
    let mut ws_req = ws_url.into_client_request().expect("build ws request");
    ws_req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(cookie).expect("cookie header"),
    );
    ws_req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&srv.origin).expect("origin header"),
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect WebSocket");
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for Ready event"),
            msg = ws_stream.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        let ev: WsServerEvent = serde_json::from_str(&text).expect("parse Ready");
                        assert!(matches!(ev, WsServerEvent::Ready { .. }), "expected Ready, got {ev:?}");
                        break;
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame before Ready: {other:?}"),
                }
            }
        }
    }
    ws_stream
}

async fn assert_ws_closed_immediately(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("WebSocket did not close immediately on session revocation"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Close(Some(frame)))) => {
                        assert_eq!(frame.code, CloseCode::Library(4001));
                        assert_eq!(frame.reason, "session_revoked");
                        return;
                    }
                    Some(Ok(WsMsg::Close(None))) | None => return,
                    Some(Ok(WsMsg::Text(_))) | Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    Some(Err(_)) => return,
                    other => panic!("unexpected WS frame waiting for close: {other:?}"),
                }
            }
        }
    }
}

#[test]
fn ip_prefix_truncation_and_device_label_helpers() {
    assert_eq!(
        truncate_ip_prefix("203.0.113.42"),
        Some("203.0.113.0/24".to_string())
    );
    assert_eq!(
        truncate_ip_prefix("::ffff:198.51.100.77"),
        Some("198.51.100.0/24".to_string())
    );
    assert_eq!(
        truncate_ip_prefix("2001:db8:abcd:1234::5678"),
        Some("2001:db8:abcd::/48".to_string())
    );
    assert_eq!(truncate_ip_prefix("unknown"), None);

    assert_eq!(
        derive_device_label(Some(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36"
        )),
        "Chrome on macOS"
    );
    assert_eq!(
        derive_device_label(Some(
            "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1"
        )),
        "Safari on iPhone"
    );
    assert_eq!(
        derive_device_label(Some(
            "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0"
        )),
        "Firefox on Linux"
    );
    assert_eq!(
        derive_device_label(Some(
            "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36 Edg/131.0.0.0"
        )),
        "Edge on Windows"
    );
    assert_eq!(derive_device_label(None), "Web browser");
}

#[test]
fn migration_v4_to_v5_upgrades_cleanly_and_backfills_last_seen_at() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("mkdir data");
    let db_path = data_dir.join("mchub.sqlite");

    // Seed a realistic v4 database (with sessions table lacking v5 columns).
    {
        let conn = Connection::open(&db_path).expect("open v4 sqlite");
        conn.execute_batch(
            "
            PRAGMA foreign_keys = ON;
            CREATE TABLE users (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                display_name TEXT NOT NULL,
                is_admin INTEGER NOT NULL DEFAULT 0,
                primary_image_tag TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE sessions (
                token_hash TEXT PRIMARY KEY,
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                jf_token_enc BLOB NOT NULL,
                jf_device_id TEXT NOT NULL,
                seerr_cookies_enc BLOB,
                seerr_username TEXT,
                seerr_email TEXT,
                seerr_last_error TEXT,
                created_at TEXT NOT NULL,
                expires_at TEXT NOT NULL
            );
            CREATE TABLE channels (
                slug TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL,
                icon TEXT NOT NULL,
                sort_order INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE user_draft_revisions (
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                scope TEXT NOT NULL,
                revision INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (user_id, scope)
            );
            INSERT INTO users (id, username, display_name, is_admin, created_at, updated_at)
            VALUES ('u-v4', 'alex', 'Alex Rivera', 0, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            INSERT INTO sessions (
                token_hash, user_id, jf_token_enc, jf_device_id, created_at, expires_at
            ) VALUES (
                'v4-legacy-hash', 'u-v4', X'010203', 'dev-v4',
                '2026-01-02T03:04:05.000Z', '2099-01-01T00:00:00.000Z'
            );
            PRAGMA user_version = 4;
            ",
        )
        .expect("seed v4 schema");
    }

    let db = Db::open(&db_path).expect("open and migrate v4 -> latest");
    assert_eq!(
        db.schema_version().expect("schema version"),
        LATEST_SCHEMA_VERSION
    );

    // Pre-migration backup should have been written before migrating v4 -> LATEST_SCHEMA_VERSION.
    let backup_dir = data_dir.join("backups");
    let expected_prefix = format!("pre-migration-v4-to-v{LATEST_SCHEMA_VERSION}-");
    let pre_mig_files: Vec<String> = std::fs::read_dir(&backup_dir)
        .expect("read backups dir")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(&expected_prefix) && n.ends_with(".sqlite"))
        .collect();
    assert_eq!(
        pre_mig_files.len(),
        1,
        "expected one {expected_prefix}* backup, got {pre_mig_files:?}"
    );

    // Existing v4 session has last_seen_at backfilled from created_at and null UA/ip_prefix.
    let sessions = db
        .list_user_sessions("u-v4")
        .expect("list migrated sessions");
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].token_hash, "v4-legacy-hash");
    assert_eq!(sessions[0].last_seen_at, "2026-01-02T03:04:05.000Z");
    assert_eq!(sessions[0].user_agent, None);
    assert_eq!(sessions[0].ip_prefix, None);
}

#[tokio::test]
async fn session_lifecycle_list_revoke_one_revoke_others_ws_disconnect_and_isolation() {
    let srv = spawn_test_server(true, |cfg, _| {
        cfg.trust_proxy = true;
    })
    .await;
    let client = raw_http_client();

    // Sign in as alex from two distinct devices/IPs + a third session.
    let (cookie_a, sess_a) = login_with_headers(
        &client,
        &srv,
        "alex",
        "demo",
        Some("Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/131.0.0.0 Safari/537.36"),
        Some("203.0.113.42"),
    )
    .await;
    // Follow-up check: demo Seerr email uses RFC 2606 @demo.example.com (never @hub.local).
    assert_eq!(sess_a.seerr.email.as_deref(), Some("alex@demo.example.com"));

    let (cookie_b, _) = login_with_headers(
        &client,
        &srv,
        "alex",
        "demo",
        Some("Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Safari/604.1"),
        Some("2001:db8:abcd:9999::42"),
    )
    .await;
    let (cookie_c, _) = login_with_headers(
        &client,
        &srv,
        "alex",
        "demo",
        Some("Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Firefox/132.0"),
        Some("198.51.100.19"),
    )
    .await;

    // Also sign in as sam to verify cross-user isolation.
    let (cookie_sam, _) = login_with_headers(
        &client,
        &srv,
        "sam",
        "demo",
        Some("Mozilla/5.0 (Windows NT 10.0) Edg/131.0.0.0"),
        Some("192.0.2.55"),
    )
    .await;

    let raw_token_a = cookie_a.strip_prefix("mchub_session=").unwrap();
    let hash_a = Crypto::hash_token(raw_token_a);
    let raw_token_b = cookie_b.strip_prefix("mchub_session=").unwrap();
    let hash_b = Crypto::hash_token(raw_token_b);
    let raw_token_c = cookie_c.strip_prefix("mchub_session=").unwrap();
    let hash_c = Crypto::hash_token(raw_token_c);

    // Connect WebSockets for all three of alex's sessions.
    let mut ws_a = connect_ws(&srv, &cookie_a).await;
    let mut ws_b = connect_ws(&srv, &cookie_b).await;
    let mut ws_c = connect_ws(&srv, &cookie_c).await;

    // 1. List sessions from session A.
    let list_resp = client
        .get(srv.url("/api/hub/auth/sessions"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .send()
        .await
        .expect("list sessions");
    assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        list_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let listed: AuthSessionsResponse = list_resp.json().await.expect("parse sessions list");
    assert_eq!(listed.sessions.len(), 3);
    assert!(listed.sessions[0].is_current);
    assert_eq!(listed.sessions.iter().filter(|s| s.is_current).count(), 1);

    for s in &listed.sessions {
        assert_ne!(s.id, raw_token_a);
        assert_ne!(s.id, hash_a);
        assert_ne!(s.id, raw_token_b);
        assert_ne!(s.id, hash_b);
        assert_ne!(s.id, raw_token_c);
        assert_ne!(s.id, hash_c);
        assert!(!s.created_at.is_empty());
        assert!(!s.last_seen_at.is_empty());
        assert!(!s.expires_at.is_empty());
    }

    let info_a = listed
        .sessions
        .iter()
        .find(|s| s.is_current)
        .expect("current session A");
    assert_eq!(info_a.device_label, "Chrome on macOS");
    assert_eq!(info_a.ip_prefix.as_deref(), Some("203.0.113.0/24"));

    let info_b = listed
        .sessions
        .iter()
        .find(|s| s.device_label == "Safari on iPhone")
        .expect("session B");
    assert_eq!(info_b.ip_prefix.as_deref(), Some("2001:db8:abcd::/48"));
    assert!(!info_b.is_current);

    let info_c = listed
        .sessions
        .iter()
        .find(|s| s.device_label == "Firefox on Linux")
        .expect("session C");
    assert_eq!(info_c.ip_prefix.as_deref(), Some("198.51.100.0/24"));

    // 2. Cross-user isolation: sam cannot revoke alex's session B.
    let cross_resp = client
        .delete(srv.url(&format!("/api/hub/auth/sessions/{}", info_b.id)))
        .header(reqwest::header::COOKIE, &cookie_sam)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("cross-user delete");
    assert_eq!(cross_resp.status(), reqwest::StatusCode::NOT_FOUND);

    // 3. CSRF rejection on DELETE /sessions/:id and POST /sessions/revoke-others.
    let csrf_missing_del = client
        .delete(srv.url(&format!("/api/hub/auth/sessions/{}", info_b.id)))
        .header(reqwest::header::COOKIE, &cookie_a)
        .send()
        .await
        .expect("csrf missing delete");
    assert_eq!(csrf_missing_del.status(), reqwest::StatusCode::FORBIDDEN);

    let csrf_evil_del = client
        .delete(srv.url(&format!("/api/hub/auth/sessions/{}", info_b.id)))
        .header(reqwest::header::COOKIE, &cookie_a)
        .header(reqwest::header::ORIGIN, "https://evil.example.com")
        .send()
        .await
        .expect("csrf evil delete");
    assert_eq!(csrf_evil_del.status(), reqwest::StatusCode::FORBIDDEN);

    let csrf_missing_post = client
        .post(srv.url("/api/hub/auth/sessions/revoke-others"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .send()
        .await
        .expect("csrf missing revoke-others");
    assert_eq!(csrf_missing_post.status(), reqwest::StatusCode::FORBIDDEN);

    let csrf_evil_post = client
        .post(srv.url("/api/hub/auth/sessions/revoke-others"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .header(reqwest::header::ORIGIN, "https://evil.example.com")
        .send()
        .await
        .expect("csrf evil revoke-others");
    assert_eq!(csrf_evil_post.status(), reqwest::StatusCode::FORBIDDEN);

    // 4. Revoke session B from session A.
    let del_resp = client
        .delete(srv.url(&format!("/api/hub/auth/sessions/{}", info_b.id)))
        .header(reqwest::header::COOKIE, &cookie_a)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("delete session B");
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
    let del_body: RevokeSessionResponse = del_resp.json().await.expect("parse revoke response");
    assert!(del_body.ok);
    assert_eq!(del_body.revoked_id, info_b.id);

    // Session B's WebSocket closes immediately with code 4001.
    assert_ws_closed_immediately(&mut ws_b).await;

    // Session B gets 401 on next request.
    let b_me = client
        .get(srv.url("/api/hub/auth/me"))
        .header(reqwest::header::COOKIE, &cookie_b)
        .send()
        .await
        .expect("revoked session me");
    assert_eq!(b_me.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Session A and C still work.
    let c_me = client
        .get(srv.url("/api/hub/auth/me"))
        .header(reqwest::header::COOKIE, &cookie_c)
        .send()
        .await
        .expect("session C me");
    assert_eq!(c_me.status(), reqwest::StatusCode::OK);

    // 5. Revoke all other sessions from session A (removes session C, keeps session A).
    let revoke_others_resp = client
        .post(srv.url("/api/hub/auth/sessions/revoke-others"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("revoke others");
    assert_eq!(revoke_others_resp.status(), reqwest::StatusCode::OK);
    let revoked_others: RevokeOtherSessionsResponse = revoke_others_resp
        .json()
        .await
        .expect("parse revoke others");
    assert!(revoked_others.ok);
    assert_eq!(revoked_others.revoked_count, 1);

    // Session C's WebSocket closes immediately with 4001 and gets 401 on HTTP.
    assert_ws_closed_immediately(&mut ws_c).await;
    let c_after = client
        .get(srv.url("/api/hub/auth/me"))
        .header(reqwest::header::COOKIE, &cookie_c)
        .send()
        .await
        .expect("session C after revoke-others");
    assert_eq!(c_after.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Session A remains valid and its WebSocket still answers Ping -> Pong!
    let a_after = client
        .get(srv.url("/api/hub/auth/sessions"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .send()
        .await
        .expect("list sessions after revoke-others");
    assert_eq!(a_after.status(), reqwest::StatusCode::OK);
    let remaining: AuthSessionsResponse = a_after.json().await.expect("parse remaining");
    assert_eq!(remaining.sessions.len(), 1);
    assert!(remaining.sessions[0].is_current);

    // Verify ws_a is still alive by sending a client Ping event.
    use futures::SinkExt;
    ws_a.send(WsMsg::Text(
        serde_json::to_string(&mchub_models::WsClientEvent::Ping)
            .unwrap()
            .into(),
    ))
    .await
    .expect("send ping on surviving ws_a");
    let pong_deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(pong_deadline);
    loop {
        tokio::select! {
            _ = &mut pong_deadline => panic!("surviving ws_a did not respond with Pong"),
            msg = ws_a.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        if let Ok(WsServerEvent::Pong) = serde_json::from_str(&text) {
                            break;
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected ws_a frame: {other:?}"),
                }
            }
        }
    }

    // Verify last_seen_at throttling: rapid requests keep last_seen_at stable until throttle resets.
    let first_seen = remaining.sessions[0].last_seen_at.clone();
    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = client
        .get(srv.url("/api/hub/auth/me"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .send()
        .await
        .expect("throttled me");
    let after_throttled: AuthSessionsResponse = client
        .get(srv.url("/api/hub/auth/sessions"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .send()
        .await
        .expect("list after throttled")
        .json()
        .await
        .expect("parse");
    assert_eq!(
        after_throttled.sessions[0].last_seen_at, first_seen,
        "last_seen_at should be throttled across rapid requests"
    );

    // Invalidate throttle entry -> next request updates last_seen_at.
    srv.state.session_last_seen_throttle.invalidate(&hash_a);
    tokio::time::sleep(Duration::from_millis(25)).await;
    let _ = client
        .get(srv.url("/api/hub/auth/me"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .send()
        .await
        .expect("unthrottled me");
    // That request saves last_seen_at in the background and doesn't wait for it, so list again
    // until the save has landed.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let after_refresh: AuthSessionsResponse = client
            .get(srv.url("/api/hub/auth/sessions"))
            .header(reqwest::header::COOKIE, &cookie_a)
            .send()
            .await
            .expect("list after throttle reset")
            .json()
            .await
            .expect("parse");
        if after_refresh.sessions[0].last_seen_at > first_seen {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "last_seen_at should advance once throttle expires"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn admin_backup_download_authz_traversal_rejection_and_happy_path() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = raw_http_client();

    let (admin_cookie, _) = login_with_headers(&client, &srv, "admin", "admin", None, None).await;
    let (member_cookie, _) = login_with_headers(&client, &srv, "alex", "demo", None, None).await;

    // Trigger a real SQLite backup as admin.
    let run_resp = client
        .post(srv.url("/api/hub/admin/backups/run"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("trigger backup");
    assert_eq!(run_resp.status(), reqwest::StatusCode::OK);
    let backup_info: BackupFileInfo = run_resp.json().await.expect("parse backup info");

    // Place a decoy non-backup file and a symlink inside the backups dir to verify strict list_backups validation.
    let backup_dir = srv.data_dir.join("backups");
    std::fs::write(backup_dir.join("notes.txt"), b"secret").expect("write decoy file");
    #[cfg(unix)]
    {
        let _ = std::os::unix::fs::symlink(
            srv.data_dir.join("mchub.sqlite"),
            backup_dir.join("mchub-backup-symlink.sqlite"),
        );
    }

    // 1. Unauthenticated request -> 401.
    let unauth = client
        .get(srv.url(&format!(
            "/api/hub/admin/backups/{}/download",
            backup_info.filename
        )))
        .send()
        .await
        .expect("unauth backup download");
    assert_eq!(unauth.status(), reqwest::StatusCode::UNAUTHORIZED);

    // 2. Non-admin member -> 403.
    let member_resp = client
        .get(srv.url(&format!(
            "/api/hub/admin/backups/{}/download",
            backup_info.filename
        )))
        .header(reqwest::header::COOKIE, &member_cookie)
        .send()
        .await
        .expect("member backup download");
    assert_eq!(member_resp.status(), reqwest::StatusCode::FORBIDDEN);

    // 3. Path traversal & unlisted filenames -> rejected (404/400).
    for bad_name in [
        "..%2Fmchub.sqlite",
        "..%2Fmaster.key",
        "notes.txt",
        "mchub-backup-nonexistent.sqlite",
        "mchub-backup-symlink.sqlite",
        "pre-migration-v4-to-v5.sqlite",
    ] {
        let bad_resp = client
            .get(srv.url(&format!("/api/hub/admin/backups/{bad_name}/download")))
            .header(reqwest::header::COOKIE, &admin_cookie)
            .send()
            .await
            .expect("bad backup download");
        assert!(
            bad_resp.status() == reqwest::StatusCode::NOT_FOUND
                || bad_resp.status() == reqwest::StatusCode::BAD_REQUEST,
            "expected 404/400 for {bad_name}, got {}",
            bad_resp.status()
        );
    }

    // 4. Happy path as admin: downloads exact SQLite file with required headers.
    let ok_resp = client
        .get(srv.url(&format!(
            "/api/hub/admin/backups/{}/download",
            backup_info.filename
        )))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin backup download");
    assert_eq!(ok_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        ok_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.sqlite3")
    );
    let expected_disp = format!("attachment; filename=\"{}\"", backup_info.filename);
    assert_eq!(
        ok_resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some(expected_disp.as_str())
    );
    assert_eq!(
        ok_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let body_bytes = ok_resp.bytes().await.expect("read downloaded backup bytes");
    let disk_bytes =
        std::fs::read(backup_dir.join(&backup_info.filename)).expect("read backup from disk");
    assert_eq!(body_bytes.as_ref(), disk_bytes.as_slice());
    assert!(
        body_bytes.starts_with(b"SQLite format 3\0"),
        "downloaded backup must start with SQLite header"
    );

    // Verify downloaded bytes open cleanly as a valid SQLite database.
    let verify_tmp = tempfile::NamedTempFile::new().expect("temp sqlite file");
    std::fs::write(verify_tmp.path(), &body_bytes).expect("write downloaded sqlite");
    let conn = Connection::open(verify_tmp.path()).expect("open downloaded sqlite");
    let ver: i64 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("read user_version from downloaded backup");
    assert_eq!(ver, LATEST_SCHEMA_VERSION);
}
