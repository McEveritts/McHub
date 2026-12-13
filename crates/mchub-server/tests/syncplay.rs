use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::http::{header, HeaderValue};
use futures::{SinkExt, StreamExt};
use mchub_models::{
    CreateSyncPlayRoomRequest, LeaveSyncPlayRoomResponse, LoginRequest, SessionResponse,
    SyncPlayClientMessage, SyncPlayRoomState, SyncPlayRoomsResponse, SyncPlayServerMessage,
    SYNCPLAY_CODE_ALPHABET, SYNCPLAY_CODE_LEN, SYNCPLAY_MAX_WS_BYTES, TICKS_PER_SECOND,
};
use mchub_server::{build_router, config::Config, state::AppState};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, error::Error as WsError, protocol::frame::coding::CloseCode,
    Message as WsMsg,
};

type TestWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct TestServer {
    addr: SocketAddr,
    origin: String,
    state: Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    fn ws_url(&self, path: &str) -> String {
        format!("ws://{}{path}", self.addr)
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

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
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
        state,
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

async fn login_demo(
    client: &reqwest::Client,
    srv: &TestServer,
    username: &str,
) -> (String, SessionResponse) {
    let password = if username.eq_ignore_ascii_case("admin") {
        "admin"
    } else {
        "demo"
    };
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

async fn create_room_api(
    client: &reqwest::Client,
    srv: &TestServer,
    cookie: &str,
    req: &CreateSyncPlayRoomRequest,
) -> SyncPlayRoomState {
    let resp = client
        .post(srv.url("/api/hub/syncplay/rooms"))
        .header(reqwest::header::COOKIE, cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(req)
        .send()
        .await
        .expect("create room request");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    assert_eq!(
        resp.headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    resp.json().await.expect("parse SyncPlayRoomState")
}

async fn connect_syncplay_ws(srv: &TestServer, code: &str, cookie: &str) -> TestWs {
    let url = srv.ws_url(&format!("/api/hub/syncplay/rooms/{code}/ws"));
    let mut req = url.into_client_request().expect("build ws request");
    req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(cookie).expect("cookie header"),
    );
    req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&srv.origin).expect("origin header"),
    );
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .expect("connect SyncPlay WebSocket");
    ws
}

async fn send_client_msg(ws: &mut TestWs, msg: &SyncPlayClientMessage) {
    let json = serde_json::to_string(msg).expect("serialize client message");
    ws.send(WsMsg::Text(json.into()))
        .await
        .expect("send SyncPlay WS frame");
}

async fn recv_server_msg(ws: &mut TestWs) -> SyncPlayServerMessage {
    let deadline = tokio::time::sleep(Duration::from_secs(4));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for SyncPlayServerMessage"),
            item = ws.next() => {
                match item {
                    Some(Ok(WsMsg::Text(txt))) => {
                        return serde_json::from_str(&txt).expect("parse SyncPlayServerMessage");
                    }
                    Some(Ok(WsMsg::Ping(payload))) => {
                        let _ = ws.send(WsMsg::Pong(payload)).await;
                    }
                    Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame: {other:?}"),
                }
            }
        }
    }
}

async fn recv_state(ws: &mut TestWs) -> (SyncPlayRoomState, i64, Option<String>, Option<String>) {
    match recv_server_msg(ws).await {
        SyncPlayServerMessage::State {
            room,
            server_now_ms,
            actor_name,
            action_summary,
        } => (room, server_now_ms, actor_name, action_summary),
        other => panic!("expected SyncPlayServerMessage::State, got {other:?}"),
    }
}

async fn assert_ws_closed_with(ws: &mut TestWs, expected_code: u16, expected_reason: &str) {
    let deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for WS close {expected_code}/{expected_reason}"),
            item = ws.next() => {
                match item {
                    Some(Ok(WsMsg::Close(Some(frame)))) => {
                        assert_eq!(frame.code, CloseCode::Library(expected_code));
                        assert_eq!(frame.reason.as_str(), expected_reason);
                        return;
                    }
                    Some(Ok(WsMsg::Text(_))) | Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("expected close frame {expected_code}/{expected_reason}, got {other:?}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn room_create_list_leave_and_validation_lifecycle() {
    let srv = spawn_test_server().await;
    let client = http_client();

    // Unauthenticated requests rejected with 401.
    let unauth_list = client
        .get(srv.url("/api/hub/syncplay/rooms"))
        .send()
        .await
        .expect("unauth list");
    assert_eq!(unauth_list.status(), reqwest::StatusCode::UNAUTHORIZED);

    let (alex_cookie, alex_sess) = login_demo(&client, &srv, "alex").await;

    // Missing / bad Origin on state-changing POST rejected with 403.
    let bad_csrf = client
        .post(srv.url("/api/hub/syncplay/rooms"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, "https://evil.example")
        .json(&CreateSyncPlayRoomRequest {
            item_id: "movie-1".into(),
            item_title: Some("Dune".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        })
        .send()
        .await
        .expect("bad csrf create");
    assert_eq!(bad_csrf.status(), reqwest::StatusCode::FORBIDDEN);

    // Unsafe media item_id rejected with 400.
    let bad_item = client
        .post(srv.url("/api/hub/syncplay/rooms"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateSyncPlayRoomRequest {
            item_id: "../etc/passwd".into(),
            item_title: Some("Bad".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        })
        .send()
        .await
        .expect("bad item create");
    assert_eq!(bad_item.status(), reqwest::StatusCode::BAD_REQUEST);

    // Create room with unsanitized title and negative position_ticks -> sanitized & clamped.
    let created = create_room_api(
        &client,
        &srv,
        &alex_cookie,
        &CreateSyncPlayRoomRequest {
            item_id: "movie_42".into(),
            item_title: Some("  Arrival\n\t(2016)\u{0007}  ".into()),
            shared_controls: false,
            position_ticks: -9_999,
            is_paused: true,
        },
    )
    .await;

    assert_eq!(created.code.len(), SYNCPLAY_CODE_LEN);
    assert!(created
        .code
        .bytes()
        .all(|b| SYNCPLAY_CODE_ALPHABET.contains(&b)));
    assert_eq!(created.item_id, "movie_42");
    assert_eq!(created.item_title, "Arrival (2016)");
    assert_eq!(created.position_ticks, 0);
    assert!(created.is_paused);
    assert!(!created.shared_controls);
    assert_eq!(created.host_user_id, alex_sess.user.id);
    assert_eq!(created.participants.len(), 1);
    assert!(created.participants[0].is_host);

    // List active rooms includes the created room with Cache-Control: no-store.
    let list_resp = client
        .get(srv.url("/api/hub/syncplay/rooms"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("list rooms");
    assert_eq!(list_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        list_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let listed: SyncPlayRoomsResponse = list_resp.json().await.expect("parse list");
    assert_eq!(listed.rooms.len(), 1);
    assert_eq!(listed.rooms[0].code, created.code);
    assert_eq!(listed.rooms[0].participant_count, 1);

    // Leave room removes caller and hides empty room from active list.
    let leave_resp = client
        .post(srv.url(&format!("/api/hub/syncplay/rooms/{}/leave", created.code)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("leave room");
    assert_eq!(leave_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        leave_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let left: LeaveSyncPlayRoomResponse = leave_resp.json().await.expect("parse leave");
    assert!(left.ok);
    assert_eq!(left.code, created.code);

    let list_after: SyncPlayRoomsResponse = client
        .get(srv.url("/api/hub/syncplay/rooms"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("list after leave")
        .json()
        .await
        .expect("parse list after leave");
    assert!(list_after.rooms.is_empty());

    // Leaving unknown room returns 404.
    let leave_missing = client
        .post(srv.url("/api/hub/syncplay/rooms/ZZZZZZ/leave"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("leave missing room");
    assert_eq!(leave_missing.status(), reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn ws_join_ordered_broadcast_and_all_playback_messages() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (alex_cookie, alex_sess) = login_demo(&client, &srv, "alex").await;
    let (sam_cookie, sam_sess) = login_demo(&client, &srv, "sam").await;

    let created = create_room_api(
        &client,
        &srv,
        &alex_cookie,
        &CreateSyncPlayRoomRequest {
            item_id: "movie-1".into(),
            item_title: Some("Blade Runner".into()),
            shared_controls: false,
            position_ticks: 10 * TICKS_PER_SECOND,
            is_paused: true,
        },
    )
    .await;

    let mut host_ws = connect_syncplay_ws(&srv, &created.code, &alex_cookie).await;
    let (s0, now0, _, _) = recv_state(&mut host_ws).await;
    assert_eq!(s0.revision, 1);
    assert!(now0 > 0);
    assert_eq!(s0.participants.len(), 1);

    // Guest joins -> ordered revision 2 broadcast to both Host and Guest.
    let mut guest_ws = connect_syncplay_ws(&srv, &created.code, &sam_cookie).await;
    let (h1, _, actor_h, summary_h) = recv_state(&mut host_ws).await;
    let (g1, _, actor_g, summary_g) = recv_state(&mut guest_ws).await;
    assert_eq!(h1.revision, 2);
    assert_eq!(g1.revision, 2);
    assert_eq!(h1.participants.len(), 2);
    assert_eq!(h1.participants[0].user_id, alex_sess.user.id);
    assert!(h1.participants[0].is_host);
    assert_eq!(h1.participants[1].user_id, sam_sess.user.id);
    assert_eq!(actor_h, actor_g);
    assert!(summary_h.as_deref().unwrap_or("").contains("joined"));
    assert_eq!(summary_h, summary_g);

    // Play
    send_client_msg(
        &mut host_ws,
        &SyncPlayClientMessage::Play {
            position_ticks: 25 * TICKS_PER_SECOND,
        },
    )
    .await;
    let (h2, _, _, _) = recv_state(&mut host_ws).await;
    let (g2, _, _, _) = recv_state(&mut guest_ws).await;
    assert_eq!(h2.revision, 3);
    assert_eq!(g2.revision, 3);
    assert!(!h2.is_paused);
    assert_eq!(h2.position_ticks, 25 * TICKS_PER_SECOND);

    // Pause
    send_client_msg(
        &mut host_ws,
        &SyncPlayClientMessage::Pause {
            position_ticks: 40 * TICKS_PER_SECOND,
        },
    )
    .await;
    let (h3, _, _, _) = recv_state(&mut host_ws).await;
    let (g3, _, _, _) = recv_state(&mut guest_ws).await;
    assert_eq!(h3.revision, 4);
    assert_eq!(g3.revision, 4);
    assert!(h3.is_paused);
    assert_eq!(h3.position_ticks, 40 * TICKS_PER_SECOND);

    // Seek (clamped >= 0)
    send_client_msg(
        &mut host_ws,
        &SyncPlayClientMessage::Seek {
            position_ticks: 120 * TICKS_PER_SECOND,
        },
    )
    .await;
    let (h4, _, _, summary4) = recv_state(&mut host_ws).await;
    let (g4, _, _, _) = recv_state(&mut guest_ws).await;
    assert_eq!(h4.revision, 5);
    assert_eq!(g4.revision, 5);
    assert_eq!(h4.position_ticks, 120 * TICKS_PER_SECOND);
    assert!(summary4.as_deref().unwrap_or("").contains("2:00"));

    // SetRate clamping upper bound (9.0 -> 4.0) and lower bound (0.05 -> 0.25)
    send_client_msg(
        &mut host_ws,
        &SyncPlayClientMessage::SetRate {
            playback_rate: 9.0,
            position_ticks: 120 * TICKS_PER_SECOND,
        },
    )
    .await;
    let (h5, _, _, _) = recv_state(&mut host_ws).await;
    let (g5, _, _, _) = recv_state(&mut guest_ws).await;
    assert_eq!(h5.revision, 6);
    assert_eq!(g5.revision, 6);
    assert!((h5.playback_rate - 4.0).abs() < 1e-6);

    send_client_msg(
        &mut host_ws,
        &SyncPlayClientMessage::SetRate {
            playback_rate: 0.05,
            position_ticks: 121 * TICKS_PER_SECOND,
        },
    )
    .await;
    let (h6, _, _, _) = recv_state(&mut host_ws).await;
    let (g6, _, _, _) = recv_state(&mut guest_ws).await;
    assert_eq!(h6.revision, 7);
    assert_eq!(g6.revision, 7);
    assert!((h6.playback_rate - 0.25).abs() < 1e-6);

    // SwitchItem rejects unsafe media ID
    send_client_msg(
        &mut host_ws,
        &SyncPlayClientMessage::SwitchItem {
            item_id: "../bad".into(),
            item_title: Some("Nope".into()),
            position_ticks: 0,
        },
    )
    .await;
    assert!(matches!(
        recv_server_msg(&mut host_ws).await,
        SyncPlayServerMessage::Error { .. }
    ));

    // SwitchItem valid
    send_client_msg(
        &mut host_ws,
        &SyncPlayClientMessage::SwitchItem {
            item_id: "ep-202".into(),
            item_title: Some("Episode\tTwo".into()),
            position_ticks: 5 * TICKS_PER_SECOND,
        },
    )
    .await;
    let (h7, _, _, _) = recv_state(&mut host_ws).await;
    let (g7, _, _, _) = recv_state(&mut guest_ws).await;
    assert_eq!(h7.revision, 8);
    assert_eq!(g7.revision, 8);
    assert_eq!(h7.item_id, "ep-202");
    assert_eq!(h7.item_title, "Episode Two");
    assert_eq!(h7.position_ticks, 5 * TICKS_PER_SECOND);

    // SetBuffering allowed from Guest even with shared_controls == false
    send_client_msg(
        &mut guest_ws,
        &SyncPlayClientMessage::SetBuffering { is_buffering: true },
    )
    .await;
    let (h8, _, _, _) = recv_state(&mut host_ws).await;
    let (g8, _, _, _) = recv_state(&mut guest_ws).await;
    assert_eq!(h8.revision, 9);
    assert_eq!(g8.revision, 9);
    assert!(h8
        .participants
        .iter()
        .any(|p| p.user_id == sam_sess.user.id && p.is_buffering));

    // Ping -> Pong returns exact client_ms and server_ms without changing revision
    send_client_msg(
        &mut guest_ws,
        &SyncPlayClientMessage::Ping { client_ms: 987_654 },
    )
    .await;
    match recv_server_msg(&mut guest_ws).await {
        SyncPlayServerMessage::Pong {
            client_ms,
            server_ms,
        } => {
            assert_eq!(client_ms, 987_654);
            assert!(server_ms > 0);
        }
        other => panic!("expected Pong, got {other:?}"),
    }
}

#[tokio::test]
async fn host_only_permissions_and_shared_controls_toggle() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (alex_cookie, _) = login_demo(&client, &srv, "alex").await;
    let (sam_cookie, _) = login_demo(&client, &srv, "sam").await;

    let created = create_room_api(
        &client,
        &srv,
        &alex_cookie,
        &CreateSyncPlayRoomRequest {
            item_id: "movie-perm".into(),
            item_title: Some("Interstellar".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        },
    )
    .await;

    let mut host_ws = connect_syncplay_ws(&srv, &created.code, &alex_cookie).await;
    let _ = recv_state(&mut host_ws).await;
    let mut guest_ws = connect_syncplay_ws(&srv, &created.code, &sam_cookie).await;
    let _ = recv_state(&mut host_ws).await;
    let _ = recv_state(&mut guest_ws).await;

    // Guest cannot control playback or toggle shared controls while shared_controls == false.
    for denied in [
        SyncPlayClientMessage::Play { position_ticks: 0 },
        SyncPlayClientMessage::Pause { position_ticks: 0 },
        SyncPlayClientMessage::Seek {
            position_ticks: 30 * TICKS_PER_SECOND,
        },
        SyncPlayClientMessage::SetRate {
            playback_rate: 1.5,
            position_ticks: 0,
        },
        SyncPlayClientMessage::SwitchItem {
            item_id: "other-item".into(),
            item_title: None,
            position_ticks: 0,
        },
        SyncPlayClientMessage::SetSharedControls {
            shared_controls: true,
        },
    ] {
        send_client_msg(&mut guest_ws, &denied).await;
        match recv_server_msg(&mut guest_ws).await {
            SyncPlayServerMessage::Error { message } => {
                assert!(message.to_ascii_lowercase().contains("host"));
            }
            other => panic!("expected Error for {denied:?}, got {other:?}"),
        }
    }

    // Host enables shared controls.
    send_client_msg(
        &mut host_ws,
        &SyncPlayClientMessage::SetSharedControls {
            shared_controls: true,
        },
    )
    .await;
    let (h_shared, _, _, _) = recv_state(&mut host_ws).await;
    let (g_shared, _, _, _) = recv_state(&mut guest_ws).await;
    assert!(h_shared.shared_controls);
    assert!(g_shared.shared_controls);

    // Even when shared_controls == true, SetSharedControls remains strictly host-only!
    send_client_msg(
        &mut guest_ws,
        &SyncPlayClientMessage::SetSharedControls {
            shared_controls: false,
        },
    )
    .await;
    assert!(matches!(
        recv_server_msg(&mut guest_ws).await,
        SyncPlayServerMessage::Error { .. }
    ));

    // Guest can now control playback.
    send_client_msg(
        &mut guest_ws,
        &SyncPlayClientMessage::Play {
            position_ticks: 60 * TICKS_PER_SECOND,
        },
    )
    .await;
    let (h_play, _, _, _) = recv_state(&mut host_ws).await;
    let (g_play, _, _, _) = recv_state(&mut guest_ws).await;
    assert!(!h_play.is_paused);
    assert!(!g_play.is_paused);
    assert_eq!(h_play.position_ticks, 60 * TICKS_PER_SECOND);
}

#[tokio::test]
async fn host_disconnect_auto_promotion_and_multitab_safety() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (alex_cookie, alex_sess) = login_demo(&client, &srv, "alex").await;
    let (sam_cookie, sam_sess) = login_demo(&client, &srv, "sam").await;
    let (taylor_cookie, taylor_sess) = login_demo(&client, &srv, "admin").await;

    let created = create_room_api(
        &client,
        &srv,
        &alex_cookie,
        &CreateSyncPlayRoomRequest {
            item_id: "movie-host".into(),
            item_title: Some("Dune".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        },
    )
    .await;

    // Host opens two tabs.
    let mut host_tab_1 = connect_syncplay_ws(&srv, &created.code, &alex_cookie).await;
    let _ = recv_state(&mut host_tab_1).await;
    let mut host_tab_2 = connect_syncplay_ws(&srv, &created.code, &alex_cookie).await;
    let _ = recv_state(&mut host_tab_2).await;

    // Sam joins first, then Taylor (admin) joins second.
    let mut sam_ws = connect_syncplay_ws(&srv, &created.code, &sam_cookie).await;
    let _ = recv_state(&mut host_tab_1).await;
    let _ = recv_state(&mut host_tab_2).await;
    let (s_join, _, _, _) = recv_state(&mut sam_ws).await;
    assert_eq!(s_join.participants.len(), 2);

    let mut taylor_ws = connect_syncplay_ws(&srv, &created.code, &taylor_cookie).await;
    let _ = recv_state(&mut host_tab_1).await;
    let _ = recv_state(&mut host_tab_2).await;
    let _ = recv_state(&mut sam_ws).await;
    let (t_join, _, _, _) = recv_state(&mut taylor_ws).await;
    assert_eq!(t_join.participants.len(), 3);

    // Closing only Tab 1 of the host must NOT drop host or promote anyone.
    let _ = host_tab_1.close(None).await;
    drop(host_tab_1);
    // Allow server drop handler to settle cleanly before verifying Tab 2 remains host.
    tokio::time::sleep(Duration::from_millis(50)).await;
    // Host Tab 2 can still send host-only Play.
    send_client_msg(
        &mut host_tab_2,
        &SyncPlayClientMessage::Play { position_ticks: 0 },
    )
    .await;
    let (after_tab1, _, _, _) = recv_state(&mut sam_ws).await;
    let _ = recv_state(&mut taylor_ws).await;
    let _ = recv_state(&mut host_tab_2).await;
    assert_eq!(after_tab1.host_user_id, alex_sess.user.id);
    assert_eq!(after_tab1.participants.len(), 3);

    // Closing Host Tab 2 (last tab) promotes earliest-joined participant (`sam`) deterministically.
    let _ = host_tab_2.close(None).await;
    drop(host_tab_2);
    let (s_promoted, _, _, summary) = recv_state(&mut sam_ws).await;
    let (t_promoted, _, _, _) = recv_state(&mut taylor_ws).await;
    assert_eq!(s_promoted.host_user_id, sam_sess.user.id);
    assert_eq!(t_promoted.host_user_id, sam_sess.user.id);
    assert_eq!(s_promoted.participants.len(), 2);
    assert!(summary.as_deref().unwrap_or("").contains("now host"));

    // Explicit REST leave by `sam` closes `sam_ws` (4002) and promotes `taylor`.
    let leave = client
        .post(srv.url(&format!("/api/hub/syncplay/rooms/{}/leave", created.code)))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("sam leave");
    assert_eq!(leave.status(), reqwest::StatusCode::OK);
    assert_ws_closed_with(&mut sam_ws, 4002, "left_room").await;

    let (t_host, _, _, _) = recv_state(&mut taylor_ws).await;
    assert_eq!(t_host.host_user_id, taylor_sess.user.id);
    assert_eq!(t_host.participants.len(), 1);
}

#[tokio::test]
async fn rate_limits_and_oversized_ws_payload_rejected() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (alex_cookie, _) = login_demo(&client, &srv, "alex").await;

    let created = create_room_api(
        &client,
        &srv,
        &alex_cookie,
        &CreateSyncPlayRoomRequest {
            item_id: "movie-rl".into(),
            item_title: Some("Rate Limit Test".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        },
    )
    .await;

    let mut host_ws = connect_syncplay_ws(&srv, &created.code, &alex_cookie).await;
    let _ = recv_state(&mut host_ws).await;

    // Oversized > 8 KB text frame returns SyncPlayServerMessage::Error.
    let huge = format!(
        r#"{{"type":"switch_item","item_id":"movie-1","item_title":"{}"}}"#,
        "x".repeat(SYNCPLAY_MAX_WS_BYTES + 256)
    );
    host_ws
        .send(WsMsg::Text(huge.into()))
        .await
        .expect("send oversized frame");
    match recv_server_msg(&mut host_ws).await {
        SyncPlayServerMessage::Error { message } => {
            assert!(message.contains("8 KB"));
        }
        other => panic!("expected size limit Error, got {other:?}"),
    }

    // Burst > 20 WS control messages triggers per-connection WS rate limit Error.
    let mut hit_ws_limit = false;
    for i in 0..25 {
        send_client_msg(
            &mut host_ws,
            &SyncPlayClientMessage::Seek {
                position_ticks: i * TICKS_PER_SECOND,
            },
        )
        .await;
        match recv_server_msg(&mut host_ws).await {
            SyncPlayServerMessage::State { .. } => {}
            SyncPlayServerMessage::Error { message } => {
                assert!(message.to_ascii_lowercase().contains("rate limit"));
                hit_ws_limit = true;
                break;
            }
            other => panic!("unexpected frame during WS rate limit test: {other:?}"),
        }
    }
    assert!(
        hit_ws_limit,
        "expected WS per-connection rate limit to trigger"
    );

    // REST room creation rate limit (already created 1 above; bursting more hits 429).
    let mut hit_rest_limit = false;
    for i in 0..20 {
        let resp = client
            .post(srv.url("/api/hub/syncplay/rooms"))
            .header(reqwest::header::COOKIE, &alex_cookie)
            .header(reqwest::header::ORIGIN, &srv.origin)
            .json(&CreateSyncPlayRoomRequest {
                item_id: format!("movie-burst-{i}"),
                item_title: Some("Burst".into()),
                shared_controls: false,
                position_ticks: 0,
                is_paused: true,
            })
            .send()
            .await
            .expect("burst create");
        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            hit_rest_limit = true;
            break;
        }
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    }
    assert!(hit_rest_limit, "expected REST room create rate limit (429)");
}

#[tokio::test]
async fn session_revocation_logout_and_user_disconnect_close_ws() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (cookie_a, sess_a) = login_demo(&client, &srv, "alex").await;
    let (cookie_b, _) = login_demo(&client, &srv, "alex").await;
    let (cookie_c, _) = login_demo(&client, &srv, "alex").await;

    let created = create_room_api(
        &client,
        &srv,
        &cookie_a,
        &CreateSyncPlayRoomRequest {
            item_id: "movie-sess".into(),
            item_title: Some("Session Teardown".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        },
    )
    .await;

    let mut ws_a = connect_syncplay_ws(&srv, &created.code, &cookie_a).await;
    let _ = recv_state(&mut ws_a).await;
    let mut ws_b = connect_syncplay_ws(&srv, &created.code, &cookie_b).await;
    let _ = recv_state(&mut ws_b).await;
    let mut ws_c = connect_syncplay_ws(&srv, &created.code, &cookie_c).await;
    let _ = recv_state(&mut ws_c).await;

    // Logout Session A -> ws_a closes immediately with 4001; ws_b stays alive.
    let logout = client
        .post(srv.url("/api/hub/auth/logout"))
        .header(reqwest::header::COOKIE, &cookie_a)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("logout session A");
    assert_eq!(logout.status(), reqwest::StatusCode::OK);
    assert_ws_closed_with(&mut ws_a, 4001, "session_revoked").await;

    send_client_msg(&mut ws_b, &SyncPlayClientMessage::Ping { client_ms: 111 }).await;
    assert!(matches!(
        recv_server_msg(&mut ws_b).await,
        SyncPlayServerMessage::Pong { client_ms: 111, .. }
    ));

    // Revoke other sessions from Session B -> ws_c closes immediately with 4001; ws_b stays alive.
    let revoke_others = client
        .post(srv.url("/api/hub/auth/sessions/revoke-others"))
        .header(reqwest::header::COOKIE, &cookie_b)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("revoke others");
    assert_eq!(revoke_others.status(), reqwest::StatusCode::OK);
    assert_ws_closed_with(&mut ws_c, 4001, "session_revoked").await;

    send_client_msg(&mut ws_b, &SyncPlayClientMessage::Ping { client_ms: 222 }).await;
    assert!(matches!(
        recv_server_msg(&mut ws_b).await,
        SyncPlayServerMessage::Pong { client_ms: 222, .. }
    ));

    // User-wide disconnect (ban/delete) immediately closes ws_b with 4001.
    srv.state.syncplay.disconnect_user(&sess_a.user.id);
    assert_ws_closed_with(&mut ws_b, 4001, "session_revoked").await;
}

#[tokio::test]
async fn idle_room_reaper_removes_expired_empty_rooms() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (alex_cookie, _) = login_demo(&client, &srv, "alex").await;

    let created = create_room_api(
        &client,
        &srv,
        &alex_cookie,
        &CreateSyncPlayRoomRequest {
            item_id: "movie-reap".into(),
            item_title: Some("Idle Room".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        },
    )
    .await;

    // Connect and then disconnect so the room becomes empty.
    let mut ws = connect_syncplay_ws(&srv, &created.code, &alex_cookie).await;
    let _ = recv_state(&mut ws).await;
    let _ = ws.close(None).await;
    drop(ws);

    // Under normal 5-minute TTL, recently emptied room is NOT reaped yet.
    assert_eq!(srv.state.syncplay.reap_idle_rooms(), 0);
    assert_eq!(srv.state.syncplay.room_count(), 1);

    // Poll cleanly until server-side WsRoomConnGuard has dropped and Duration::ZERO reaps the room.
    let mut reaped = 0;
    for _ in 0..100 {
        reaped = srv.state.syncplay.reap_idle_rooms_with_ttl(Duration::ZERO);
        if reaped == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(reaped, 1, "expected idle room to be reaped once WS closed");
    assert_eq!(srv.state.syncplay.room_count(), 0);

    // Connecting WS to the reaped room now fails with HTTP 404.
    let url = srv.ws_url(&format!("/api/hub/syncplay/rooms/{}/ws", created.code));
    let mut req = url.into_client_request().expect("build ws req");
    req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(&alex_cookie).expect("cookie"),
    );
    req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&srv.origin).expect("origin"),
    );
    match tokio_tungstenite::connect_async(req).await {
        Err(WsError::Http(resp)) => assert_eq!(resp.status(), 404),
        other => panic!("expected 404 after reaping, got {other:?}"),
    }
}

#[tokio::test]
async fn unauthorized_and_bad_origin_ws_rejected() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (alex_cookie, _) = login_demo(&client, &srv, "alex").await;

    let created = create_room_api(
        &client,
        &srv,
        &alex_cookie,
        &CreateSyncPlayRoomRequest {
            item_id: "movie-sec".into(),
            item_title: Some("Security Check".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        },
    )
    .await;

    let ws_url = srv.ws_url(&format!("/api/hub/syncplay/rooms/{}/ws", created.code));

    // 1. Missing session cookie (valid Origin) -> 401 Unauthorized.
    let mut no_cookie_req = ws_url.clone().into_client_request().expect("req");
    no_cookie_req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&srv.origin).expect("origin"),
    );
    match tokio_tungstenite::connect_async(no_cookie_req).await {
        Err(WsError::Http(resp)) => assert_eq!(resp.status(), 401),
        other => panic!("expected 401 for unauthenticated WS, got {other:?}"),
    }

    // 2. Valid session cookie + evil Origin -> 403 Forbidden.
    let mut bad_origin_req = ws_url.clone().into_client_request().expect("req");
    bad_origin_req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(&alex_cookie).expect("cookie"),
    );
    bad_origin_req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_static("https://evil.example"),
    );
    match tokio_tungstenite::connect_async(bad_origin_req).await {
        Err(WsError::Http(resp)) => assert_eq!(resp.status(), 403),
        other => panic!("expected 403 for cross-origin WS, got {other:?}"),
    }

    // 3. Valid session cookie + missing Origin -> 403 Forbidden.
    let mut no_origin_req = ws_url.into_client_request().expect("req");
    no_origin_req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(&alex_cookie).expect("cookie"),
    );
    match tokio_tungstenite::connect_async(no_origin_req).await {
        Err(WsError::Http(resp)) => assert_eq!(resp.status(), 403),
        other => panic!("expected 403 for missing-origin WS, got {other:?}"),
    }

    // 4. Valid auth & origin + unknown room code -> 404 Not Found.
    let missing_url = srv.ws_url("/api/hub/syncplay/rooms/ZZZZZZ/ws");
    let mut missing_req = missing_url.into_client_request().expect("req");
    missing_req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(&alex_cookie).expect("cookie"),
    );
    missing_req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&srv.origin).expect("origin"),
    );
    match tokio_tungstenite::connect_async(missing_req).await {
        Err(WsError::Http(resp)) => assert_eq!(resp.status(), 404),
        other => panic!("expected 404 for unknown room WS, got {other:?}"),
    }
}

#[tokio::test]
async fn per_user_room_cap_and_zero_conn_host_eviction_work() {
    let srv = spawn_test_server().await;
    let client = http_client();
    let (alex_cookie, alex_sess) = login_demo(&client, &srv, "alex").await;
    let (sam_cookie, sam_sess) = login_demo(&client, &srv, "sam").await;

    // Alex creates 4 rooms (per-user hosted limit) — 5th is rejected with 429, while Sam can still create.
    let mut first_code = String::new();
    for i in 0..4 {
        let room = create_room_api(
            &client,
            &srv,
            &alex_cookie,
            &CreateSyncPlayRoomRequest {
                item_id: format!("movie-cap-{i}"),
                item_title: Some(format!("Cap {i}")),
                shared_controls: false,
                position_ticks: 0,
                is_paused: true,
            },
        )
        .await;
        if i == 0 {
            first_code = room.code;
        }
    }

    let fifth = client
        .post(srv.url("/api/hub/syncplay/rooms"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateSyncPlayRoomRequest {
            item_id: "movie-cap-5".into(),
            item_title: Some("Cap 5".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        })
        .send()
        .await
        .expect("5th create");
    assert_eq!(fifth.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    // Another user (Sam) is NOT locked out by Alex hitting their per-user hosted cap.
    let sam_room = create_room_api(
        &client,
        &srv,
        &sam_cookie,
        &CreateSyncPlayRoomRequest {
            item_id: "movie-sam".into(),
            item_title: Some("Sam Room".into()),
            shared_controls: false,
            position_ticks: 0,
            is_paused: true,
        },
    )
    .await;
    assert_eq!(sam_room.host_user_id, sam_sess.user.id);

    // Sam joins Alex's first room (where Alex has 0 WS connections).
    let mut sam_ws = connect_syncplay_ws(&srv, &first_code, &sam_cookie).await;
    let (initial, _, _, _) = recv_state(&mut sam_ws).await;
    assert_eq!(initial.host_user_id, alex_sess.user.id);
    assert_eq!(initial.participants.len(), 2);

    // Banning / disconnecting Alex immediately evicts the 0-conn creator and promotes Sam to host.
    srv.state.syncplay.disconnect_user(&alex_sess.user.id);
    let (promoted, _, _, summary) = recv_state(&mut sam_ws).await;
    assert_eq!(promoted.host_user_id, sam_sess.user.id);
    assert_eq!(promoted.participants.len(), 1);
    assert!(summary.as_deref().unwrap_or("").contains("now host"));
}
