//! Integration tests for Music foundation seams:
//! - Default disabled behavior (`MUSIC_ENABLED=false`): /music unreachable, not advertised, API 503.
//! - Enabled behavior (`MUSIC_ENABLED=true`): SPA prefix accepts dots, stub 501 in non-demo mode.
//! - Live revocation (`PATCH /api/hub/admin/tube/users/{id}`): WS `MusicStatusUpdated`, party teardown, 403.

use std::{net::SocketAddr, time::Duration};

use axum::http::{header, HeaderValue};
use futures::StreamExt;
use mchub_models::{
    LoginRequest, MusicPartyParticipant, MusicPartyRoom, PublicConfig, SessionResponse,
    WsServerEvent,
};
use mchub_server::{build_router, config::Config, state::AppState};
use reqwest::StatusCode;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

struct TestServer {
    addr: SocketAddr,
    origin: String,
    state: std::sync::Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

async fn spawn_server(demo_mode: bool, music_enabled: bool) -> TestServer {
    let temp = tempfile::tempdir().expect("create tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&data_dir).expect("create data_dir");
    std::fs::create_dir_all(&dist_dir).expect("create dist_dir");
    std::fs::write(
        dist_dir.join("index.html"),
        "<!doctype html><html><head><title>McHub</title></head><body>SPA_ROOT</body></html>",
    )
    .expect("write dummy index.html");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("listener addr");
    let origin = format!("http://{addr}");

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_origin = Some(origin.clone());
    config.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = demo_mode;
    config.music.enabled = music_enabled;

    let state = AppState::new(config).expect("init AppState");
    let router = build_router(std::sync::Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve mchub test instance");
    });

    TestServer {
        addr,
        origin,
        state,
        _temp: temp,
    }
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build reqwest client")
}

fn extract_session_cookie(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|s| s.split(';').next())
        .map(str::trim)
        .find(|first| first.starts_with("mchub_session="))
        .map(str::to_string)
}

async fn login(srv: &TestServer, username: &str, password: &str) -> (String, SessionResponse) {
    let client = http();
    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header("Origin", &srv.origin)
        .json(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        })
        .send()
        .await
        .expect("login request");
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = extract_session_cookie(resp.headers()).expect("session cookie");
    let session: SessionResponse = resp.json().await.expect("session json");
    (cookie, session)
}

#[tokio::test]
async fn music_disabled_by_default_hides_spa_config_and_api() {
    let srv = spawn_server(true, false).await;
    let client = http();

    let cfg: PublicConfig = client
        .get(srv.url("/api/hub/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!cfg.music_enabled, "MUSIC_ENABLED must default to false");

    let (cookie, session) = login(&srv, "alex", "demo").await;
    assert!(!session.music.enabled);
    assert!(!session.music.allowed);
    assert!(!session.music.song_cache);

    // An old link still opens McHub, which says that Music is off and goes Home.
    for path in ["/music", "/music/library", "/music/artist/st.vincent"] {
        let resp = client.get(srv.url(path)).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path} must open the app");
    }

    // API endpoints must fail with 503 music_disabled.
    let api_resp = client
        .get(srv.url("/api/hub/music/home"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(api_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value = api_resp.json().await.unwrap();
    assert_eq!(body["code"], "music_disabled");
}

#[tokio::test]
async fn music_enabled_accepts_dotted_spa_paths_and_validates_play_reports() {
    let srv = spawn_server(true, true).await;
    let client = http();

    let cfg: PublicConfig = client
        .get(srv.url("/api/hub/config"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(cfg.music_enabled);

    // SPA routes under /music (including segments with dots) must serve index.html.
    for path in [
        "/music",
        "/music/new",
        "/music/artist/st.vincent",
        "/music/album/mpre.v2.deluxe",
    ] {
        let resp = client.get(srv.url(path)).send().await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "{path} must serve SPA index.html when MUSIC_ENABLED=true"
        );
        let text = resp.text().await.unwrap();
        assert!(text.contains("SPA_ROOT"));
    }

    let (cookie, session) = login(&srv, "alex", "demo").await;
    assert!(session.music.enabled);
    assert!(session.music.allowed);

    // A play report without a song is refused, and so is one from another site.
    let report = |origin: String, body: Value| {
        client
            .post(srv.url("/api/hub/music/plays"))
            .header("Cookie", &cookie)
            .header("Origin", origin)
            .json(&body)
            .send()
    };
    let empty = report(srv.origin.clone(), json!({})).await.unwrap();
    assert_eq!(empty.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let foreign = report(
        "https://evil.example".to_string(),
        json!({ "ref": "trk_x", "ms_played": 40_000 }),
    )
    .await
    .unwrap();
    assert_eq!(foreign.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn revoking_tube_access_revokes_music_leaves_party_and_pushes_ws_event() {
    let srv = spawn_server(true, true).await;
    let client = http();
    let (admin_cookie, _) = login(&srv, "admin", "admin").await;
    let (alex_cookie, alex_session) = login(&srv, "alex", "demo").await;
    assert!(alex_session.music.allowed);

    // Seed an active Music Listen Together party with Alex in it.
    srv.state.music.party.insert_room(MusicPartyRoom {
        code: "MCHUB2".to_string(),
        host_user_id: alex_session.user.id.clone(),
        participants: vec![MusicPartyParticipant {
            user_id: alex_session.user.id.clone(),
            username: alex_session.user.username.clone(),
            display_name: alex_session.user.display_name.clone(),
            avatar_url: None,
            is_host: true,
        }],
        revision: 1,
        ..Default::default()
    });
    assert_eq!(
        srv.state
            .music
            .party
            .list_rooms_for_user(&alex_session.user.id)
            .len(),
        1
    );

    // Connect Alex's WebSocket to verify MusicStatusUpdated + MusicPartyUpdated events.
    let ws_url = format!("ws://{}/api/hub/ws", srv.addr);
    let mut ws_req = ws_url.into_client_request().unwrap();
    ws_req
        .headers_mut()
        .insert(header::COOKIE, HeaderValue::from_str(&alex_cookie).unwrap());
    ws_req
        .headers_mut()
        .insert(header::ORIGIN, HeaderValue::from_str(&srv.origin).unwrap());
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect alex ws");

    // Admin revokes Alex's YouTube/Music access.
    let revoke_resp = client
        .patch(srv.url(&format!(
            "/api/hub/admin/tube/users/{}",
            alex_session.user.id
        )))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .json(&json!({ "enabled": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), StatusCode::OK);

    // Alex should immediately be removed from the Music party.
    assert!(
        srv.state
            .music
            .party
            .list_rooms_for_user(&alex_session.user.id)
            .is_empty(),
        "revoking access must leave active Music parties"
    );

    // Subsequent /api/hub/music/* call returns 403 music_access_disabled.
    let denied = client
        .get(srv.url("/api/hub/music/home"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let denied_body: Value = denied.json().await.unwrap();
    assert_eq!(denied_body["code"], "music_access_disabled");

    // Alex's WebSocket receives MusicStatusUpdated { allowed: false } and MusicPartyUpdated.
    let mut saw_music_status = false;
    let mut saw_music_party = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && !(saw_music_status && saw_music_party) {
        let Ok(Some(Ok(msg))) =
            tokio::time::timeout(Duration::from_millis(500), ws_stream.next()).await
        else {
            break;
        };
        if let WsMsg::Text(txt) = msg {
            if let Ok(ev) = serde_json::from_str::<WsServerEvent>(&txt) {
                match ev {
                    WsServerEvent::MusicStatusUpdated { music } => {
                        assert!(music.enabled);
                        assert!(!music.allowed);
                        saw_music_status = true;
                    }
                    WsServerEvent::MusicPartyUpdated { code, .. } if code == "MCHUB2" => {
                        saw_music_party = true;
                    }
                    _ => {}
                }
            }
        }
    }
    assert!(
        saw_music_status,
        "expected WsServerEvent::MusicStatusUpdated"
    );
    assert!(saw_music_party, "expected WsServerEvent::MusicPartyUpdated");
}

#[tokio::test]
async fn demo_audio_serves_range_206_audio_mp4_and_demo_art_serves_svg() {
    let srv = spawn_server(true, true).await;
    let client = http();
    let (cookie, _) = login(&srv, "admin", "admin").await;

    let play_resp = client
        .get(srv.url("/api/hub/music/tracks/trk_demo_001/play"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(play_resp.status(), StatusCode::OK);
    let playback: mchub_models::MusicPlayback = play_resp.json().await.unwrap();
    assert!(playback.url.starts_with("/api/hub/music/demo-audio/"));
    assert_eq!(playback.mime, "audio/mp4");

    let range_resp = client
        .get(srv.url(&playback.url))
        .header("Cookie", &cookie)
        .header("Range", "bytes=0-1023")
        .send()
        .await
        .unwrap();
    assert_eq!(range_resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        range_resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok()),
        Some("audio/mp4")
    );
    assert_eq!(
        range_resp
            .headers()
            .get("accept-ranges")
            .and_then(|v| v.to_str().ok()),
        Some("bytes")
    );
    assert!(
        range_resp
            .headers()
            .get("content-range")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|cr| cr.starts_with("bytes 0-1023/")),
        "expected Content-Range header"
    );
    let body = range_resp.bytes().await.unwrap();
    assert_eq!(body.len(), 1024);

    let art_resp = client
        .get(srv.url("/api/hub/music/demo-art/album/alb_01"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(art_resp.status(), StatusCode::OK);
    assert!(art_resp
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.starts_with("image/svg+xml")));
    let svg = art_resp.text().await.unwrap();
    assert!(svg.starts_with("<svg") && svg.contains("viewBox="));
}
