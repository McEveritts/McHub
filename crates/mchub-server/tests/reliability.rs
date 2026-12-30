use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        Arc,
    },
    time::{Duration, SystemTime},
};

use axum::{
    body::Body,
    extract::Path,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use futures::StreamExt;
use mchub_models::{
    ChannelMessagesResponse, ChannelsResponse, CreateIssueRequest, IssueSeverity, IssueStatus,
    IssueSummary, LoginRequest, MediaHomeResponse, MediaItem, MediaKind, MediaSearchResponse,
    MergeIssueRequest, Platform, PublicConfig, ScreenshotUploadResponse, SeerrAuthType,
    SeerrConnectRequest, SendMessageRequest, SessionResponse, ThreadResponse, UpdateIssueRequest,
    UpsertDraftRequest, VoteResponse, WsServerEvent,
};
use mchub_server::{
    backup, build_router,
    config::Config,
    db::{Db, LATEST_SCHEMA_VERSION},
    state::AppState,
    webhooks,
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
    dist_dir: PathBuf,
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
        dist_dir,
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
        .expect("build raw reqwest client")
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

async fn login_user(
    client: &reqwest::Client,
    srv: &TestServer,
    username: &str,
    password: &str,
) -> (String, SessionResponse) {
    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        })
        .send()
        .await
        .expect("login request");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let cookie = extract_mchub_cookie(resp.headers()).expect("session cookie");
    let session: SessionResponse = resp.json().await.expect("parse session response");
    (cookie, session)
}

/// Waits until every alert raised so far was delivered, or its failure recorded. A request that
/// raises an alert takes `outbox_worker_lock` before it answers, and the worker keeps it until it
/// is done. This only peeks: waiting in line for the lock would make the worker skip alerts.
/// Only safe on the single-thread test runtime: the worker lets go of the lock between passes.
async fn wait_for_alerts(state: &AppState) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while state.outbox_worker_lock.try_lock().is_err() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for the alert worker"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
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
    let ready = next_ws_event(&mut ws_stream).await;
    assert!(
        matches!(ready, WsServerEvent::Ready { .. }),
        "expected Ready event, got {ready:?}"
    );
    ws_stream
}

async fn next_ws_event(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> WsServerEvent {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for WebSocket event"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        return serde_json::from_str::<WsServerEvent>(&text)
                            .expect("parse WsServerEvent");
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame while waiting for event: {other:?}"),
                }
            }
        }
    }
}

async fn wait_for_ws_event<F>(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    mut predicate: F,
) -> WsServerEvent
where
    F: FnMut(&WsServerEvent) -> bool,
{
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for matching WS event"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        if let Ok(ev) = serde_json::from_str::<WsServerEvent>(&text) {
                            if predicate(&ev) {
                                return ev;
                            }
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame: {other:?}"),
                }
            }
        }
    }
}

fn minimal_valid_png() -> Vec<u8> {
    // 1x1 RGBA PNG generated with standard zlib deflate stream.
    fn crc32(data: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &byte in data {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    fn chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + payload.len());
        out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(payload);
        let mut crc_in = Vec::with_capacity(4 + payload.len());
        crc_in.extend_from_slice(kind);
        crc_in.extend_from_slice(payload);
        out.extend_from_slice(&crc32(&crc_in).to_be_bytes());
        out
    }
    let mut ihdr = Vec::new();
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&1u32.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    // Uncompressed zlib block for 5 bytes: filter=0 + RGBA(255,0,0,255)
    let raw = [0u8, 255, 0, 0, 255];
    let mut s1 = 1u32;
    let mut s2 = 0u32;
    for &b in &raw {
        s1 = (s1 + u32::from(b)) % 65521;
        s2 = (s2 + s1) % 65521;
    }
    let adler = (s2 << 16) | s1;
    let mut idat = vec![0x78, 0x01, 0x01, 0x05, 0x00, 0xFA, 0xFF];
    idat.extend_from_slice(&raw);
    idat.extend_from_slice(&adler.to_be_bytes());

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&chunk(b"IDAT", &idat));
    png.extend_from_slice(&chunk(b"IEND", &[]));
    png
}

#[test]
fn schema_migrations_fresh_v010_upgrade_backup_downgrade_and_unix_perms() {
    // 1. Fresh DB reaches LATEST_SCHEMA_VERSION, creates P-04 indexes, and sets 0700/0600 perms.
    let fresh_dir = tempfile::tempdir().expect("fresh tempdir");
    let fresh_data = fresh_dir.path().join("data");
    let fresh_path = fresh_data.join("mchub.sqlite");
    let fresh_db = Db::open(&fresh_path).expect("open fresh DB");
    assert_eq!(
        fresh_db.schema_version().expect("schema version"),
        LATEST_SCHEMA_VERSION
    );
    fresh_db.ping().expect("ping fresh DB");

    // Verify P-04 indexes exist.
    {
        let conn = Connection::open(&fresh_path).expect("raw open fresh");
        let index_names: Vec<String> = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'index'")
            .expect("prep")
            .query_map([], |r| r.get(0))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect");
        for expected in [
            "idx_issues_created",
            "idx_issues_media_item",
            "idx_issues_merged_into",
            "idx_chat_messages_user_created",
            "idx_issues_alert_vote_pending",
        ] {
            assert!(
                index_names.iter().any(|n| n == expected),
                "missing expected index {expected} in {index_names:?}"
            );
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let dir_mode = std::fs::metadata(&fresh_data)
            .expect("data dir meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700, "data dir must be 0700");

        let db_mode = std::fs::metadata(&fresh_path)
            .expect("db meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(db_mode, 0o600, "mchub.sqlite must be 0600");

        for suffix in ["-wal", "-shm"] {
            let sidecar = fresh_data.join(format!("mchub.sqlite{suffix}"));
            if sidecar.exists() {
                let mode = std::fs::metadata(&sidecar)
                    .expect("sidecar meta")
                    .permissions()
                    .mode()
                    & 0o777;
                assert_eq!(mode, 0o600, "sidecar {suffix} must be 0600");
            }
        }
    }
    drop(fresh_db);

    // 2. Legacy v0.1.0 DB (user_version = 0, pre-migration schema without newer columns) upgrades cleanly
    // without data loss and writes a VACUUM INTO pre-migration backup.
    let legacy_dir = tempfile::tempdir().expect("legacy tempdir");
    let legacy_data = legacy_dir.path().join("data");
    std::fs::create_dir_all(&legacy_data).expect("create legacy data dir");
    let legacy_path = legacy_data.join("mchub.sqlite");
    {
        let conn = Connection::open(&legacy_path).expect("create legacy db");
        conn.execute_batch(
            "
            PRAGMA user_version = 0;
            CREATE TABLE users (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                display_name TEXT NOT NULL,
                is_admin INTEGER NOT NULL DEFAULT 0,
                primary_image_tag TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE channels (
                slug TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL,
                icon TEXT NOT NULL,
                sort_order INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE chat_messages (
                id TEXT PRIMARY KEY,
                channel_slug TEXT NOT NULL REFERENCES channels(slug) ON DELETE CASCADE,
                parent_id TEXT REFERENCES chat_messages(id) ON DELETE CASCADE,
                thread_title TEXT,
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                body TEXT NOT NULL,
                media_ref_json TEXT,
                pinned INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                edited_at TEXT
            );
            CREATE TABLE issues (
                id TEXT PRIMARY KEY,
                reporter_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                platform TEXT NOT NULL,
                platform_details TEXT,
                media_kind TEXT NOT NULL,
                media_item_id TEXT,
                media_title TEXT NOT NULL,
                media_detail TEXT,
                symptom TEXT,
                summary TEXT NOT NULL,
                description TEXT NOT NULL,
                severity TEXT NOT NULL DEFAULT 'normal',
                status TEXT NOT NULL DEFAULT 'open',
                admin_note TEXT,
                resolved_by TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE user_drafts (
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                scope TEXT NOT NULL,
                payload_json TEXT NOT NULL,
                updated_by_device_id TEXT NOT NULL,
                updated_by_device_label TEXT NOT NULL,
                revision INTEGER NOT NULL DEFAULT 1,
                updated_at TEXT NOT NULL,
                PRIMARY KEY (user_id, scope)
            );
            INSERT INTO users VALUES ('u-legacy', 'legacy', 'Legacy Member', 0, NULL, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            INSERT INTO channels VALUES ('tv', 'TV Shows', 'TV chat', 'tv', 1);
            INSERT INTO chat_messages VALUES ('msg-legacy', 'tv', NULL, NULL, 'u-legacy', 'Hello from v0.1.0', NULL, 0, '2026-01-01T00:01:00.000Z', NULL);
            INSERT INTO issues VALUES ('iss-legacy', 'u-legacy', 'apple_tv', NULL, 'movie', NULL, 'Dune', NULL, 'Buffering', 'Dune buffering', 'Stutters at 10m', 'normal', 'open', NULL, NULL, '2026-01-01T00:02:00.000Z', '2026-01-01T00:02:00.000Z');
            INSERT INTO user_drafts VALUES ('u-legacy', 'chat:tv', '{\"body\":\"unsent\"}', 'dev-1', 'Laptop', 5, '2026-01-01T00:03:00.000Z');
            ",
        )
        .expect("seed legacy v0.1.0 schema");
    }

    let upgraded = Db::open(&legacy_path).expect("upgrade legacy DB");
    assert_eq!(
        upgraded.schema_version().expect("upgraded version"),
        LATEST_SCHEMA_VERSION
    );

    // Existing rows survived intact.
    let preserved_msg = upgraded
        .get_message("msg-legacy")
        .expect("load msg")
        .expect("legacy message preserved");
    assert_eq!(preserved_msg.body, "Hello from v0.1.0");
    let preserved_issue = upgraded
        .get_issue("iss-legacy", "u-legacy")
        .expect("load issue")
        .expect("legacy issue preserved");
    assert_eq!(preserved_issue.media_title, "Dune");

    // Seeded draft revision stayed monotonic from existing revision 5 -> 6 on clear.
    let clear_rev = upgraded
        .delete_user_draft("u-legacy", "chat:tv")
        .expect("clear legacy draft");
    assert_eq!(clear_rev, 6);

    // Pre-migration VACUUM INTO backup exists and contains the legacy message.
    let backup_files: Vec<PathBuf> = std::fs::read_dir(legacy_data.join("backups"))
        .expect("read backups dir")
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("pre-migration-v0-to-v") && n.ends_with(".sqlite"))
        })
        .collect();
    assert_eq!(
        backup_files.len(),
        1,
        "expected exactly one pre-migration backup"
    );
    let bak_conn = Connection::open(&backup_files[0]).expect("open pre-migration backup");
    let bak_body: String = bak_conn
        .query_row(
            "SELECT body FROM chat_messages WHERE id = 'msg-legacy'",
            [],
            |r| r.get(0),
        )
        .expect("query backup message");
    assert_eq!(bak_body, "Hello from v0.1.0");

    // 3. Downgrade guard refuses to open a DB with user_version > LATEST_SCHEMA_VERSION.
    drop(upgraded);
    {
        let conn = Connection::open(&legacy_path).expect("open for downgrade test");
        conn.execute_batch("PRAGMA user_version = 999;")
            .expect("bump user_version");
    }
    let err = Db::open(&legacy_path)
        .err()
        .expect("downgrade must be rejected");
    assert!(
        err.to_string().contains("refusing to downgrade"),
        "unexpected downgrade error: {err}"
    );
}

#[tokio::test]
async fn thread_newest_replies_has_more_cursor_ties_and_channel_unread_query() {
    let srv = spawn_test_server(true, |cfg, _| {
        cfg.chat_rate_limit_max = 100;
    })
    .await;
    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    // Create a thread root and 6 replies.
    let root: mchub_models::ChatMessage = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Long thread root".to_string(),
            parent_id: None,
            thread_title: Some("Long Discussion".to_string()),
            media_ref: None,
        })
        .send()
        .await
        .expect("create root")
        .json()
        .await
        .expect("parse root");

    for i in 1..=6 {
        let resp = client
            .post(srv.url("/api/hub/chat/channels/tv/messages"))
            .header(header::COOKIE, &alex_cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&SendMessageRequest {
                body: format!("Reply #{i}"),
                parent_id: Some(root.id.clone()),
                thread_title: None,
                media_ref: None,
            })
            .send()
            .await
            .expect("create reply");
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    // L-09: limit=3 returns the NEWEST 3 replies (#4, #5, #6) oldest-to-newest and has_more=true.
    let windowed: ThreadResponse = client
        .get(srv.url(&format!(
            "/api/hub/chat/messages/{}/thread?limit=3",
            root.id
        )))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("get windowed thread")
        .json()
        .await
        .expect("parse windowed thread");
    assert!(windowed.has_more);
    let bodies: Vec<&str> = windowed.replies.iter().map(|r| r.body.as_str()).collect();
    assert_eq!(bodies, vec!["Reply #4", "Reply #5", "Reply #6"]);

    // With higher limit, all 6 replies returned and has_more=false.
    let full: ThreadResponse = client
        .get(srv.url(&format!(
            "/api/hub/chat/messages/{}/thread?limit=20",
            root.id
        )))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("get full thread")
        .json()
        .await
        .expect("parse full thread");
    assert!(!full.has_more);
    assert_eq!(full.replies.len(), 6);
    assert_eq!(full.replies[0].body, "Reply #1");
    assert_eq!(full.replies[5].body, "Reply #6");

    // L-11: Insert two legacy rows with identical created_at timestamps in #live-tv at a page boundary,
    // plus normal rapid messages, and verify composite `next_before` pagination never skips a tie.
    {
        let conn = Connection::open(srv.data_dir.join("mchub.sqlite")).expect("open sqlite");
        for (id, body) in [
            ("tie-msg-1", "Tie alpha"),
            ("tie-msg-2", "Tie beta"),
            ("tie-msg-3", "Tie gamma"),
        ] {
            conn.execute(
                "INSERT INTO chat_messages (id, channel_slug, parent_id, thread_title, user_id, body, media_ref_json, pinned, created_at, edited_at)
                 VALUES (?1, 'live-tv', NULL, NULL, 'demo-alex', ?2, NULL, 0, '2026-06-01T12:00:00.000Z', NULL)",
                rusqlite::params![id, body],
            )
            .expect("insert tied row");
        }
    }

    let mut seen_ids = Vec::new();
    let mut cursor: Option<String> = None;
    loop {
        let mut url = srv.url("/api/hub/chat/channels/live-tv/messages?limit=2");
        if let Some(ref c) = cursor {
            url.push_str(&format!("&before={}", urlencoding::encode(c)));
        }
        let page: ChannelMessagesResponse = client
            .get(&url)
            .header(header::COOKIE, &alex_cookie)
            .send()
            .await
            .expect("paginate live-tv")
            .json()
            .await
            .expect("parse page");
        for m in &page.messages {
            assert!(
                !seen_ids.contains(&m.id),
                "duplicate message {} across pages",
                m.id
            );
            seen_ids.push(m.id.clone());
        }
        if !page.has_more {
            break;
        }
        cursor = page.next_before;
        assert!(cursor.is_some(), "has_more=true must provide next_before");
    }
    for id in ["tie-msg-1", "tie-msg-2", "tie-msg-3"] {
        assert!(
            seen_ids.iter().any(|s| s == id),
            "same-millisecond message {id} was skipped during pagination"
        );
    }

    // P-08: Verify refactored CHANNEL_USER_SELECT returns accurate unread counts for admin.
    let channels_before: ChannelsResponse = client
        .get(srv.url("/api/hub/chat/channels"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("list channels")
        .json()
        .await
        .expect("parse channels");
    let tv_before = channels_before
        .channels
        .iter()
        .find(|c| c.slug == "tv")
        .expect("tv channel");
    assert!(tv_before.unread_count >= 1);
    assert!(tv_before.message_count >= 1);
}

#[test]
fn draft_revisions_are_strictly_monotonic_across_clear_and_recreate() {
    let dir = tempfile::tempdir().expect("tempdir");
    let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
    db.upsert_user("u1", "alex", "Alex", false, None)
        .expect("upsert user");

    let req = |text: &str| UpsertDraftRequest {
        scope: "chat:tv".to_string(),
        payload_json: format!("{{\"body\":\"{text}\"}}"),
        device_id: "dev-1".to_string(),
        device_label: "Browser".to_string(),
    };

    let d1 = db.upsert_user_draft("u1", &req("first")).expect("d1");
    let d2 = db.upsert_user_draft("u1", &req("second")).expect("d2");
    let c3 = db.delete_user_draft("u1", "chat:tv").expect("clear");
    let d4 = db.upsert_user_draft("u1", &req("after clear")).expect("d4");
    let c5 = db.delete_user_draft("u1", "chat:tv").expect("clear 2");

    assert_eq!(
        (d1.revision, d2.revision, c3, d4.revision, c5),
        (1, 2, 3, 4, 5)
    );
}

#[tokio::test]
async fn ws_per_user_routing_lag_resync_close_4000_and_seerr_per_session_isolation() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = reqwest::Client::new();

    // Two separate sessions for alex, plus one session for admin.
    let (alex_sess1, alex_session) = login_user(&client, &srv, "alex", "demo").await;
    let (alex_sess2, _) = login_user(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;
    assert_ne!(alex_sess1, alex_sess2);

    let ws_alex_s1_tab1 = connect_ws(&srv, &alex_sess1).await;
    let ws_alex_s1_tab2 = connect_ws(&srv, &alex_sess1).await;
    let ws_alex_s2 = connect_ws(&srv, &alex_sess2).await;
    let mut ws_admin = connect_ws(&srv, &admin_cookie).await;

    // P-01: Burst 600 user-scoped events to alex (exceeding the 512-slot global broadcast capacity).
    // Admin's global broadcast receiver must NOT lag or miss a subsequent global broadcast.
    for i in 0..600 {
        srv.state.chat.send_to_user(
            &alex_session.user.id,
            WsServerEvent::ChannelReadUpdated {
                channel_slug: "tv".to_string(),
                last_read_message_id: Some(format!("m-{i}")),
                unread_count: 0,
            },
        );
    }
    srv.state.chat.broadcast(WsServerEvent::Typing {
        channel: "tv".to_string(),
        parent_id: None,
        user: alex_session.user.clone(),
    });
    wait_for_ws_event(
        &mut ws_admin,
        |e| matches!(e, WsServerEvent::Typing { channel, .. } if channel == "tv"),
    )
    .await;

    // L-04: Connect Seerr on alex session 1 -> session 1 tabs get SeerrStatusUpdated, session 2 does NOT.
    // First reconnect fresh WS sockets for alex (previous burst lagged alex's 128-slot user channel).
    drop(ws_alex_s1_tab1);
    drop(ws_alex_s1_tab2);
    drop(ws_alex_s2);
    let mut ws_s1_a = connect_ws(&srv, &alex_sess1).await;
    let mut ws_s1_b = connect_ws(&srv, &alex_sess1).await;
    let mut ws_s2 = connect_ws(&srv, &alex_sess2).await;

    let conn_resp = client
        .post(srv.url("/api/hub/seerr/connect"))
        .header(header::COOKIE, &alex_sess1)
        .header(header::ORIGIN, &srv.origin)
        .json(&SeerrConnectRequest {
            username: "alex".to_string(),
            password: "demo".to_string(),
            auth_type: SeerrAuthType::Jellyfin,
        })
        .send()
        .await
        .expect("connect seerr");
    assert_eq!(conn_resp.status(), StatusCode::OK);

    wait_for_ws_event(
        &mut ws_s1_a,
        |e| matches!(e, WsServerEvent::SeerrStatusUpdated { seerr } if seerr.connected),
    )
    .await;
    wait_for_ws_event(
        &mut ws_s1_b,
        |e| matches!(e, WsServerEvent::SeerrStatusUpdated { seerr } if seerr.connected),
    )
    .await;

    // Send a marker global event and confirm ws_s2 sees the marker WITHOUT any SeerrStatusUpdated.
    srv.state.chat.broadcast(WsServerEvent::Typing {
        channel: "movies".to_string(),
        parent_id: None,
        user: alex_session.user.clone(),
    });
    loop {
        let ev = next_ws_event(&mut ws_s2).await;
        assert!(
            !matches!(ev, WsServerEvent::SeerrStatusUpdated { .. }),
            "different session must NOT receive SeerrStatusUpdated: {ev:?}"
        );
        if matches!(ev, WsServerEvent::Typing { ref channel, .. } if channel == "movies") {
            break;
        }
    }

    // L-02: Trigger broadcast lag (>512 global events) on a paused client and assert close frame 4000 "resync".
    let mut ws_lag = connect_ws(&srv, &admin_cookie).await;
    // Let the server finish entering its select loop, then flood >600 global events rapidly.
    tokio::time::sleep(Duration::from_millis(25)).await;
    for _ in 0..700 {
        srv.state.chat.broadcast(WsServerEvent::Typing {
            channel: "tv".to_string(),
            parent_id: None,
            user: alex_session.user.clone(),
        });
    }

    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for close frame 4000 resync"),
            frame = ws_lag.next() => {
                match frame {
                    Some(Ok(WsMsg::Close(Some(cf)))) => {
                        assert_eq!(cf.code, CloseCode::Library(4000));
                        assert_eq!(cf.reason, "resync");
                        break;
                    }
                    Some(Ok(WsMsg::Text(_))) | Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("expected Close(4000, resync), got {other:?}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn issues_outage_latch_severity_ratelimit_vote_redirect_outbox_retry_and_screenshot_lock() {
    #[derive(Default)]
    struct HookState {
        fail_next: AtomicBool,
        outage_hits: AtomicUsize,
        vote_hits: AtomicUsize,
    }
    let hook_state = Arc::new(HookState::default());
    let hs = Arc::clone(&hook_state);

    let hook_app = Router::new().route(
        "/discord",
        post(move |Json(val): Json<serde_json::Value>| {
            let hs = Arc::clone(&hs);
            async move {
                if hs.fail_next.load(Ordering::SeqCst) {
                    return StatusCode::INTERNAL_SERVER_ERROR;
                }
                let text = val.to_string();
                if text.contains("OUTAGE:") {
                    hs.outage_hits.fetch_add(1, Ordering::SeqCst);
                } else if text.contains("Trending issue") {
                    hs.vote_hits.fetch_add(1, Ordering::SeqCst);
                }
                StatusCode::NO_CONTENT
            }
        }),
    );
    let hook_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind hook");
    let hook_addr = hook_listener.local_addr().expect("hook addr");
    tokio::spawn(async move {
        axum::serve(hook_listener, hook_app)
            .await
            .expect("serve mock webhook");
    });

    let srv = spawn_test_server(true, |cfg, _| {
        cfg.alert_discord_webhook_url = Some(format!("http://{hook_addr}/discord"));
        cfg.alert_vote_threshold = 2;
        cfg.issue_rate_limit_max = 50;
    })
    .await;
    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &srv, "sam", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    // 1. L-06 & S-10: Outage alert fires ONCE per outage episode + severity flips rate-limited for reporter.
    let outage_issue: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: None,
            media_title: "Outage Test Show".to_string(),
            media_detail: None,
            symptom: Some("Playback error".to_string()),
            summary: None,
            description: "Stream down".to_string(),
            severity: IssueSeverity::Outage,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create outage issue")
        .json()
        .await
        .expect("parse outage issue");

    wait_for_alerts(&srv.state).await;
    assert_eq!(hook_state.outage_hits.load(Ordering::SeqCst), 1);

    // Flip Outage -> High -> Outage -> Normal -> Outage (4 changes allowed, 5th hits 429; 0 extra outage alerts!).
    for sev in [
        IssueSeverity::High,
        IssueSeverity::Outage,
        IssueSeverity::Normal,
        IssueSeverity::Outage,
    ] {
        let resp = client
            .patch(srv.url(&format!("/api/hub/issues/{}", outage_issue.id)))
            .header(header::COOKIE, &alex_cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&UpdateIssueRequest {
                status: None,
                severity: Some(sev),
                admin_note: None,
            })
            .send()
            .await
            .expect("toggle severity");
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let throttled = client
        .patch(srv.url(&format!("/api/hub/issues/{}", outage_issue.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateIssueRequest {
            status: None,
            severity: Some(IssueSeverity::Low),
            admin_note: None,
        })
        .send()
        .await
        .expect("5th severity change");
    assert_eq!(throttled.status(), StatusCode::TOO_MANY_REQUESTS);

    tokio::time::sleep(Duration::from_millis(120)).await;
    assert_eq!(
        hook_state.outage_hits.load(Ordering::SeqCst),
        1,
        "outage alert must stay latched within the same open episode"
    );

    // Admin resolves, then reopens (new episode) and escalates to Outage -> fires once more.
    assert_eq!(
        client
            .patch(srv.url(&format!("/api/hub/issues/{}", outage_issue.id)))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&UpdateIssueRequest {
                status: Some(IssueStatus::Resolved),
                severity: Some(IssueSeverity::Normal),
                admin_note: Some("Fixed".to_string()),
            })
            .send()
            .await
            .expect("resolve")
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .patch(srv.url(&format!("/api/hub/issues/{}", outage_issue.id)))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&UpdateIssueRequest {
                status: Some(IssueStatus::Open),
                severity: Some(IssueSeverity::Outage),
                admin_note: Some("Regression".to_string()),
            })
            .send()
            .await
            .expect("reopen outage")
            .status(),
        StatusCode::OK
    );
    wait_for_alerts(&srv.state).await;
    assert_eq!(
        hook_state.outage_hits.load(Ordering::SeqCst),
        2,
        "reopened outage episode should fire once"
    );

    // 2. L-08: Voting on a merged duplicate redirects the vote to the canonical issue.
    let canonical: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Web,
            platform_details: None,
            media_kind: MediaKind::Movie,
            media_item_id: None,
            media_title: "Canonical Movie".to_string(),
            media_detail: None,
            symptom: Some("Missing subtitles".to_string()),
            summary: None,
            description: "Main report".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create canonical")
        .json()
        .await
        .expect("parse canonical");

    let duplicate: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Web,
            platform_details: None,
            media_kind: MediaKind::Movie,
            media_item_id: None,
            media_title: "Canonical Movie".to_string(),
            media_detail: None,
            symptom: Some("Missing subtitles".to_string()),
            summary: None,
            description: "Duplicate report".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create dup")
        .json()
        .await
        .expect("parse dup");

    assert_eq!(
        client
            .post(srv.url(&format!("/api/hub/issues/{}/merge", duplicate.id)))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&MergeIssueRequest {
                target_issue_id: canonical.id.clone(),
                note: None,
            })
            .send()
            .await
            .expect("merge dup")
            .status(),
        StatusCode::OK
    );

    // Sam votes on the merged duplicate -> redirected to canonical!
    let redirected_vote: VoteResponse = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", duplicate.id)))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("vote on merged dup")
        .json()
        .await
        .expect("parse redirected vote");
    assert_eq!(redirected_vote.issue_id, canonical.id);
    assert!(redirected_vote.viewer_voted);
    assert_eq!(redirected_vote.vote_count, 2); // alex rolled up + sam redirected

    // 3. L-07: Transient webhook failure leaves vote-threshold alert pending and retry delivers it.
    // The redirected vote reached the threshold too: let that alert out before the webhook fails.
    wait_for_alerts(&srv.state).await;
    hook_state.fail_next.store(true, Ordering::SeqCst);
    let votes_before = hook_state.vote_hits.load(Ordering::SeqCst);

    let flaky_issue: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Android,
            platform_details: None,
            media_kind: MediaKind::Movie,
            media_item_id: None,
            media_title: "Flaky Webhook Movie".to_string(),
            media_detail: None,
            symptom: Some("Audio out of sync".to_string()),
            summary: None,
            description: "Audio drifts".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create flaky issue")
        .json()
        .await
        .expect("parse flaky issue");

    for cookie in [&alex_cookie, &sam_cookie] {
        assert_eq!(
            client
                .post(srv.url(&format!("/api/hub/issues/{}/vote", flaky_issue.id)))
                .header(header::COOKIE, cookie)
                .header(header::ORIGIN, &srv.origin)
                .send()
                .await
                .expect("vote flaky")
                .status(),
            StatusCode::OK
        );
    }
    wait_for_alerts(&srv.state).await;
    assert_eq!(hook_state.vote_hits.load(Ordering::SeqCst), votes_before);

    // Now the webhook recovers; backdate retry timestamp so outbox tick runs immediately.
    hook_state.fail_next.store(false, Ordering::SeqCst);
    {
        let conn = Connection::open(srv.data_dir.join("mchub.sqlite")).expect("open sqlite");
        let dedupe_key = format!("vote_threshold:{}:discord", flaky_issue.id);
        let pending: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM alert_outbox WHERE dedupe_key = ?1 AND status = 'pending'",
                rusqlite::params![dedupe_key],
                |r| r.get(0),
            )
            .expect("query pending");
        assert_eq!(
            pending, 1,
            "failed vote alert must stay pending in alert_outbox"
        );
        conn.execute(
            "UPDATE alert_outbox SET next_attempt_at = '2000-01-01T00:00:00.000Z' WHERE dedupe_key = ?1",
            rusqlite::params![dedupe_key],
        )
        .expect("backdate retry timestamp");
    }

    let delivered = webhooks::process_pending_vote_alerts(&srv.state).await;
    assert_eq!(delivered, 1);
    assert_eq!(
        hook_state.vote_hits.load(Ordering::SeqCst),
        votes_before + 1
    );
    // Second run has nothing due yet.
    assert_eq!(webhooks::process_pending_vote_alerts(&srv.state).await, 0);

    // 4. S-22: Reporter cannot replace or delete screenshots once triaged, and uploads are rate-limited.
    let png = minimal_valid_png();
    let up_open = client
        .post(srv.url(&format!("/api/hub/issues/{}/screenshot", flaky_issue.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .header(header::CONTENT_TYPE, "image/png")
        .body(png.clone())
        .send()
        .await
        .expect("upload open screenshot");
    assert_eq!(up_open.status(), StatusCode::OK);

    // Admin triages issue to Investigating.
    assert_eq!(
        client
            .patch(srv.url(&format!("/api/hub/issues/{}", flaky_issue.id)))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&UpdateIssueRequest {
                status: Some(IssueStatus::Investigating),
                severity: None,
                admin_note: None,
            })
            .send()
            .await
            .expect("triage issue")
            .status(),
        StatusCode::OK
    );

    // Reporter is blocked from replacing or deleting screenshot after triage.
    assert_eq!(
        client
            .post(srv.url(&format!("/api/hub/issues/{}/screenshot", flaky_issue.id)))
            .header(header::COOKIE, &alex_cookie)
            .header(header::ORIGIN, &srv.origin)
            .header(header::CONTENT_TYPE, "image/png")
            .body(png.clone())
            .send()
            .await
            .expect("reporter post triaged screenshot")
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .delete(srv.url(&format!("/api/hub/issues/{}/screenshot", flaky_issue.id)))
            .header(header::COOKIE, &alex_cookie)
            .header(header::ORIGIN, &srv.origin)
            .send()
            .await
            .expect("reporter delete triaged screenshot")
            .status(),
        StatusCode::FORBIDDEN
    );

    // Admin can still remove the screenshot on a triaged issue.
    assert_eq!(
        client
            .delete(srv.url(&format!("/api/hub/issues/{}/screenshot", flaky_issue.id)))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &srv.origin)
            .send()
            .await
            .expect("admin delete triaged screenshot")
            .status(),
        StatusCode::OK
    );

    // Reporter upload burst rate-limiting (already used 1 of 6 in window -> next 5 succeed, 6th hits 429).
    let open_for_burst: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Web,
            platform_details: None,
            media_kind: MediaKind::General,
            media_item_id: None,
            media_title: "Screenshot Rate Limit Test".to_string(),
            media_detail: None,
            symptom: Some("Other".to_string()),
            summary: None,
            description: "Testing upload rate limit".to_string(),
            severity: IssueSeverity::Low,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create burst issue")
        .json()
        .await
        .expect("parse burst issue");

    for _ in 0..5 {
        let resp = client
            .post(srv.url(&format!("/api/hub/issues/{}/screenshot", open_for_burst.id)))
            .header(header::COOKIE, &alex_cookie)
            .header(header::ORIGIN, &srv.origin)
            .header(header::CONTENT_TYPE, "image/png")
            .body(png.clone())
            .send()
            .await
            .expect("upload within limit");
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let rate_limited = client
        .post(srv.url(&format!("/api/hub/issues/{}/screenshot", open_for_burst.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .header(header::CONTENT_TYPE, "image/png")
        .body(png)
        .send()
        .await
        .expect("upload over limit");
    assert_eq!(rate_limited.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[test]
fn backup_schedule_recovers_after_frequent_restarts() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut cfg = Config::default_for_tests(
        "127.0.0.1:0".parse().unwrap(),
        temp.path().join("data"),
        temp.path().join("dist"),
    );
    cfg.backup_enabled = true;
    cfg.backup_interval_hours = 1;
    let state = AppState::new(cfg.clone()).expect("init AppState");

    // No backups yet -> due immediately (Duration::ZERO).
    assert_eq!(backup::next_backup_delay(&cfg), Duration::ZERO);

    // Take a backup -> next delay should be near 1 hour (> 50 minutes).
    let info = backup::run_backup(&state, None).expect("run backup");
    let delay_fresh = backup::next_backup_delay(&cfg);
    assert!(
        delay_fresh > Duration::from_secs(3000) && delay_fresh <= Duration::from_secs(3600),
        "expected delay near 3600s, got {delay_fresh:?}"
    );

    // Backdate the newest backup file's mtime to 2 hours ago -> due immediately on next boot!
    let backup_path = cfg.backup_dir().join(&info.filename);
    let old_time = SystemTime::now() - Duration::from_secs(2 * 3600);
    std::fs::OpenOptions::new()
        .write(true)
        .open(&backup_path)
        .expect("open backup")
        .set_modified(old_time)
        .expect("set mtime");
    assert_eq!(backup::next_backup_delay(&cfg), Duration::ZERO);
}

#[tokio::test]
async fn jellyfin_home_cache_ingest_invalidation_image_streaming_and_media_endpoints() {
    let info_hits = Arc::new(AtomicUsize::new(0));
    let programs_hits = Arc::new(AtomicUsize::new(0));
    let png_bytes = Arc::new(minimal_valid_png());

    let now = Utc::now();
    let cur_start = (now - ChronoDuration::minutes(15)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let cur_end = (now + ChronoDuration::minutes(15)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let next_start = (now + ChronoDuration::minutes(20)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let next_end = (now + ChronoDuration::minutes(50)).to_rfc3339_opts(SecondsFormat::Secs, true);

    let info_hits_c = Arc::clone(&info_hits);
    let programs_hits_c = Arc::clone(&programs_hits);
    let png_item = Arc::clone(&png_bytes);
    let png_avatar = Arc::clone(&png_bytes);

    let jf_router = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|| async {
                Json(serde_json::json!({
                    "AccessToken": "jf-tok-reliability",
                    "User": {
                        "Id": "jf-user-1",
                        "Name": "tester",
                        "PrimaryImageTag": "tag1",
                        "Policy": { "IsAdministrator": true }
                    }
                }))
            }),
        )
        .route(
            "/System/Info/Public",
            get(move || {
                let hits = Arc::clone(&info_hits_c);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    Json(serde_json::json!({
                        "ServerName": "MockFin",
                        "Version": "10.10.7"
                    }))
                }
            }),
        )
        .route(
            "/Items/Counts",
            get(|| async {
                Json(serde_json::json!({
                    "MovieCount": 10,
                    "SeriesCount": 5,
                    "EpisodeCount": 50
                }))
            }),
        )
        .route(
            "/Users/{uid}/Items/Resume",
            get(|| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/Users/{uid}/Items",
            get(|| async {
                Json(serde_json::json!({
                    "Items": [{
                        "Id": "mov-1",
                        "Name": "Interstellar",
                        "Type": "Movie",
                        "ProductionYear": 2014
                    }]
                }))
            }),
        )
        .route(
            "/LiveTv/Channels",
            get({
                let cs = cur_start.clone();
                let ce = cur_end.clone();
                move || {
                    let cs = cs.clone();
                    let ce = ce.clone();
                    async move {
                        Json(serde_json::json!({
                            "Items": [{
                                "Id": "ch-1",
                                "Name": "News 24",
                                "Type": "TvChannel",
                                "Number": "101",
                                "CurrentProgram": {
                                    "Name": "Evening News",
                                    "StartDate": cs,
                                    "EndDate": ce
                                }
                            }]
                        }))
                    }
                }
            }),
        )
        .route(
            "/LiveTv/Programs",
            get({
                let ns = next_start.clone();
                let ne = next_end.clone();
                move || {
                    let hits = Arc::clone(&programs_hits_c);
                    let ns = ns.clone();
                    let ne = ne.clone();
                    async move {
                        hits.fetch_add(1, Ordering::SeqCst);
                        Json(serde_json::json!({
                            "Items": [{
                                "ChannelId": "ch-1",
                                "Name": "Late Show",
                                "StartDate": ns,
                                "EndDate": ne
                            }]
                        }))
                    }
                }
            }),
        )
        .route(
            "/Items/{item_id}/Images/Primary",
            get(move |Path(item_id): Path<String>| {
                let png = Arc::clone(&png_item);
                async move {
                    match item_id.as_str() {
                        "mov-1" => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "image/png")],
                            (*png).clone(),
                        )
                            .into_response(),
                        "bad-svg" => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "image/svg+xml")],
                            b"<svg/>".to_vec(),
                        )
                            .into_response(),
                        "too-big" => Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "image/png")
                            .header(header::CONTENT_LENGTH, "15000000")
                            .body(Body::from_stream(futures::stream::pending::<
                                Result<bytes::Bytes, std::io::Error>,
                            >()))
                            .unwrap(),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        )
        .route(
            "/Users/{user_id}/Images/Primary",
            get(move |Path(user_id): Path<String>| {
                let png = Arc::clone(&png_avatar);
                async move {
                    if user_id == "jf-user-1" {
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "image/png")],
                            (*png).clone(),
                        )
                            .into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                }
            }),
        );

    let jf_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind jf");
    let jf_addr = jf_listener.local_addr().expect("jf addr");
    tokio::spawn(async move {
        axum::serve(jf_listener, jf_router)
            .await
            .expect("serve mock jf");
    });

    let srv = spawn_test_server(false, |cfg, _| {
        cfg.jellyfin_url = Some(format!("http://{jf_addr}"));
        cfg.ingest_webhook_secret = Some("ingest-secret-123".to_string());
        cfg.ingest_debounce_secs = 0;
    })
    .await;
    let client = reqwest::Client::new();
    let (cookie, session) = login_user(&client, &srv, "tester", "secret").await;

    // 1. First /media/home hits Jellyfin concurrently (including /LiveTv/Programs) and caches response.
    let home1: MediaHomeResponse = client
        .get(srv.url("/api/hub/media/home"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("home 1")
        .json()
        .await
        .expect("parse home 1");
    assert!(home1.jellyfin_online);
    assert_eq!(home1.jellyfin_server_name.as_deref(), Some("MockFin"));
    assert_eq!(home1.live_channels.len(), 1);
    assert_eq!(
        home1.live_channels[0].next_program.as_deref(),
        Some("Late Show")
    );
    assert_eq!(info_hits.load(Ordering::SeqCst), 1);
    assert_eq!(programs_hits.load(Ordering::SeqCst), 1);

    // 2. Second /media/home within TTL hits per-user cache (0 extra upstream calls).
    let home2: MediaHomeResponse = client
        .get(srv.url("/api/hub/media/home"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("home 2")
        .json()
        .await
        .expect("parse home 2");
    assert_eq!(home2.library.movies_count, 10);
    assert_eq!(info_hits.load(Ordering::SeqCst), 1);

    // 3. Ingest event invalidates the home cache.
    let ingest_resp = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header("X-McHub-Webhook-Secret", "ingest-secret-123")
        .json(&serde_json::json!({
            "eventType": "Download",
            "movie": { "title": "Arrival", "year": 2016 }
        }))
        .send()
        .await
        .expect("ingest webhook");
    assert_eq!(ingest_resp.status(), StatusCode::ACCEPTED);
    let _ = srv.state.just_added_batcher.flush_all(&srv.state).await;
    // The batcher's own task may have taken the batch first and still be publishing it. The limit
    // stays below the 20 s after which the cache entry expires by itself.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while srv
        .state
        .media_home_cache
        .get_fresh(&session.user.id)
        .is_some()
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "ingest did not invalidate the home cache"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }

    let _home3: MediaHomeResponse = client
        .get(srv.url("/api/hub/media/home"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("home 3")
        .json()
        .await
        .expect("parse home 3");
    assert_eq!(info_hits.load(Ordering::SeqCst), 2);

    // 4. Streaming image proxy: valid PNG streams cleanly; SVG rejected 502; >10 MiB rejected 413.
    let img_ok = client
        .get(srv.url("/api/hub/media/image/mov-1"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("image ok");
    assert_eq!(img_ok.status(), StatusCode::OK);
    assert_eq!(
        img_ok
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/png")
    );
    assert_eq!(
        img_ok.bytes().await.expect("image bytes").as_ref(),
        png_bytes.as_slice()
    );

    let img_svg = client
        .get(srv.url("/api/hub/media/image/bad-svg"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("image svg");
    assert_eq!(img_svg.status(), StatusCode::BAD_GATEWAY);

    let img_big = client
        .get(srv.url("/api/hub/media/image/too-big"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("image too big");
    assert_eq!(img_big.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // 5. P-13 parity: /users/:id/avatar, /media/search, /media/live.
    let avatar_ok = client
        .get(srv.url("/api/hub/users/jf-user-1/avatar"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("avatar ok");
    assert_eq!(avatar_ok.status(), StatusCode::OK);
    assert_eq!(
        avatar_ok.bytes().await.expect("avatar bytes").as_ref(),
        png_bytes.as_slice()
    );
    let avatar_missing = client
        .get(srv.url("/api/hub/users/no-such-user/avatar"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("avatar missing");
    assert_eq!(avatar_missing.status(), StatusCode::NOT_FOUND);

    let search: MediaSearchResponse = client
        .get(srv.url("/api/hub/media/search?q=Interstellar&kind=movie"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("media search")
        .json()
        .await
        .expect("parse search");
    assert_eq!(search.items.len(), 1);
    assert_eq!(search.items[0].title, "Interstellar");

    // Chat media tags used to send `kind=all`; it must mean "no filter", not a 400.
    let search_all: MediaSearchResponse = client
        .get(srv.url("/api/hub/media/search?q=Interstellar&kind=all"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("media search all")
        .error_for_status()
        .expect("kind=all accepted")
        .json()
        .await
        .expect("parse search all");
    assert_eq!(search_all.items.len(), 1);
    assert_eq!(search_all.items[0].title, "Interstellar");

    let search_bogus = client
        .get(srv.url("/api/hub/media/search?q=Interstellar&kind=bogus"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("media search bogus");
    assert_eq!(search_bogus.status(), StatusCode::BAD_REQUEST);

    let live: Vec<MediaItem> = client
        .get(srv.url("/api/hub/media/live"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("media live")
        .json()
        .await
        .expect("parse live");
    assert_eq!(live.len(), 1);
    assert_eq!(live[0].next_program.as_deref(), Some("Late Show"));
}

#[tokio::test]
async fn static_compression_caching_ready_health_auth_logout_me_and_issue_delete() {
    let srv = spawn_test_server(true, |_, dist_dir| {
        let large_js = format!("console.log('{}');\n", "mchub-payload-".repeat(256));
        std::fs::write(dist_dir.join("mchub-web-0123456789abcdef.js"), &large_js)
            .expect("write hashed js");
        std::fs::write(
            dist_dir.join("mchub-web-0123456789abcdef_bg.wasm"),
            [0x00u8, 0x61, 0x73, 0x6D].repeat(512),
        )
        .expect("write hashed wasm");
        std::fs::write(
            dist_dir.join("mchub-0123456789abcdef.css"),
            "body { color: #fff; }\n".repeat(128),
        )
        .expect("write hashed css");
        std::fs::write(
            dist_dir.join("sw.js"),
            "self.addEventListener('fetch', () => {});",
        )
        .expect("write sw.js");
        std::fs::write(dist_dir.join("manifest.webmanifest"), r#"{"name":"McHub"}"#)
            .expect("write manifest");
        std::fs::write(dist_dir.join("pwa-register.js"), "// register")
            .expect("write pwa-register");
        let bridges = dist_dir.join("snippets/mchub-web-0123456789abcdef/js");
        std::fs::create_dir_all(&bridges).expect("create snippets");
        std::fs::write(bridges.join("music-bridge.js"), "export const a = 1;")
            .expect("write bridge");
        std::fs::write(
            bridges.join("music-bridge-0123456789abcdef.js"),
            "export const hashedBridge = true;\n".repeat(32),
        )
        .expect("write hashed bridge");
    })
    .await;

    let raw = raw_http_client();

    // 1. P-09: no-cache on entry/SW/manifest files and on the JavaScript bridges, whose address
    //    does not change with their content; immutable on trunk-hashed assets.
    for path in [
        "/index.html",
        "/sw.js",
        "/manifest.webmanifest",
        "/pwa-register.js",
        "/snippets/mchub-web-0123456789abcdef/js/music-bridge.js",
    ] {
        let resp = raw.get(srv.url(path)).send().await.expect("fetch no-cache");
        assert_eq!(resp.status(), StatusCode::OK, "path {path}");
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache"),
            "expected no-cache for {path}"
        );
    }

    for path in [
        "/mchub-web-0123456789abcdef.js",
        "/mchub-web-0123456789abcdef_bg.wasm",
        "/mchub-0123456789abcdef.css",
        "/snippets/mchub-web-0123456789abcdef/js/music-bridge-0123456789abcdef.js",
    ] {
        let resp = raw
            .get(srv.url(path))
            .header(header::ACCEPT_ENCODING, "gzip")
            .send()
            .await
            .expect("fetch hashed gzip");
        assert_eq!(resp.status(), StatusCode::OK, "path {path}");
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable"),
            "expected immutable cache for {path}"
        );
        assert_eq!(
            resp.headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip"),
            "expected gzip encoding for {path}"
        );
        assert!(resp.headers().contains_key(header::CONTENT_SECURITY_POLICY));
        assert_eq!(
            resp.headers()
                .get(header::X_CONTENT_TYPE_OPTIONS)
                .and_then(|v| v.to_str().ok()),
            Some("nosniff")
        );
    }

    // Verify brotli compression works as well.
    let br_resp = raw
        .get(srv.url("/mchub-web-0123456789abcdef.js"))
        .header(header::ACCEPT_ENCODING, "br")
        .send()
        .await
        .expect("fetch hashed br");
    assert_eq!(br_resp.status(), StatusCode::OK);
    assert_eq!(
        br_resp
            .headers()
            .get(header::CONTENT_ENCODING)
            .and_then(|v| v.to_str().ok()),
        Some("br")
    );

    // 2. G-06 & P-13: /health, /config, and /ready (200 when dist/index.html exists, 503 when missing).
    let health = raw
        .get(srv.url("/api/hub/health"))
        .send()
        .await
        .expect("health");
    assert_eq!(health.status(), StatusCode::OK);
    let health_json: serde_json::Value = health.json().await.expect("parse health");
    assert_eq!(health_json["status"], "ok");

    let cfg: PublicConfig = raw
        .get(srv.url("/api/hub/config"))
        .send()
        .await
        .expect("config")
        .json()
        .await
        .expect("parse config");
    assert!(cfg.demo_mode);

    let ready_ok = raw
        .get(srv.url("/api/hub/ready"))
        .send()
        .await
        .expect("ready ok");
    assert_eq!(ready_ok.status(), StatusCode::OK);
    let ready_json: serde_json::Value = ready_ok.json().await.expect("parse ready");
    assert_eq!(ready_json["status"], "ready");

    // Remove dist/index.html -> /ready returns 503 with reason, while /health stays 200.
    std::fs::remove_file(srv.dist_dir.join("index.html")).expect("remove index.html");
    let ready_fail = raw
        .get(srv.url("/api/hub/ready"))
        .send()
        .await
        .expect("ready fail");
    assert_eq!(ready_fail.status(), StatusCode::SERVICE_UNAVAILABLE);
    let fail_json: serde_json::Value = ready_fail.json().await.expect("parse ready fail");
    assert_eq!(fail_json["status"], "not_ready");
    assert!(
        fail_json["reason"]
            .as_str()
            .unwrap_or("")
            .contains("index.html"),
        "expected reason mentioning index.html, got {fail_json}"
    );
    assert_eq!(
        raw.get(srv.url("/api/hub/health"))
            .send()
            .await
            .expect("health still ok")
            .status(),
        StatusCode::OK
    );

    // 3. P-13: /auth/me before logout -> 200; /auth/logout -> 200; /auth/me after logout -> 401.
    let client = reqwest::Client::new();
    let (alex_cookie, alex_session) = login_user(&client, &srv, "alex", "demo").await;

    let me_ok = client
        .get(srv.url("/api/hub/auth/me"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("auth me");
    assert_eq!(me_ok.status(), StatusCode::OK);
    let me_body: SessionResponse = me_ok.json().await.expect("parse me");
    assert_eq!(me_body.user.id, alex_session.user.id);

    let logout_resp = client
        .post(srv.url("/api/hub/auth/logout"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("auth logout");
    assert_eq!(logout_resp.status(), StatusCode::OK);

    let me_after = client
        .get(srv.url("/api/hub/auth/me"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("auth me after logout");
    assert_eq!(me_after.status(), StatusCode::UNAUTHORIZED);

    // 4. P-13: DELETE /api/hub/issues/:id deletes issue AND removes its screenshot file from disk.
    let (fresh_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let created: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &fresh_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Web,
            platform_details: None,
            media_kind: MediaKind::Movie,
            media_item_id: None,
            media_title: "Delete Cleanup Movie".to_string(),
            media_detail: None,
            symptom: Some("Buffering or stuttering".to_string()),
            summary: None,
            description: "Will be deleted".to_string(),
            severity: IssueSeverity::Low,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue for delete")
        .json()
        .await
        .expect("parse created issue");

    let uploaded: ScreenshotUploadResponse = client
        .post(srv.url(&format!("/api/hub/issues/{}/screenshot", created.id)))
        .header(header::COOKIE, &fresh_cookie)
        .header(header::ORIGIN, &srv.origin)
        .header(header::CONTENT_TYPE, "image/png")
        .body(minimal_valid_png())
        .send()
        .await
        .expect("upload screenshot")
        .json()
        .await
        .expect("parse upload");
    assert!(uploaded.issue.has_screenshot);

    let uploads_dir = srv.data_dir.join("uploads").join("issues");
    let files_before: Vec<_> = std::fs::read_dir(&uploads_dir)
        .expect("read uploads dir")
        .flatten()
        .collect();
    assert_eq!(files_before.len(), 1);

    let del = client
        .delete(srv.url(&format!("/api/hub/issues/{}", created.id)))
        .header(header::COOKIE, &fresh_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("delete issue");
    assert_eq!(del.status(), StatusCode::OK);

    let get_after = client
        .get(srv.url(&format!("/api/hub/issues/{}", created.id)))
        .header(header::COOKIE, &fresh_cookie)
        .send()
        .await
        .expect("get deleted issue");
    assert_eq!(get_after.status(), StatusCode::NOT_FOUND);

    let files_after: Vec<_> = std::fs::read_dir(&uploads_dir)
        .expect("read uploads dir after")
        .flatten()
        .collect();
    assert!(
        files_after.is_empty(),
        "deleting issue must clean up attached screenshot file"
    );
}

#[tokio::test]
async fn duplicate_issues_honor_kind_filter_and_issue_broadcast_scrubs_viewer_voted() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = reqwest::Client::new();
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let mut watcher_ws = connect_ws(&srv, &alex_cookie).await;

    let movie_issue: mchub_models::IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&mchub_models::CreateIssueRequest {
            platform: mchub_models::Platform::Web,
            platform_details: None,
            media_kind: mchub_models::MediaKind::Movie,
            media_item_id: None,
            media_title: "BatchTwoDuplicateTitle".to_string(),
            media_detail: None,
            symptom: Some("No audio".to_string()),
            summary: Some("Movie audio issue".to_string()),
            description: "Movie audio check".to_string(),
            severity: mchub_models::IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create movie issue")
        .json()
        .await
        .expect("parse movie issue");

    let series_issue: mchub_models::IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&mchub_models::CreateIssueRequest {
            platform: mchub_models::Platform::Web,
            platform_details: None,
            media_kind: mchub_models::MediaKind::Series,
            media_item_id: None,
            media_title: "BatchTwoDuplicateTitle".to_string(),
            media_detail: None,
            symptom: Some("No audio".to_string()),
            summary: Some("Series audio issue".to_string()),
            description: "Series audio check".to_string(),
            severity: mchub_models::IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create series issue")
        .json()
        .await
        .expect("parse series issue");

    let movie_dups: mchub_models::DuplicateCheckResponse = client
        .get(srv.url("/api/hub/issues/duplicates?title=BatchTwoDuplicateTitle&kind=movie"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("movie duplicates")
        .json()
        .await
        .expect("parse movie duplicates");
    assert_eq!(movie_dups.matches.len(), 1);
    assert_eq!(movie_dups.matches[0].id, movie_issue.id);

    let series_dups: mchub_models::DuplicateCheckResponse = client
        .get(srv.url("/api/hub/issues/duplicates?title=BatchTwoDuplicateTitle&kind=series"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("series duplicates")
        .json()
        .await
        .expect("parse series duplicates");
    assert_eq!(series_dups.matches.len(), 1);
    assert_eq!(series_dups.matches[0].id, series_issue.id);

    let bad_kind = client
        .get(srv.url("/api/hub/issues/duplicates?title=BatchTwoDuplicateTitle&kind=bogus"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("invalid kind duplicates");
    assert_eq!(bad_kind.status(), StatusCode::BAD_REQUEST);

    // Admin votes on movie_issue, then updates it with an admin note generating a status comment.
    let vote_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", movie_issue.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("admin vote");
    assert_eq!(vote_resp.status(), StatusCode::OK);

    let updated_http: mchub_models::IssueSummary = client
        .patch(srv.url(&format!("/api/hub/issues/{}", movie_issue.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&mchub_models::UpdateIssueRequest {
            status: Some(mchub_models::IssueStatus::Investigating),
            severity: None,
            admin_note: Some("Checking audio track encoding".to_string()),
        })
        .send()
        .await
        .expect("patch issue")
        .json()
        .await
        .expect("parse patched issue");
    assert!(
        updated_http.viewer_voted,
        "HTTP response must preserve the acting voter's viewer_voted flag"
    );

    let updated_ev = wait_for_ws_event(
        &mut watcher_ws,
        |ev| matches!(ev, WsServerEvent::IssueUpdated { issue, .. } if issue.id == movie_issue.id),
    )
    .await;
    match updated_ev {
        WsServerEvent::IssueUpdated { issue, .. } => {
            assert!(
                !issue.viewer_voted,
                "global WS IssueUpdated broadcast must not leak actor viewer_voted"
            );
        }
        other => panic!("expected IssueUpdated, got {other:?}"),
    }

    let comment_ev = wait_for_ws_event(&mut watcher_ws, |ev| {
        matches!(
            ev,
            WsServerEvent::IssueCommentCreated { issue_id, comment, .. }
                if issue_id == &movie_issue.id && comment.is_status_note
        )
    })
    .await;
    match comment_ev {
        WsServerEvent::IssueCommentCreated { comment, .. } => {
            assert!(comment.body.contains("Checking audio track encoding"));
        }
        other => panic!("expected IssueCommentCreated status note, got {other:?}"),
    }
}
