//! Integration tests for the native YouTube subsystem (`/api/hub/tube/*`) running against a
//! real `build_router(AppState::new(..))` in demo mode (deterministic fixtures, no network).

use std::{net::SocketAddr, time::Duration};

use axum::http::{header, HeaderValue};
use futures::{SinkExt, StreamExt};
use mchub_models::{
    LoginRequest, TubeArchiveJob, TubeArchiveStatus, TubeChannelDetail, TubeChannelGroup,
    TubeCommentsResponse, TubeFeedResponse, TubeHistoryResponse, TubeImportResult,
    TubePartyRoomState, TubePlaylistDetail, TubePlaylistSummary, TubePrefsEnvelope,
    TubeRemotePlaylistDetail, TubeRemotePlaylistSummary, TubeResolveResponse, TubeSearchResponse,
    TubeSubscriptionItem, TubeSuggestionsResponse, TubeVideoKind, TubeWatchHistoryItem,
    TubeWatchResponse, WsServerEvent,
};
use mchub_server::{build_router, config::Config, state::AppState};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

const DEMO_MP4_LEN: u64 = 1_047_231;
const AURORA_CHANNEL: &str = "UCmcDemoAuroraLabs000001";
const PIXEL_CHANNEL: &str = "UCmcDemoPixelForge000002";
const AURORA_VIDEO: &str = "mcdAurora01";

struct TestServer {
    addr: SocketAddr,
    origin: String,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

async fn spawn_demo_server() -> TestServer {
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
    config.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = true;

    let state = AppState::new(config).expect("init AppState");
    state.db.seed_demo_data().expect("seed demo data");
    let router = build_router(state);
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

/// A logged-in demo user.
struct User<'a> {
    http: reqwest::Client,
    srv: &'a TestServer,
    cookie: String,
}

impl<'a> User<'a> {
    async fn login(srv: &'a TestServer, username: &str, password: &str) -> User<'a> {
        let http = http();
        let resp = http
            .post(srv.url("/api/hub/auth/login"))
            .header(reqwest::header::ORIGIN, &srv.origin)
            .json(&LoginRequest {
                username: username.to_string(),
                password: password.to_string(),
            })
            .send()
            .await
            .expect("login request");
        assert_eq!(resp.status(), StatusCode::OK, "login {username}");
        let cookie = extract_session_cookie(resp.headers()).expect("session cookie");
        User { http, srv, cookie }
    }

    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, self.srv.url(path))
            .header(reqwest::header::COOKIE, &self.cookie)
            .header(reqwest::header::ORIGIN, &self.srv.origin)
    }

    async fn get(&self, path: &str) -> reqwest::Response {
        self.request(Method::GET, path)
            .send()
            .await
            .expect("GET request")
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> T {
        let resp = self.get(path).await;
        let status = resp.status();
        let body = resp.text().await.expect("read body");
        assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("parse GET {path}: {e}: {body}"))
    }

    async fn send(&self, method: Method, path: &str, body: Option<Value>) -> reqwest::Response {
        let mut req = self.request(method, path);
        if let Some(body) = body {
            req = req.json(&body);
        }
        req.send().await.expect("send request")
    }

    async fn send_json<T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
        expected: StatusCode,
    ) -> T {
        let resp = self.send(method.clone(), path, body).await;
        let status = resp.status();
        let text = resp.text().await.expect("read body");
        assert_eq!(status, expected, "{method} {path}: {text}");
        serde_json::from_str(&text).unwrap_or_else(|e| panic!("parse {method} {path}: {e}: {text}"))
    }
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn connect_ws(user: &User<'_>) -> WsStream {
    let mut req = format!("ws://{}/api/hub/ws", user.srv.addr)
        .into_client_request()
        .expect("ws request");
    req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(&user.cookie).expect("cookie header"),
    );
    req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&user.srv.origin).expect("origin header"),
    );
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .expect("connect WebSocket");
    ws
}

async fn wait_for_ws_event(
    ws: &mut WsStream,
    mut pred: impl FnMut(&WsServerEvent) -> bool,
) -> WsServerEvent {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for WebSocket event"),
            msg = ws.next() => match msg {
                Some(Ok(WsMsg::Text(txt))) => {
                    let ev: WsServerEvent = serde_json::from_str(&txt)
                        .unwrap_or_else(|e| panic!("invalid WsServerEvent '{txt}': {e}"));
                    if pred(&ev) {
                        return ev;
                    }
                }
                Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                other => panic!("unexpected WebSocket frame: {other:?}"),
            },
        }
    }
}

fn error_code(body: &str) -> String {
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("code").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_default()
}

// =============================================================================================
// Auth gating
// =============================================================================================

#[tokio::test]
async fn tube_auth_gating_admin_toggle_and_logout_eviction() {
    let srv = spawn_demo_server().await;
    let anon = http();

    // Unauthenticated → 401 (feed, watch, sealed stream).
    for path in [
        "/api/hub/tube/feed",
        "/api/hub/tube/watch/mcdAurora01",
        "/api/hub/tube/s/not-a-token",
        "/api/hub/tube/demo-media/mcdAurora01",
    ] {
        let resp = anon.get(srv.url(path)).send().await.expect("anon request");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
    }

    let alex = User::login(&srv, "alex", "demo").await;
    let admin = User::login(&srv, "admin", "admin").await;
    assert_eq!(
        alex.get("/api/hub/tube/feed").await.status(),
        StatusCode::OK
    );
    // Warm the tube auth cache, then make sure the admin toggle evicts it instantly.
    assert_eq!(
        alex.get("/api/hub/tube/prefs").await.status(),
        StatusCode::OK
    );
    // Garbage sealed tokens are 404 (never 500) for an authenticated viewer.
    assert_eq!(
        alex.get("/api/hub/tube/s/not-a-token").await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        alex.get("/api/hub/tube/hls/not-a-token").await.status(),
        StatusCode::NOT_FOUND
    );

    let mut alex_ws = connect_ws(&alex).await;

    // Non-admins cannot toggle access.
    let resp = alex
        .send(
            Method::PATCH,
            "/api/hub/admin/tube/users/demo-alex",
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    let row: Value = admin
        .send_json(
            Method::PATCH,
            "/api/hub/admin/tube/users/demo-alex",
            Some(json!({ "enabled": false })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(row["user_id"], "demo-alex");
    assert_eq!(row["tube_enabled"], false);

    let ev = wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeStatusUpdated { .. })
    })
    .await;
    match ev {
        WsServerEvent::TubeStatusUpdated { tube } => {
            assert!(tube.enabled);
            assert!(!tube.allowed);
            assert!(tube.demo_mode);
        }
        other => panic!("unexpected event {other:?}"),
    }

    let resp = alex.get("/api/hub/tube/feed").await;
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        error_code(&resp.text().await.unwrap()),
        "tube_access_disabled"
    );
    // Other hub routes keep working for the disabled user.
    assert_eq!(alex.get("/api/hub/auth/me").await.status(), StatusCode::OK);

    let users: Vec<Value> = admin.get_json("/api/hub/admin/tube/users").await;
    let alex_row = users
        .iter()
        .find(|u| u["user_id"] == "demo-alex")
        .expect("alex row");
    assert_eq!(alex_row["tube_enabled"], false);

    let _: Value = admin
        .send_json(
            Method::PATCH,
            "/api/hub/admin/tube/users/demo-alex",
            Some(json!({ "enabled": true })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(
        alex.get("/api/hub/tube/feed").await.status(),
        StatusCode::OK
    );

    let resp = admin
        .send(
            Method::PATCH,
            "/api/hub/admin/tube/users/no-such-user",
            Some(json!({ "enabled": false })),
        )
        .await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Logout evicts the cached tube session immediately.
    let resp = alex.send(Method::POST, "/api/hub/auth/logout", None).await;
    assert!(resp.status().is_success(), "logout: {}", resp.status());
    assert_eq!(
        alex.get("/api/hub/tube/feed").await.status(),
        StatusCode::UNAUTHORIZED
    );

    // Admin health + canary + reset + users.
    let health: Value = admin.get_json("/api/hub/admin/tube/health").await;
    assert_eq!(health["enabled"], true);
    assert_eq!(health["demo_mode"], true);
    assert_eq!(health["active_streams"], 0);
    assert_eq!(health["rss_breaker_open"], false);
    assert_eq!(health["egress_family"], "ipv4");
    let canary: Value = admin
        .send_json(
            Method::POST,
            "/api/hub/admin/tube/canary",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(canary["ok"], true);
    let reset: Value = admin
        .send_json(
            Method::POST,
            "/api/hub/admin/tube/reset",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(reset["enabled"], true);
    assert_eq!(reset["rss_breaker_open"], false);
    let sam = User::login(&srv, "sam", "demo").await;
    assert_eq!(
        sam.get("/api/hub/admin/tube/health").await.status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        sam.send(Method::POST, "/api/hub/admin/tube/reset", None)
            .await
            .status(),
        StatusCode::FORBIDDEN
    );
}

// =============================================================================================
// Browse, watch, media and image proxies
// =============================================================================================

#[tokio::test]
async fn tube_demo_watch_media_browse_and_signed_images() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;

    // Watch bundle: same-origin media, captions and images only.
    let watch: TubeWatchResponse = alex.get_json("/api/hub/tube/watch/mcdAurora01").await;
    assert_eq!(watch.video.video_id, AURORA_VIDEO);
    let progressive = watch.progressive_url.clone().expect("progressive url");
    assert!(
        progressive.starts_with("/api/hub/tube/demo-media/"),
        "{progressive}"
    );
    assert!(watch.video.thumbnail_url.starts_with("/api/hub/tube/img/"));
    assert!(!watch.captions.is_empty());
    for c in &watch.captions {
        assert!(c.vtt_url.starts_with("/api/hub/tube/"), "{}", c.vtt_url);
    }
    assert!(!watch.related.is_empty());
    for v in &watch.related {
        assert!(v.thumbnail_url.starts_with("/api/hub/tube/img/"));
    }
    assert!(!watch.subscribed && !watch.in_watch_later && !watch.liked);
    assert!(watch.resume_secs.is_none());
    let resp = alex.get("/api/hub/tube/watch/not-an-id").await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = alex.get("/api/hub/tube/watch/dQw4w9WgXcQ").await;
    assert_eq!(resp.status(), StatusCode::NOT_FOUND);

    // Demo videos have no DASH manifest; the progressive demo MP4 serves byte ranges.
    assert_eq!(
        alex.get("/api/hub/tube/watch/mcdAurora01/manifest.mpd")
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
    let resp = alex
        .request(Method::GET, &progressive)
        .header(reqwest::header::RANGE, "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers()[reqwest::header::CONTENT_RANGE],
        format!("bytes 0-99/{DEMO_MP4_LEN}").as_str()
    );
    assert_eq!(resp.headers()[reqwest::header::ACCEPT_RANGES], "bytes");
    assert_eq!(resp.headers()[reqwest::header::CONTENT_TYPE], "video/mp4");
    let bytes = resp.bytes().await.unwrap();
    assert_eq!(bytes.len(), 100);
    assert_eq!(&bytes[4..8], b"ftyp");

    let resp = alex
        .request(Method::GET, &progressive)
        .header(reqwest::header::RANGE, "bytes=-10")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        resp.headers()[reqwest::header::CONTENT_RANGE],
        format!(
            "bytes {}-{}/{DEMO_MP4_LEN}",
            DEMO_MP4_LEN - 10,
            DEMO_MP4_LEN - 1
        )
        .as_str()
    );
    let resp = alex
        .request(Method::GET, &progressive)
        .header(reqwest::header::RANGE, "bytes=99999999-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        resp.headers()[reqwest::header::CONTENT_RANGE],
        format!("bytes */{DEMO_MP4_LEN}").as_str()
    );
    let resp = alex.get(&progressive).await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[reqwest::header::CONTENT_LENGTH],
        DEMO_MP4_LEN.to_string().as_str()
    );

    // Captions (demo asset + caption proxy route).
    let resp = alex
        .get("/api/hub/tube/demo-media/mcdAurora01/captions.en.vtt")
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = alex.get("/api/hub/tube/captions/mcdAurora01/en").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()[reqwest::header::CONTENT_TYPE],
        "text/vtt; charset=utf-8"
    );
    assert!(resp.text().await.unwrap().starts_with("WEBVTT"));

    // Comments, search, suggestions.
    let comments: TubeCommentsResponse = alex.get_json("/api/hub/tube/comments/mcdAurora01").await;
    assert!(!comments.comments.is_empty());
    let search: TubeSearchResponse = alex.get_json("/api/hub/tube/search?q=aurora").await;
    assert!(!search.items.is_empty());
    assert_eq!(
        alex.get("/api/hub/tube/search?q=").await.status(),
        StatusCode::BAD_REQUEST
    );
    let suggestions: TubeSuggestionsResponse =
        alex.get_json("/api/hub/tube/suggestions?q=aur").await;
    assert_eq!(suggestions.query, "aur");

    // Channel by handle and id, playlist, resolve.
    let by_handle: TubeChannelDetail = alex.get_json("/api/hub/tube/channel/@auroralabs").await;
    assert_eq!(by_handle.channel.channel_id, AURORA_CHANNEL);
    let by_id: TubeChannelDetail = alex
        .get_json(&format!(
            "/api/hub/tube/channel/{AURORA_CHANNEL}?tab=videos"
        ))
        .await;
    assert!(!by_id.videos.is_empty());
    assert!(!by_id.channel.subscribed);
    let playlist: TubeRemotePlaylistDetail = alex
        .get_json("/api/hub/tube/playlist/PLmcDemoAuroraBest01")
        .await;
    assert!(!playlist.items.is_empty());
    assert!(!playlist.playlist.saved);

    let resolved: TubeResolveResponse = alex
        .get_json("/api/hub/tube/resolve?url=https%3A%2F%2Fyoutu.be%2FdQw4w9WgXcQ%3Ft%3D42")
        .await;
    assert_eq!(resolved.target_path, "/youtube/watch?v=dQw4w9WgXcQ&t=42");
    let resolved: TubeResolveResponse = alex
        .get_json("/api/hub/tube/resolve?url=https%3A%2F%2Fwww.youtube.com%2F%40auroralabs")
        .await;
    assert_eq!(resolved.kind, "channel");
    assert_eq!(resolved.id, AURORA_CHANNEL);
    assert_eq!(
        resolved.target_path,
        format!("/youtube/channel/{AURORA_CHANNEL}")
    );

    // Signed images are cookie-free; tampered or missing signatures are rejected.
    let anon = http();
    let thumb = watch.related[0].thumbnail_url.clone();
    let resp = anon.get(srv.url(&thumb)).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK, "{thumb}");
    assert_eq!(
        resp.headers()[reqwest::header::CONTENT_TYPE],
        "image/svg+xml"
    );
    assert_eq!(
        resp.headers()[reqwest::header::CACHE_CONTROL],
        "public, max-age=604800, immutable"
    );
    assert_eq!(resp.headers()["x-content-type-options"], "nosniff");
    let (base, sig) = thumb.split_once("sig=").expect("signed url");
    let mut tampered_sig = sig.to_string();
    let first = if tampered_sig.starts_with('A') {
        "B"
    } else {
        "A"
    };
    tampered_sig.replace_range(0..1, first);
    let resp = anon
        .get(srv.url(&format!("{base}sig={tampered_sig}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    let unsigned = thumb.split('?').next().unwrap();
    let resp = anon.get(srv.url(unsigned)).send().await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    if let Some(avatar) = by_handle.channel.avatar_url.as_deref() {
        let resp = anon.get(srv.url(avatar)).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{avatar}");
    }

    // SPA deep links return the app shell.
    for path in [
        "/@john.doe",
        "/shorts/dQw4w9WgXcQ",
        "/youtube/watch?v=dQw4w9WgXcQ",
    ] {
        let resp = anon.get(srv.url(path)).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert!(resp.text().await.unwrap().contains("<title>McHub</title>"));
    }
}

// =============================================================================================
// Library, sync, parties, archive
// =============================================================================================

fn item_body(video_id: &str, title: &str) -> Value {
    json!({
        "video_id": video_id,
        "title": title,
        "channel_id": AURORA_CHANNEL,
        "channel_name": "Aurora Labs",
        "duration_secs": 45,
    })
}

#[tokio::test]
async fn tube_library_sync_parties_and_archive() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let sam = User::login(&srv, "sam", "demo").await;
    let mut alex_ws = connect_ws(&alex).await;

    // ---- subscriptions + groups + feed ------------------------------------------------------
    let sub: TubeSubscriptionItem = alex
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/subscriptions/{AURORA_CHANNEL}"),
            Some(json!({})),
            StatusCode::OK,
        )
        .await;
    assert_eq!(sub.channel_id, AURORA_CHANNEL);
    assert!(!sub.name.is_empty());
    let _: TubeSubscriptionItem = alex
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/subscriptions/{PIXEL_CHANNEL}"),
            None,
            StatusCode::OK,
        )
        .await;
    let subs: Vec<TubeSubscriptionItem> = alex.get_json("/api/hub/tube/subscriptions").await;
    assert_eq!(subs.len(), 2);
    let watch: TubeWatchResponse = alex.get_json("/api/hub/tube/watch/mcdAurora01").await;
    assert!(watch.subscribed);
    assert_eq!(
        alex.send(
            Method::PUT,
            "/api/hub/tube/subscriptions/not-a-channel",
            None
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    let group: TubeChannelGroup = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/groups",
            Some(json!({ "name": "Science", "channel_ids": [AURORA_CHANNEL] })),
            StatusCode::CREATED,
        )
        .await;
    let renamed: TubeChannelGroup = alex
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/groups/{}", group.id),
            Some(json!({ "name": "Space", "channel_ids": [AURORA_CHANNEL] })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(renamed.name, "Space");
    let groups: Vec<TubeChannelGroup> = alex.get_json("/api/hub/tube/groups").await;
    assert_eq!(groups.len(), 1);

    let feed: TubeFeedResponse = alex.get_json("/api/hub/tube/feed").await;
    assert_eq!(feed.health.source, "demo");
    assert!(!feed.items.is_empty());
    assert!(feed
        .items
        .iter()
        .all(|v| v.channel_id == AURORA_CHANNEL || v.channel_id == PIXEL_CHANNEL));
    let grouped: TubeFeedResponse = alex
        .get_json(&format!("/api/hub/tube/feed?group={}", group.id))
        .await;
    assert!(!grouped.items.is_empty());
    assert!(grouped.items.iter().all(|v| v.channel_id == AURORA_CHANNEL));
    let videos_only: TubeFeedResponse = alex.get_json("/api/hub/tube/feed?kinds=video").await;
    assert!(videos_only
        .items
        .iter()
        .all(|v| v.kind == TubeVideoKind::Video));

    let refreshed: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/feed/refresh",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(refreshed["refreshed"], 0);
    assert_eq!(
        alex.send(Method::POST, "/api/hub/tube/feed/refresh", None)
            .await
            .status(),
        StatusCode::TOO_MANY_REQUESTS
    );

    let removed: Value = alex
        .send_json(
            Method::DELETE,
            &format!("/api/hub/tube/groups/{}", group.id),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(removed["removed"], true);
    let removed: Value = alex
        .send_json(
            Method::DELETE,
            &format!("/api/hub/tube/subscriptions/{PIXEL_CHANNEL}"),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(removed["removed"], true);

    // ---- progress (sendBeacon text/plain) + history ------------------------------------------
    let beacon = json!({
        "video_id": AURORA_VIDEO,
        "position_secs": 30.0,
        "duration_secs": 45.0,
        "title": "Aurora",
        "channel_id": AURORA_CHANNEL,
        "channel_name": "Aurora Labs",
        "device_id": "dev-phone",
    });
    let resp = alex
        .request(Method::POST, "/api/hub/tube/progress")
        .header(reqwest::header::CONTENT_TYPE, "text/plain;charset=UTF-8")
        .body(beacon.to_string())
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.json::<Value>().await.unwrap()["recorded"], true);
    let ev = wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeProgressUpdated { .. })
    })
    .await;
    match ev {
        WsServerEvent::TubeProgressUpdated {
            video_id,
            position_secs,
            origin_device_id,
            ..
        } => {
            assert_eq!(video_id, AURORA_VIDEO);
            assert_eq!(position_secs, 30);
            assert_eq!(origin_device_id, "dev-phone");
        }
        other => panic!("unexpected event {other:?}"),
    }
    assert_eq!(
        alex.request(Method::POST, "/api/hub/tube/progress")
            .header(reqwest::header::CONTENT_TYPE, "text/plain")
            .body("not json")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let history: TubeHistoryResponse = alex.get_json("/api/hub/tube/history").await;
    assert_eq!(history.items.len(), 1);
    let item: &TubeWatchHistoryItem = &history.items[0];
    assert_eq!(item.video_id, AURORA_VIDEO);
    assert!(item.thumbnail_url.starts_with("/api/hub/tube/img/"));
    let watch: TubeWatchResponse = alex.get_json("/api/hub/tube/watch/mcdAurora01").await;
    assert_eq!(watch.resume_secs, Some(30.0));
    let found: TubeHistoryResponse = alex
        .get_json("/api/hub/tube/history?q=Aurora&limit=5")
        .await;
    assert_eq!(found.items.len(), 1);

    let paused: TubePrefsEnvelope = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/history/pause",
            Some(json!({ "paused": true })),
            StatusCode::OK,
        )
        .await;
    assert!(paused.prefs.history_paused);
    let resp: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/progress",
            Some(
                json!({ "video_id": "mcdPixelF01", "position_secs": 10.0, "duration_secs": 45.0 }),
            ),
            StatusCode::OK,
        )
        .await;
    assert_eq!(resp["recorded"], false);
    let _: TubePrefsEnvelope = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/history/pause",
            Some(json!({ "paused": false })),
            StatusCode::OK,
        )
        .await;
    let removed: Value = alex
        .send_json(
            Method::DELETE,
            "/api/hub/tube/history/mcdAurora01",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(removed["removed"], true);
    let cleared: Value = alex
        .send_json(
            Method::DELETE,
            "/api/hub/tube/history",
            None,
            StatusCode::OK,
        )
        .await;
    assert!(cleared["cleared"].is_u64());

    // ---- built-in playlists ------------------------------------------------------------------
    let toggled: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/playlists/builtin/watch_later/toggle",
            Some(item_body(AURORA_VIDEO, "Aurora")),
            StatusCode::OK,
        )
        .await;
    assert_eq!(toggled["added"], true);
    let toggled: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/playlists/builtin/liked/toggle",
            Some(item_body(AURORA_VIDEO, "Aurora")),
            StatusCode::OK,
        )
        .await;
    assert_eq!(toggled["added"], true);
    let watch: TubeWatchResponse = alex.get_json("/api/hub/tube/watch/mcdAurora01").await;
    assert!(watch.in_watch_later && watch.liked);
    let toggled: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/playlists/builtin/watch_later/toggle",
            Some(item_body(AURORA_VIDEO, "Aurora")),
            StatusCode::OK,
        )
        .await;
    assert_eq!(toggled["added"], false);
    assert_eq!(
        alex.send(
            Method::POST,
            "/api/hub/tube/playlists/builtin/bogus/toggle",
            Some(item_body(AURORA_VIDEO, "Aurora")),
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );

    // ---- custom playlist with reorder --------------------------------------------------------
    let created: TubePlaylistSummary = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/playlists",
            Some(json!({ "title": "Mix", "description": "demo" })),
            StatusCode::CREATED,
        )
        .await;
    for (vid, title) in [
        ("mcdAurora01", "One"),
        ("mcdAurora02", "Two"),
        ("mcdAurora03", "Three"),
    ] {
        let _: TubePlaylistSummary = alex
            .send_json(
                Method::POST,
                &format!("/api/hub/tube/playlists/{}/items", created.id),
                Some(item_body(vid, title)),
                StatusCode::OK,
            )
            .await;
    }
    let reordered: TubePlaylistDetail = alex
        .send_json(
            Method::POST,
            &format!("/api/hub/tube/playlists/{}/reorder", created.id),
            Some(json!({ "video_id": "mcdAurora03", "new_index": 0 })),
            StatusCode::OK,
        )
        .await;
    let order: Vec<&str> = reordered
        .items
        .iter()
        .map(|i| i.video_id.as_str())
        .collect();
    assert_eq!(order, ["mcdAurora03", "mcdAurora01", "mcdAurora02"]);
    let detail: TubePlaylistDetail = alex
        .get_json(&format!("/api/hub/tube/playlists/{}", created.id))
        .await;
    assert_eq!(detail.items[0].video_id, "mcdAurora03");
    assert!(detail.items[0]
        .thumbnail_url
        .starts_with("/api/hub/tube/img/"));
    let renamed: TubePlaylistSummary = alex
        .send_json(
            Method::PATCH,
            &format!("/api/hub/tube/playlists/{}", created.id),
            Some(json!({ "title": "Mix 2" })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(renamed.title, "Mix 2");
    let removed: Value = alex
        .send_json(
            Method::DELETE,
            &format!("/api/hub/tube/playlists/{}/items/mcdAurora01", created.id),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(removed["removed"], true);
    let watch: TubeWatchResponse = alex.get_json("/api/hub/tube/watch/mcdAurora02").await;
    assert!(watch.playlist_ids.contains(&created.id));
    let playlists: Vec<TubePlaylistSummary> = alex.get_json("/api/hub/tube/playlists").await;
    assert!(playlists.iter().any(|p| p.id == created.id));
    let removed: Value = alex
        .send_json(
            Method::DELETE,
            &format!("/api/hub/tube/playlists/{}", created.id),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(removed["removed"], true);

    // ---- saved remote playlists --------------------------------------------------------------
    let saved: TubeRemotePlaylistSummary = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/remote-playlists",
            Some(json!({ "playlist_id": "PLmcDemoAuroraBest01", "title": "Aurora best" })),
            StatusCode::OK,
        )
        .await;
    assert!(saved.saved);
    let remote: Vec<TubeRemotePlaylistSummary> =
        alex.get_json("/api/hub/tube/remote-playlists").await;
    assert_eq!(remote.len(), 1);
    let detail: TubeRemotePlaylistDetail = alex
        .get_json("/api/hub/tube/playlist/PLmcDemoAuroraBest01")
        .await;
    assert!(detail.playlist.saved);
    let removed: Value = alex
        .send_json(
            Method::DELETE,
            "/api/hub/tube/remote-playlists/PLmcDemoAuroraBest01",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(removed["removed"], true);

    // ---- prefs sync (SponsorBlock id is server-managed) --------------------------------------
    let mut env: TubePrefsEnvelope = alex.get_json("/api/hub/tube/prefs").await;
    assert!(env.prefs.sponsorblock.user_id.is_none());
    env.prefs.autoplay = false;
    env.prefs.sponsorblock.user_id = Some("spoofed-id".into());
    let updated: TubePrefsEnvelope = alex
        .send_json(
            Method::PUT,
            "/api/hub/tube/prefs",
            Some(serde_json::to_value(&env.prefs).unwrap()),
            StatusCode::OK,
        )
        .await;
    assert!(!updated.prefs.autoplay);
    assert!(updated.prefs.sponsorblock.user_id.is_none());
    assert!(updated.revision > env.revision);
    let ev = wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubePrefsSynced { revision, .. } if *revision == updated.revision)
    })
    .await;
    if let WsServerEvent::TubePrefsSynced { prefs_json, .. } = ev {
        assert!(!prefs_json.contains("spoofed-id"));
    }
    // Envelope bodies are accepted too.
    let enveloped: TubePrefsEnvelope = alex
        .send_json(
            Method::PUT,
            "/api/hub/tube/prefs",
            Some(json!({ "prefs": serde_json::to_value(&updated.prefs).unwrap(), "revision": updated.revision })),
            StatusCode::OK,
        )
        .await;
    assert!(!enveloped.prefs.autoplay);

    // ---- batched import + export -------------------------------------------------------------
    let batch1: TubeImportResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/import/subscriptions",
            Some(json!({
                "channels": [
                    { "channel_id": PIXEL_CHANNEL, "name": "Pixel Forge" },
                    { "channel_id": "not-a-channel" }
                ],
                "batch_index": 0,
                "total_batches": 2,
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(batch1.imported, 1);
    assert_eq!(batch1.skipped, 1);
    let ev = wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeImportProgress { .. })
    })
    .await;
    if let WsServerEvent::TubeImportProgress { kind, done, total } = ev {
        assert_eq!((kind.as_str(), done, total), ("subscriptions", 1, 2));
    }
    let batch2: TubeImportResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/import/subscriptions",
            Some(json!({
                "channels": [{ "channel_id": "UCmcDemoQuietKitchen0003", "name": "Quiet Kitchen" }],
                "batch_index": 1,
                "total_batches": 2,
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(batch2.imported, 1);
    let hist: TubeImportResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/import/history",
            Some(json!({
                "items": [{
                    "video_id": "mcdKitchn01",
                    "title": "Kitchen",
                    "channel_id": "UCmcDemoQuietKitchen0003",
                    "channel_name": "Quiet Kitchen",
                    "watched_at": "2026-01-02T03:04:05Z",
                }],
                "batch_index": 0,
                "total_batches": 1,
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(hist.imported, 1);

    let resp = alex.get("/api/hub/tube/export").await;
    assert_eq!(resp.status(), StatusCode::OK);
    assert!(resp.headers()[reqwest::header::CONTENT_DISPOSITION]
        .to_str()
        .unwrap()
        .starts_with("attachment"));
    let export: Value = resp.json().await.unwrap();
    assert_eq!(export["subscriptions"].as_array().unwrap().len(), 3);
    assert!(export["prefs"]["sponsorblock"]["user_id"].is_null());
    assert_eq!(export["history"].as_array().unwrap().len(), 1);

    // ---- SponsorBlock ------------------------------------------------------------------------
    let segments: Value = alex.get_json("/api/hub/tube/segments/mcdAurora01").await;
    assert!(segments["segments"].is_array());
    let vote: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/sponsorblock/vote",
            Some(json!({ "uuid": "abc123-legacy-uuid", "vote_type": 1 })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(vote["ok"], true);
    assert_eq!(
        alex.send(
            Method::POST,
            "/api/hub/tube/sponsorblock/vote",
            Some(json!({ "uuid": "abc123", "vote_type": 7 })),
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    let submit: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/sponsorblock/submit",
            Some(json!({
                "video_id": AURORA_VIDEO,
                "start_secs": 5.0,
                "end_secs": 12.0,
                "category": "sponsor",
                "video_duration": 45.0,
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(submit["ok"], true);

    // ---- watch party -------------------------------------------------------------------------
    let room: TubePartyRoomState = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/parties",
            Some(json!({ "video_id": AURORA_VIDEO, "video_title": "Aurora" })),
            StatusCode::CREATED,
        )
        .await;
    assert_eq!(room.host_user_id, "demo-alex");
    // Non-participants cannot enumerate private party codes via GET /parties.
    let sam_before_join: Vec<TubePartyRoomState> = sam.get_json("/api/hub/tube/parties").await;
    assert!(
        !sam_before_join.iter().any(|r| r.code == room.code),
        "non-member should not see alex's party code"
    );
    let joined: TubePartyRoomState = sam
        .send_json(
            Method::POST,
            &format!("/api/hub/tube/parties/{}/join", room.code),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(joined.participants.len(), 2);
    let ev = wait_for_ws_event(
        &mut alex_ws,
        |ev| matches!(ev, WsServerEvent::TubePartyUpdated { code, .. } if *code == room.code),
    )
    .await;
    assert!(matches!(ev, WsServerEvent::TubePartyUpdated { .. }));
    let paused: TubePartyRoomState = alex
        .send_json(
            Method::POST,
            &format!("/api/hub/tube/parties/{}/control", room.code),
            Some(json!({ "action": "pause", "position_secs": 12.5 })),
            StatusCode::OK,
        )
        .await;
    assert!(paused.is_paused);
    assert!(paused.revision > joined.revision);
    let denied = sam
        .send(
            Method::POST,
            &format!("/api/hub/tube/parties/{}/control", room.code),
            Some(json!({ "action": "play" })),
        )
        .await;
    assert!(denied.status().is_client_error(), "{}", denied.status());
    let fetched: TubePartyRoomState = sam
        .get_json(&format!(
            "/api/hub/tube/parties/{}",
            room.code.to_ascii_lowercase()
        ))
        .await;
    assert_eq!(fetched.code, room.code);
    let rooms: Vec<TubePartyRoomState> = sam.get_json("/api/hub/tube/parties").await;
    assert!(rooms.iter().any(|r| r.code == room.code));
    let left: Value = sam
        .send_json(
            Method::POST,
            &format!("/api/hub/tube/parties/{}/leave", room.code),
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(left["left"], true);
    assert_eq!(left["room"]["participants"].as_array().unwrap().len(), 1);
    assert_eq!(
        sam.get("/api/hub/tube/parties/ZZZZZZ").await.status(),
        StatusCode::NOT_FOUND
    );

    // ---- WS TubeProgress enforces history_paused & completion floor --------------------------
    let _: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/history/pause",
            Some(json!({ "paused": true })),
            StatusCode::OK,
        )
        .await;
    let ws_progress = serde_json::to_string(&mchub_models::WsClientEvent::TubeProgress {
        video_id: "mcdAurora02".into(),
        position_secs: 5,
        duration_secs: 25,
        title: Some("Paused short".into()),
        channel_id: Some(AURORA_CHANNEL.into()),
        channel_name: Some("Aurora".into()),
        device_id: "dev-test".into(),
    })
    .unwrap();
    alex_ws
        .send(WsMsg::Text(ws_progress.into()))
        .await
        .expect("send paused WS progress");
    // Unpause, then send a valid WS progress for a short clip: must NOT mark completed at 5s/25s.
    tokio::time::sleep(Duration::from_millis(120)).await;
    let hist_paused: TubeHistoryResponse = alex.get_json("/api/hub/tube/history").await;
    assert!(
        !hist_paused
            .items
            .iter()
            .any(|i| i.video_id == "mcdAurora02"),
        "WS TubeProgress must honor history_paused"
    );
    let _: Value = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/history/pause",
            Some(json!({ "paused": false })),
            StatusCode::OK,
        )
        .await;
    let ws_short = serde_json::to_string(&mchub_models::WsClientEvent::TubeProgress {
        video_id: "mcdAurora02".into(),
        position_secs: 5,
        duration_secs: 25,
        title: Some("Short clip".into()),
        channel_id: Some(AURORA_CHANNEL.into()),
        channel_name: Some("Aurora".into()),
        device_id: "dev-test".into(),
    })
    .unwrap();
    alex_ws
        .send(WsMsg::Text(ws_short.into()))
        .await
        .expect("send short WS progress");
    let ev = wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeProgressUpdated { video_id, .. } if video_id == "mcdAurora02")
    })
    .await;
    match ev {
        WsServerEvent::TubeProgressUpdated { completed, .. } => {
            assert!(!completed, "25s video at 5s must not be marked completed");
        }
        other => panic!("unexpected event {other:?}"),
    }

    // ---- archive job (admin-only + demo simulation) ------------------------------------------
    let denied = alex
        .send(
            Method::POST,
            "/api/hub/tube/archive",
            Some(json!({ "video_id": AURORA_VIDEO, "title": "Aurora" })),
        )
        .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);

    let admin = User::login(&srv, "admin", "admin").await;
    let job: TubeArchiveJob = admin
        .send_json(
            Method::POST,
            "/api/hub/tube/archive",
            Some(json!({ "video_id": AURORA_VIDEO, "title": "Aurora" })),
            StatusCode::ACCEPTED,
        )
        .await;
    assert_eq!(job.video_id, AURORA_VIDEO);
    let mut done = None;
    for _ in 0..50 {
        let current: TubeArchiveJob = admin
            .get_json(&format!("/api/hub/tube/archive/{}", job.id))
            .await;
        if matches!(
            current.status,
            TubeArchiveStatus::Completed | TubeArchiveStatus::Failed
        ) {
            done = Some(current);
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    let done = done.expect("archive job finished");
    assert_eq!(
        done.status,
        TubeArchiveStatus::Completed,
        "{:?}",
        done.detail
    );
    let jobs: Vec<TubeArchiveJob> = admin.get_json("/api/hub/tube/archive").await;
    assert!(jobs.iter().any(|j| j.id == job.id));
    assert_eq!(
        sam.get(&format!("/api/hub/tube/archive/{}", job.id))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}
