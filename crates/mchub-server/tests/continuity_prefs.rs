use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use axum::http::{header, HeaderValue};
use chrono::{SecondsFormat, Utc};
use futures::{SinkExt, StreamExt};
use mchub_models::{
    AccountExport, DeleteAccountDataRequest, DeviceFormFactor, LoginRequest, SegmentAction,
    SessionResponse, SubtitleBackground, SubtitleColor, SubtitleEdge, SubtitleFont,
    SubtitlePosition, SubtitleSize, SyncSnapshotResponse, SyncedPlayerPrefs,
    UpdateWorkspaceStateRequest, UserWorkspaceState, WsClientEvent, WsServerEvent,
    DEFAULT_PLAYER_SKIP_BACK_SECS, MAX_ACTIVITY_SUMMARY_CHARS, MAX_PLAYER_SKIP_SECS,
};
use mchub_server::{
    build_router,
    config::Config,
    db::{Db, LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION},
    state::AppState,
};
use reqwest::StatusCode;
use rusqlite::{params, Connection};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

struct TestServer {
    addr: SocketAddr,
    origin: String,
    data_dir: PathBuf,
    _state: Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    fn sqlite_path(&self) -> PathBuf {
        self.data_dir.join("mchub.sqlite")
    }
}

async fn spawn_test_server() -> TestServer {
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
    config.demo_mode = true;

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
        _state: state,
        _temp: temp,
    }
}

fn http_client() -> reqwest::Client {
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

async fn login(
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
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = extract_mchub_cookie(resp.headers()).expect("session cookie");
    let session: SessionResponse = resp.json().await.expect("parse session");
    (cookie, session)
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_ws(srv: &TestServer, cookie: &str) -> WsStream {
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

async fn send_ws(ws: &mut WsStream, event: &WsClientEvent) {
    let payload = serde_json::to_string(event).expect("serialize WsClientEvent");
    ws.send(WsMsg::Text(payload.into()))
        .await
        .expect("send ws event");
}

async fn wait_for_ws_event<T>(
    ws: &mut WsStream,
    mut matcher: impl FnMut(WsServerEvent) -> Option<T>,
) -> T {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for expected WS event"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        let ev: WsServerEvent = serde_json::from_str(&text).expect("parse ws event");
                        if let Some(found) = matcher(ev) {
                            return found;
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame while waiting: {other:?}"),
                }
            }
        }
    }
}

/// Like [`wait_for_ws_event`], but panics if an event matching `forbidden` arrives first.
async fn wait_for_ws_event_without<T>(
    ws: &mut WsStream,
    mut matcher: impl FnMut(&WsServerEvent) -> Option<T>,
    forbidden: impl Fn(&WsServerEvent) -> bool,
    forbidden_label: &str,
) -> T {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for expected WS event"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        let ev: WsServerEvent = serde_json::from_str(&text).expect("parse ws event");
                        assert!(!forbidden(&ev), "unexpected {forbidden_label}: {ev:?}");
                        if let Some(found) = matcher(&ev) {
                            return found;
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame while waiting: {other:?}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn migration_v12_to_v14_preserves_legacy_workspace_and_supports_additive_readers() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (cookie, session) = login(&client, &srv, "alex", "demo").await;

    // Seed workspace state before simulating a v12 database.
    let seeded_resp = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "dev-v12".to_string(),
            device_label: "Legacy Laptop".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            last_path: Some("/discuss?channel=movies".to_string()),
            last_activity_summary: Some("Chat · Movies".to_string()),
            theme: Some("light".to_string()),
            ..Default::default()
        })
        .send()
        .await
        .expect("seed state");
    assert_eq!(seeded_resp.status(), StatusCode::OK);

    // Downgrade the SQLite file to exact v12 shape (no v13 `seerr_user_links`, no v14
    // `player_prefs_json`, user_version = 12).
    let db_path = srv.sqlite_path();
    {
        let raw = Connection::open(&db_path).expect("open raw sqlite");
        raw.execute_batch(
            "DROP TABLE seerr_user_links;
             ALTER TABLE user_workspace_state DROP COLUMN player_prefs_json;
             UPDATE schema_meta SET schema_version = 12, min_reader_version = 10 WHERE id = 1;
             PRAGMA user_version = 12;",
        )
        .expect("simulate v12 db");
    }

    // Re-opening runs the additive v13 and v14 migrations + VACUUM INTO pre-migration backup.
    let upgraded = Db::open(&db_path).expect("upgrade v12 -> v14");
    assert_eq!(
        upgraded.schema_version().expect("schema version"),
        LATEST_SCHEMA_VERSION
    );
    const { assert!(LATEST_SCHEMA_VERSION >= 14) };
    assert_eq!(
        upgraded
            .schema_min_reader_version()
            .expect("min reader version"),
        MIN_READER_SCHEMA_VERSION
    );
    assert_eq!(MIN_READER_SCHEMA_VERSION, 10);
    {
        let raw = Connection::open(&db_path).expect("open raw sqlite");
        let links_tables: i64 = raw
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'seerr_user_links'",
                [],
                |r| r.get(0),
            )
            .expect("query sqlite_master");
        assert_eq!(links_tables, 1, "v13 recreates seerr_user_links");
    }

    let backups_dir = srv.data_dir.join("backups");
    let expected_prefix = format!("pre-migration-v12-to-v{LATEST_SCHEMA_VERSION}-");
    let backup_entry = std::fs::read_dir(&backups_dir)
        .expect("read backups dir")
        .filter_map(|e| e.ok())
        .find(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name.starts_with(&expected_prefix) && name.ends_with(".sqlite")
        })
        .expect("expected pre-migration-v12-to-v14 backup");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = backup_entry
            .metadata()
            .expect("backup meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "pre-migration backup must be 0600");
    }

    // Legacy row survived with `player_prefs: None`.
    let migrated_ws = upgraded
        .get_workspace_state(&session.user.id)
        .expect("load migrated workspace");
    assert_eq!(migrated_ws.last_path, "/discuss?channel=movies");
    assert_eq!(migrated_ws.theme, "light");
    assert_eq!(migrated_ws.player_prefs, None);

    // Simulate an older additive v10/v12 reader/writer inserting a workspace row without `player_prefs_json`.
    let legacy_uid = "legacy-additive-user";
    upgraded
        .upsert_user(legacy_uid, "legacy", "Legacy User", false, None)
        .expect("insert legacy user");
    {
        let raw = Connection::open(&db_path).expect("open raw sqlite");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        raw.execute(
            "INSERT INTO user_workspace_state (
                user_id, revision, last_path, last_activity_summary, last_device_id,
                last_device_label, theme, text_size, updated_at
             ) VALUES (?1, 1, '/issues', 'Help & Fixes', 'dev-old', 'Old', 'dark', 'normal', ?2)",
            params![legacy_uid, now],
        )
        .expect("legacy insert without player_prefs_json must succeed");
    }
    let legacy_ws = upgraded
        .get_workspace_state(legacy_uid)
        .expect("read legacy additive row");
    assert_eq!(legacy_ws.last_path, "/issues");
    assert_eq!(legacy_ws.player_prefs, None);
}

#[tokio::test]
async fn rest_sync_enforces_csrf_clamps_player_prefs_sanitizes_summary_and_exports_cleanly() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (cookie, _session) = login(&client, &srv, "alex", "demo").await;

    // 1. Unauthenticated PUT rejected with 401.
    let unauth = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Desktop".to_string(),
            ..Default::default()
        })
        .send()
        .await
        .expect("unauth put");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // 2. Cross-origin CSRF rejected with 403.
    let csrf_bad = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "https://evil.example")
        .json(&UpdateWorkspaceStateRequest {
            device_id: "dev-1".to_string(),
            device_label: "Desktop".to_string(),
            ..Default::default()
        })
        .send()
        .await
        .expect("csrf bad put");
    assert_eq!(csrf_bad.status(), StatusCode::FORBIDDEN);

    // 3. Invalid enum variant in `player_prefs` rejected strictly.
    let invalid_enum = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&serde_json::json!({
            "device_id": "dev-tv",
            "device_label": "Living Room TV",
            "player_prefs": {
                "subtitle_appearance": { "size": "colossal" }
            }
        }))
        .send()
        .await
        .expect("invalid enum put");
    assert!(
        invalid_enum.status() == StatusCode::UNPROCESSABLE_ENTITY
            || invalid_enum.status() == StatusCode::BAD_REQUEST,
        "unexpected status {}",
        invalid_enum.status()
    );

    // 4. Rich watch summary with control chars & excess length is sanitized and bounded.
    let noisy_title = format!("Watching · Dune:\r\nPart\tTwo\x00 {}", "Z".repeat(200));
    let watch_resp = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "dev-tv".to_string(),
            device_label: "Living Room TV".to_string(),
            form_factor: DeviceFormFactor::Tv,
            last_path: Some("/watch/demo-movie-1".to_string()),
            last_activity_summary: Some(noisy_title),
            ..Default::default()
        })
        .send()
        .await
        .expect("watch summary put");
    assert_eq!(watch_resp.status(), StatusCode::OK);
    let watch_state: UserWorkspaceState = watch_resp.json().await.expect("parse watch state");
    assert_eq!(watch_state.last_path, "/watch/demo-movie-1");
    assert!(watch_state
        .last_activity_summary
        .starts_with("Watching · Dune: Part Two "));
    assert!(!watch_state
        .last_activity_summary
        .chars()
        .any(char::is_control));
    assert_eq!(
        watch_state.last_activity_summary.chars().count(),
        MAX_ACTIVITY_SUMMARY_CHARS
    );

    // Set a clean rich summary on dev-tv, then browse on dev-phone.
    let clean_watch = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "dev-tv".to_string(),
            device_label: "Living Room TV".to_string(),
            form_factor: DeviceFormFactor::Tv,
            last_path: Some("/watch/demo-movie-1".to_string()),
            last_activity_summary: Some("Watching · Dune: Part Two".to_string()),
            ..Default::default()
        })
        .send()
        .await
        .expect("clean watch put");
    assert_eq!(clean_watch.status(), StatusCode::OK);

    let phone_browse = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "dev-phone".to_string(),
            device_label: "Phone".to_string(),
            form_factor: DeviceFormFactor::Phone,
            last_path: Some("/discuss?channel=tv".to_string()),
            last_activity_summary: Some("Chat · TV".to_string()),
            ..Default::default()
        })
        .send()
        .await
        .expect("phone browse put");
    assert_eq!(phone_browse.status(), StatusCode::OK);

    // 5. Prefs-only PUT from dev-tv clamps bounds, strips device-local fields, and preserves
    //    both global `last_path` AND dev-tv's own `active_path` / `active_summary`.
    let prefs_resp = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&serde_json::json!({
            "device_id": "dev-tv",
            "device_label": "Living Room TV",
            "form_factor": "tv",
            "player_prefs": {
                "volume": 0.15,
                "muted": true,
                "quality": { "max_bitrate": 4000000 },
                "aspect": "cover",
                "skip_back_secs": 0,
                "skip_forward_secs": 9999,
                "segment_actions": {
                    "intro": "skip",
                    "outro": "ignore",
                    "recap": "skip",
                    "preview": "ask",
                    "commercial": "ignore"
                },
                "subtitle_appearance": {
                    "size": "extra_large",
                    "color": "yellow",
                    "background": "opaque",
                    "edge": "outline",
                    "position": "raised",
                    "font": "serif"
                },
                "autoplay_next": false
            }
        }))
        .send()
        .await
        .expect("prefs put");
    assert_eq!(prefs_resp.status(), StatusCode::OK);
    let prefs_text = prefs_resp.text().await.expect("prefs body");
    assert!(!prefs_text.contains("\"volume\""));
    assert!(!prefs_text.contains("\"muted\""));
    assert!(!prefs_text.contains("\"quality\""));
    assert!(!prefs_text.contains("\"aspect\""));
    let updated: UserWorkspaceState =
        serde_json::from_str(&prefs_text).expect("parse prefs response");
    assert_eq!(updated.last_path, "/discuss?channel=tv");
    assert_eq!(updated.last_activity_summary, "Chat · TV");

    let synced = updated.player_prefs.expect("player_prefs present");
    assert_eq!(synced.skip_back_secs, DEFAULT_PLAYER_SKIP_BACK_SECS);
    assert_eq!(synced.skip_forward_secs, MAX_PLAYER_SKIP_SECS);
    assert_eq!(synced.segment_actions.intro, SegmentAction::Skip);
    assert_eq!(synced.segment_actions.outro, SegmentAction::Ignore);
    assert_eq!(synced.segment_actions.recap, SegmentAction::Skip);
    assert_eq!(synced.segment_actions.preview, SegmentAction::Ask);
    assert_eq!(synced.segment_actions.commercial, SegmentAction::Ignore);
    assert_eq!(synced.subtitle_appearance.size, SubtitleSize::ExtraLarge);
    assert_eq!(synced.subtitle_appearance.color, SubtitleColor::Yellow);
    assert_eq!(
        synced.subtitle_appearance.background,
        SubtitleBackground::Opaque
    );
    assert_eq!(synced.subtitle_appearance.edge, SubtitleEdge::Outline);
    assert_eq!(
        synced.subtitle_appearance.position,
        SubtitlePosition::Raised
    );
    assert_eq!(synced.subtitle_appearance.font, SubtitleFont::Serif);
    assert_eq!(synced.autoplay_next, Some(false));

    // 6. GET /api/hub/sync returns the synced player prefs and keeps dev-tv watching Dune.
    let snap: SyncSnapshotResponse = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("get sync")
        .json()
        .await
        .expect("parse sync snapshot");
    assert_eq!(snap.state.player_prefs, Some(synced));
    let tv_dev = snap
        .devices
        .iter()
        .find(|d| d.device_id == "dev-tv")
        .expect("tv device in snapshot");
    assert_eq!(tv_dev.active_path, "/watch/demo-movie-1");
    assert_eq!(tv_dev.active_summary, "Watching · Dune: Part Two");

    // 7. GET /api/hub/account/export includes synced portable player prefs (and zero hardware fields).
    let export_resp = client
        .get(srv.url("/api/hub/account/export"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("account export");
    assert_eq!(export_resp.status(), StatusCode::OK);
    let export_text = export_resp.text().await.expect("export text");
    assert!(!export_text.contains("\"max_bitrate\""));
    let export: AccountExport = serde_json::from_str(&export_text).expect("parse AccountExport");
    assert_eq!(export.workspace_state.player_prefs, Some(synced));

    // 8. POST /api/hub/account/delete removes workspace state including player prefs cleanly.
    let del_resp = client
        .post(srv.url("/api/hub/account/delete"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&DeleteAccountDataRequest {
            confirm_username: "alex".to_string(),
            password: "demo".to_string(),
        })
        .send()
        .await
        .expect("account delete");
    assert_eq!(del_resp.status(), StatusCode::OK);

    // Re-login starts fresh with no stale player prefs.
    let (fresh_cookie, _) = login(&client, &srv, "alex", "demo").await;
    let fresh_snap: SyncSnapshotResponse = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &fresh_cookie)
        .send()
        .await
        .expect("get fresh sync")
        .json()
        .await
        .expect("parse fresh sync");
    assert_eq!(fresh_snap.state.player_prefs, None);
}

#[tokio::test]
async fn websocket_workspace_sync_propagates_clamped_player_prefs_and_rich_watch_summary() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (cookie, _session) = login(&client, &srv, "alex", "demo").await;

    let mut ws_tv = connect_ws(&srv, &cookie).await;
    let mut ws_phone = connect_ws(&srv, &cookie).await;

    send_ws(
        &mut ws_tv,
        &WsClientEvent::DeviceHello {
            device_id: "dev-tv".to_string(),
            device_label: "Living Room TV".to_string(),
            form_factor: DeviceFormFactor::Tv,
            active_path: "/watch/demo-movie-1".to_string(),
            active_summary: "Watching · Dune: Part Two".to_string(),
        },
    )
    .await;
    let _ = wait_for_ws_event(&mut ws_tv, |ev| match ev {
        WsServerEvent::SyncSnapshot { snapshot } => Some(snapshot),
        _ => None,
    })
    .await;

    send_ws(
        &mut ws_phone,
        &WsClientEvent::DeviceHello {
            device_id: "dev-phone".to_string(),
            device_label: "Phone".to_string(),
            form_factor: DeviceFormFactor::Phone,
            active_path: "/discuss?channel=tv".to_string(),
            active_summary: "Chat · TV".to_string(),
        },
    )
    .await;
    let _ = wait_for_ws_event(&mut ws_phone, |ev| match ev {
        WsServerEvent::SyncSnapshot { snapshot } => Some(snapshot),
        _ => None,
    })
    .await;

    // TV publishes its rich watch summary over WS.
    send_ws(
        &mut ws_tv,
        &WsClientEvent::SyncWorkspace {
            patch: UpdateWorkspaceStateRequest {
                device_id: "dev-tv".to_string(),
                device_label: "Living Room TV".to_string(),
                form_factor: DeviceFormFactor::Tv,
                last_path: Some("/watch/demo-movie-1".to_string()),
                last_activity_summary: Some("Watching · Dune: Part Two".to_string()),
                follow_live_devices: Some(true),
                client_seq: Some(41),
                ..Default::default()
            },
        },
    )
    .await;

    let phone_watch_sync = wait_for_ws_event(&mut ws_phone, |ev| match ev {
        WsServerEvent::WorkspaceStateSynced {
            state,
            origin_device_id,
            origin_device_label,
            origin_client_seq,
        } if origin_device_id == "dev-tv"
            && state.last_activity_summary == "Watching · Dune: Part Two" =>
        {
            Some((state, origin_device_label, origin_client_seq))
        }
        _ => None,
    })
    .await;
    assert_eq!(phone_watch_sync.0.last_path, "/watch/demo-movie-1");
    assert!(phone_watch_sync.0.follow_live_devices);
    assert_eq!(phone_watch_sync.1, "Living Room TV");
    assert_eq!(
        phone_watch_sync.2,
        Some(41),
        "server echoes the patch client_seq"
    );

    // Phone then browses to `/discuss?channel=tv`, advancing global `last_path` / `last_activity_summary`
    // while TV stays actively watching `/watch/demo-movie-1`.
    send_ws(
        &mut ws_phone,
        &WsClientEvent::SyncWorkspace {
            patch: UpdateWorkspaceStateRequest {
                device_id: "dev-phone".to_string(),
                device_label: "Phone".to_string(),
                form_factor: DeviceFormFactor::Phone,
                last_path: Some("/discuss?channel=tv".to_string()),
                last_activity_summary: Some("Chat · TV".to_string()),
                ..Default::default()
            },
        },
    )
    .await;
    let _ = wait_for_ws_event(&mut ws_tv, |ev| match ev {
        WsServerEvent::WorkspaceStateSynced {
            state,
            origin_device_id,
            ..
        } if origin_device_id == "dev-phone" && state.last_path == "/discuss?channel=tv" => {
            Some(state)
        }
        _ => None,
    })
    .await;

    // TV updates portable player prefs with out-of-range skip bounds (no route fields).
    // Regression check: `chat.rs` must NOT overwrite TV's live `active_path` / `active_summary`
    // with Phone's `"/discuss?channel=tv"` / `"Chat · TV"`.
    let mut raw_prefs = SyncedPlayerPrefs {
        skip_back_secs: 0,
        skip_forward_secs: 600,
        autoplay_next: Some(true),
        ..SyncedPlayerPrefs::default()
    };
    raw_prefs.segment_actions.intro = SegmentAction::Skip;
    raw_prefs.subtitle_appearance.size = SubtitleSize::Large;
    raw_prefs.subtitle_appearance.color = SubtitleColor::Cyan;

    send_ws(
        &mut ws_tv,
        &WsClientEvent::SyncWorkspace {
            patch: UpdateWorkspaceStateRequest {
                device_id: "dev-tv".to_string(),
                device_label: "Living Room TV".to_string(),
                form_factor: DeviceFormFactor::Tv,
                player_prefs: Some(raw_prefs),
                ..Default::default()
            },
        },
    )
    .await;

    let phone_prefs_sync = wait_for_ws_event(&mut ws_phone, |ev| match ev {
        WsServerEvent::WorkspaceStateSynced {
            state,
            origin_device_id,
            ..
        } if origin_device_id == "dev-tv" && state.player_prefs.is_some() => Some(state),
        _ => None,
    })
    .await;
    let clamped = phone_prefs_sync
        .player_prefs
        .expect("propagated player_prefs");
    assert_eq!(clamped.skip_back_secs, DEFAULT_PLAYER_SKIP_BACK_SECS);
    assert_eq!(clamped.skip_forward_secs, MAX_PLAYER_SKIP_SECS);
    assert_eq!(clamped.segment_actions.intro, SegmentAction::Skip);
    assert_eq!(clamped.subtitle_appearance.size, SubtitleSize::Large);
    assert_eq!(clamped.subtitle_appearance.color, SubtitleColor::Cyan);
    assert_eq!(clamped.autoplay_next, Some(true));
    assert_eq!(phone_prefs_sync.last_path, "/discuss?channel=tv");
    assert_eq!(phone_prefs_sync.last_activity_summary, "Chat · TV");

    // A prefs-only sync changes nothing other devices show, so it must not fan out a
    // `DevicesUpdated`. A second prefs-only patch from the TV acts as a fence: the TV's
    // socket task would have queued any `DevicesUpdated` for the first patch before it.
    send_ws(
        &mut ws_tv,
        &WsClientEvent::SyncWorkspace {
            patch: UpdateWorkspaceStateRequest {
                device_id: "dev-tv".to_string(),
                device_label: "Living Room TV".to_string(),
                form_factor: DeviceFormFactor::Tv,
                theme: Some("dark".to_string()),
                client_seq: Some(43),
                ..Default::default()
            },
        },
    )
    .await;
    wait_for_ws_event_without(
        &mut ws_phone,
        |ev| match ev {
            WsServerEvent::WorkspaceStateSynced {
                origin_client_seq: Some(43),
                ..
            } => Some(()),
            _ => None,
        },
        |ev| matches!(ev, WsServerEvent::DevicesUpdated { .. }),
        "DevicesUpdated after a prefs-only sync",
    )
    .await;

    // A visible change (the phone's label) still fans out, and the list keeps TV's
    // `/watch` activity intact after the prefs-only sync.
    send_ws(
        &mut ws_phone,
        &WsClientEvent::SyncWorkspace {
            patch: UpdateWorkspaceStateRequest {
                device_id: "dev-phone".to_string(),
                device_label: "Pixel".to_string(),
                form_factor: DeviceFormFactor::Phone,
                ..Default::default()
            },
        },
    )
    .await;
    let updated_devices = wait_for_ws_event(&mut ws_tv, |ev| match ev {
        WsServerEvent::DevicesUpdated { devices }
            if devices
                .iter()
                .any(|d| d.device_id == "dev-phone" && d.device_label == "Pixel") =>
        {
            Some(devices)
        }
        _ => None,
    })
    .await;
    let tv_live = updated_devices
        .iter()
        .find(|d| d.device_id == "dev-tv")
        .expect("dev-tv in DevicesUpdated");
    assert_eq!(tv_live.active_path, "/watch/demo-movie-1");
    assert_eq!(tv_live.active_summary, "Watching · Dune: Part Two");
    let phone_live = updated_devices
        .iter()
        .find(|d| d.device_id == "dev-phone")
        .expect("dev-phone in DevicesUpdated");
    assert_eq!(phone_live.active_path, "/discuss?channel=tv");
    assert_eq!(phone_live.active_summary, "Chat · TV");

    // Verify REST `GET /api/hub/sync` also reflects TV's preserved `/watch` activity.
    let rest_snap: SyncSnapshotResponse = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("get sync after ws prefs")
        .json()
        .await
        .expect("parse rest sync");
    let tv_rest = rest_snap
        .devices
        .iter()
        .find(|d| d.device_id == "dev-tv")
        .expect("dev-tv in GET /api/hub/sync");
    assert_eq!(tv_rest.active_path, "/watch/demo-movie-1");
    assert_eq!(tv_rest.active_summary, "Watching · Dune: Part Two");

    // Newly connecting third device receives clamped player prefs and accurate per-device activity in SyncSnapshot.
    let mut ws_tablet = connect_ws(&srv, &cookie).await;
    send_ws(
        &mut ws_tablet,
        &WsClientEvent::DeviceHello {
            device_id: "dev-tablet".to_string(),
            device_label: "Tablet".to_string(),
            form_factor: DeviceFormFactor::Tablet,
            active_path: "/".to_string(),
            active_summary: "Home".to_string(),
        },
    )
    .await;
    let tablet_snap = wait_for_ws_event(&mut ws_tablet, |ev| match ev {
        WsServerEvent::SyncSnapshot { snapshot } => Some(snapshot),
        _ => None,
    })
    .await;
    assert_eq!(tablet_snap.state.player_prefs, Some(clamped));
    assert_eq!(tablet_snap.state.last_path, "/discuss?channel=tv");
    assert_eq!(tablet_snap.state.last_activity_summary, "Chat · TV");
    let tv_snap = tablet_snap
        .devices
        .iter()
        .find(|d| d.device_id == "dev-tv")
        .expect("dev-tv in tablet snapshot");
    assert_eq!(tv_snap.active_path, "/watch/demo-movie-1");
    assert_eq!(tv_snap.active_summary, "Watching · Dune: Part Two");
}

#[tokio::test]
async fn workspace_sync_echoes_client_seq_and_only_fans_out_visible_device_changes() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (cookie, _session) = login(&client, &srv, "alex", "demo").await;

    let mut ws_desk = connect_ws(&srv, &cookie).await;
    let mut ws_phone = connect_ws(&srv, &cookie).await;
    for (ws, id, label, form_factor) in [
        (&mut ws_desk, "dev-desk", "Desk", DeviceFormFactor::Desktop),
        (&mut ws_phone, "dev-phone", "Phone", DeviceFormFactor::Phone),
    ] {
        send_ws(
            ws,
            &WsClientEvent::DeviceHello {
                device_id: id.to_string(),
                device_label: label.to_string(),
                form_factor,
                active_path: "/".to_string(),
                active_summary: "Home".to_string(),
            },
        )
        .await;
        let _ = wait_for_ws_event(ws, |ev| match ev {
            WsServerEvent::SyncSnapshot { snapshot } => Some(snapshot),
            _ => None,
        })
        .await;
    }
    // Drain the phone's own hello fan-out so later waits only see new events.
    let _ = wait_for_ws_event(&mut ws_phone, |ev| match ev {
        WsServerEvent::DevicesUpdated { devices }
            if devices
                .iter()
                .any(|d| d.device_id == "dev-phone" && d.online) =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    let desk_patch = |path: Option<&str>, seq: u64| UpdateWorkspaceStateRequest {
        device_id: "dev-desk".to_string(),
        device_label: "Desk".to_string(),
        form_factor: DeviceFormFactor::Desktop,
        last_path: path.map(str::to_string),
        last_activity_summary: path.map(|_| "Library".to_string()),
        client_seq: Some(seq),
        ..Default::default()
    };

    // 1. A path change is echoed to the sender with its seq and fans out a device list.
    send_ws(
        &mut ws_desk,
        &WsClientEvent::SyncWorkspace {
            patch: desk_patch(Some("/library/movies"), 1),
        },
    )
    .await;
    let echoed = wait_for_ws_event(&mut ws_desk, |ev| match ev {
        WsServerEvent::WorkspaceStateSynced {
            origin_device_id,
            origin_client_seq,
            state,
            ..
        } if origin_device_id == "dev-desk" => Some((origin_client_seq, state)),
        _ => None,
    })
    .await;
    assert_eq!(echoed.0, Some(1));
    assert_eq!(echoed.1.last_path, "/library/movies");
    let _ = wait_for_ws_event(&mut ws_phone, |ev| match ev {
        WsServerEvent::DevicesUpdated { devices }
            if devices
                .iter()
                .any(|d| d.device_id == "dev-desk" && d.active_path == "/library/movies") =>
        {
            Some(())
        }
        _ => None,
    })
    .await;

    // 2. Re-sending the same path and a prefs-only patch change nothing other devices see:
    //    no `DevicesUpdated` reaches the phone before the fence (seq 3) arrives.
    send_ws(
        &mut ws_desk,
        &WsClientEvent::SyncWorkspace {
            patch: desk_patch(Some("/library/movies"), 2),
        },
    )
    .await;
    send_ws(
        &mut ws_desk,
        &WsClientEvent::SyncWorkspace {
            patch: UpdateWorkspaceStateRequest {
                home_search_query: Some("dune".to_string()),
                ..desk_patch(None, 3)
            },
        },
    )
    .await;
    let seen = wait_for_ws_event_without(
        &mut ws_phone,
        |ev| match ev {
            WsServerEvent::WorkspaceStateSynced {
                origin_client_seq: Some(3),
                state,
                ..
            } => Some(state.home_search_query.clone()),
            _ => None,
        },
        |ev| matches!(ev, WsServerEvent::DevicesUpdated { .. }),
        "DevicesUpdated for an unchanged device",
    )
    .await;
    assert_eq!(seen, "dune");

    // 3. HTTP PUT echoes `client_seq` too; a legacy patch without one echoes `None`.
    let resp = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            theme: Some("light".to_string()),
            ..desk_patch(None, 9)
        })
        .send()
        .await
        .expect("PUT /api/hub/sync/state");
    assert_eq!(resp.status(), StatusCode::OK);
    let http_seq = wait_for_ws_event(&mut ws_phone, |ev| match ev {
        WsServerEvent::WorkspaceStateSynced {
            origin_client_seq,
            state,
            ..
        } if state.theme == "light" => Some(origin_client_seq),
        _ => None,
    })
    .await;
    assert_eq!(http_seq, Some(9));

    send_ws(
        &mut ws_desk,
        &WsClientEvent::SyncWorkspace {
            patch: UpdateWorkspaceStateRequest {
                theme: Some("dark".to_string()),
                client_seq: None,
                ..desk_patch(None, 0)
            },
        },
    )
    .await;
    let legacy_seq = wait_for_ws_event(&mut ws_phone, |ev| match ev {
        WsServerEvent::WorkspaceStateSynced {
            origin_client_seq,
            state,
            ..
        } if state.theme == "dark" => Some(origin_client_seq),
        _ => None,
    })
    .await;
    assert_eq!(legacy_seq, None);
}
