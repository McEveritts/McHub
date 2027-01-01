//! Integration tests for the native YouTube subsystem (`/api/hub/tube/*`) running against a
//! real `build_router(AppState::new(..))` in demo mode (deterministic fixtures, no network).

use std::{net::SocketAddr, time::Duration};

use axum::http::{header, HeaderValue};
use futures::{SinkExt, StreamExt};
use mchub_models::{
    LoginRequest, TubeArchiveJob, TubeArchiveStatus, TubeBrandingResponse, TubeChannelDetail,
    TubeChannelGroup, TubeCommentsResponse, TubeDeleteAllSubscriptionsResult, TubeFeedResponse,
    TubeForYouReason, TubeForYouResponse, TubeHistoryResponse, TubeImportKind, TubeImportResult,
    TubeImportReview, TubeImportReviewCommitResult, TubeImportReviewResponse,
    TubeImportReviewStatus, TubePartyRoomState, TubePlaylistDetail, TubePlaylistSummary,
    TubePopularResponse, TubePrefsEnvelope, TubeRemotePlaylistDetail, TubeRemotePlaylistSummary,
    TubeResolveResponse, TubeSearchResponse, TubeSubscriptionBulkResult, TubeSubscriptionItem,
    TubeSubscriptionRestoreResult, TubeSubscriptionSnapshot, TubeSuggestionsResponse,
    TubeTasteStage, TubeTasteStatus, TubeVideoKind, TubeVideoSummary, TubeWatchHistoryItem,
    TubeWatchResponse, WsServerEvent, TUBE_MAX_SUBSCRIPTIONS,
};
use mchub_server::tube::signals::ShownCard;
use mchub_server::tube::taste::{Event, EventKind, Taste, VideoFacts};
use mchub_server::{
    build_router,
    config::Config,
    db::{Db, LATEST_SCHEMA_VERSION},
    state::AppState,
};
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
    state: std::sync::Arc<AppState>,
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
        "/api/hub/tube/hls/not-a-token",
        "/api/hub/tube/hls/not-a-token/master.m3u8",
        "/api/hub/tube/hls/not-a-token/270/index.m3u8",
        "/api/hub/tube/hls/not-a-token/270/1.ts",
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
    for path in [
        "/api/hub/tube/s/not-a-token",
        "/api/hub/tube/s/not-a-token?r=0-999",
        "/api/hub/tube/hls/not-a-token",
        "/api/hub/tube/hls/not-a-token/master.m3u8",
        "/api/hub/tube/hls/not-a-token/270/index.m3u8",
        "/api/hub/tube/hls/not-a-token/270/1.ts",
    ] {
        assert_eq!(
            alex.get(path).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }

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
    // The demo never talks to YouTube, so it has no account either.
    assert_eq!(health["account"], Value::Null);
    let account = "/api/hub/admin/tube/account";
    let cookies = json!({ "cookies": "SAPISID=a; LOGIN_INFO=b" });
    let sent = admin.send(Method::PUT, account, Some(cookies.clone()));
    assert_eq!(sent.await.status(), StatusCode::CONFLICT);
    let removed = admin.send(Method::DELETE, account, None).await;
    assert_eq!(removed.status(), StatusCode::CONFLICT);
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
    let sent = sam.send(Method::PUT, account, Some(cookies)).await;
    assert_eq!(sent.status(), StatusCode::FORBIDDEN);
    let removed = sam.send(Method::DELETE, account, None).await;
    assert_eq!(removed.status(), StatusCode::FORBIDDEN);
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

#[tokio::test]
async fn community_titles_can_be_asked_for_after_the_list() {
    const BRANDING: &str = "/api/hub/tube/branding";
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let resp = http()
        .get(srv.url(&format!("{BRANDING}?ids={AURORA_VIDEO}")))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);

    let thumbnail = format!("https://i.ytimg.com/vi/{AURORA_VIDEO}/hq720.jpg");
    srv.state
        .tube
        .cache
        .upsert_branding(
            AURORA_VIDEO,
            Some("Filming the northern lights"),
            Some(&thumbnail),
            chrono::Utc::now().timestamp(),
        )
        .unwrap();
    let ask = format!("{BRANDING}?ids={AURORA_VIDEO},dQw4w9WgXcQ");
    let found: TubeBrandingResponse = alex.get_json(&ask).await;
    assert!(found.items.is_empty(), "off by default");

    let mut prefs = alex
        .get_json::<TubePrefsEnvelope>("/api/hub/tube/prefs")
        .await
        .prefs;
    prefs.dearrow.titles = true;
    prefs.dearrow.thumbnails = true;
    let _: Value = alex
        .send_json(
            Method::PUT,
            "/api/hub/tube/prefs",
            Some(json!(prefs)),
            StatusCode::OK,
        )
        .await;
    let found: TubeBrandingResponse = alex.get_json(&ask).await;
    assert_eq!(found.items.len(), 1, "only what is known");
    let branding = &found.items[0];
    assert_eq!(branding.video_id, AURORA_VIDEO);
    assert_eq!(
        branding.title.as_deref(),
        Some("Filming the northern lights")
    );
    assert!(!branding.filtered);
    let image = branding.thumbnail_url.as_deref().unwrap();
    assert!(image.starts_with("/api/hub/tube/img/"), "{image}");
    assert!(image.contains("sig="), "{image}");

    // The list left the video in because its original title passed; this one does not.
    prefs.filters.keywords = vec!["northern lights".into()];
    let _: Value = alex
        .send_json(
            Method::PUT,
            "/api/hub/tube/prefs",
            Some(json!(prefs)),
            StatusCode::OK,
        )
        .await;
    let found: TubeBrandingResponse = alex.get_json(&ask).await;
    assert!(found.items[0].filtered);

    let too_many = vec![AURORA_VIDEO; 65].join(",");
    for ids in ["", "not-an-id", &too_many] {
        let resp = alex.get(&format!("{BRANDING}?ids={ids}")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{ids}");
    }

    // Lookups go to somebody else's service. One person asking without end is stopped, the others
    // are not.
    let mut status = StatusCode::OK;
    for _ in 0..200 {
        status = alex.get(&ask).await.status();
        if status != StatusCode::OK {
            break;
        }
    }
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    let sam = User::login(&srv, "sam", "demo").await;
    assert_eq!(sam.get(&ask).await.status(), StatusCode::OK);
}

#[tokio::test]
async fn lists_are_sent_compressed_and_media_is_not() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    // Shows the response as it was sent.
    let raw = reqwest::Client::builder()
        .no_gzip()
        .no_brotli()
        .no_deflate()
        .no_zstd()
        .build()
        .unwrap();
    let get = async |path: &str| {
        raw.get(srv.url(path))
            .header(reqwest::header::COOKIE, &alex.cookie)
            .header(reqwest::header::ACCEPT_ENCODING, "gzip, br")
            .send()
            .await
            .unwrap()
    };
    let resp = get("/api/hub/tube/feed").await;
    let plain = alex.get("/api/hub/tube/feed").await;
    let plain = plain.bytes().await.unwrap();
    assert!(plain.len() > 1_024, "the list is large enough to compress");
    assert!(resp.headers().contains_key("content-encoding"));
    assert!(resp.bytes().await.unwrap().len() < plain.len());

    let watch: TubeWatchResponse = alex.get_json("/api/hub/tube/watch/mcdAurora01").await;
    for path in [&watch.progressive_url.unwrap(), &watch.video.thumbnail_url] {
        let resp = get(path).await;
        assert_eq!(resp.status(), StatusCode::OK, "{path}");
        assert!(!resp.headers().contains_key("content-encoding"), "{path}");
        assert!(resp.headers().contains_key("content-length"), "{path}");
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

// =============================================================================================
// Subscriptions Manager: snapshot, bulk actions, delete-all, restore, import backfill, WS sync
// =============================================================================================

#[tokio::test]
async fn tube_subscriptions_manager_snapshot_bulk_delete_all_restore_and_ws() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let sam = User::login(&srv, "sam", "demo").await;
    let mut alex_ws = connect_ws(&alex).await;

    const CUSTOM_HANDLE_ONLY: &str = "UCcustomHandleOnly000001";
    const CUSTOM_ID_ONLY: &str = "UCcustomIdOnly0000000002";
    const CUSTOM_NAMED: &str = "UCcustomNamedChannel0003";
    const UNSUBSCRIBED_CH: &str = "UCnotSubscribedChan00004";
    const IMPORT_BACKFILL_CH: &str = "UCimportBackfillChan0005";

    // Subscribe to three custom channels + one demo channel to test display_name fallback sorting
    // and single-proxied avatars.
    let sub_named: TubeSubscriptionItem = alex
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/subscriptions/{CUSTOM_NAMED}"),
            Some(json!({
                "name": "Beta Channel",
                "handle": "@betachan",
                "avatar_url": "https://yt3.ggpht.com/beta-avatar=s88",
                "verified": true,
            })),
            StatusCode::OK,
        )
        .await;
    assert!(
        sub_named
            .avatar_url
            .as_deref()
            .unwrap()
            .starts_with("/api/hub/tube/img/r/"),
        "API response should proxy remote avatar once: {:?}",
        sub_named.avatar_url
    );
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    let _: TubeSubscriptionItem = alex
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/subscriptions/{CUSTOM_HANDLE_ONLY}"),
            Some(json!({ "name": "   ", "handle": "@alpha_handle" })),
            StatusCode::OK,
        )
        .await;
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    let _: TubeSubscriptionItem = alex
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/subscriptions/{CUSTOM_ID_ONLY}"),
            Some(json!({})),
            StatusCode::OK,
        )
        .await;
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // Sam has their own subscription & group to verify strict cross-user isolation.
    let _: TubeSubscriptionItem = sam
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/subscriptions/{AURORA_CHANNEL}"),
            None,
            StatusCode::OK,
        )
        .await;
    let sam_group: TubeChannelGroup = sam
        .send_json(
            Method::POST,
            "/api/hub/tube/groups",
            Some(json!({ "name": "Sam Group", "channel_ids": [AURORA_CHANNEL] })),
            StatusCode::CREATED,
        )
        .await;

    // Alex creates a group and updates it -> WS event on both.
    let alex_group: TubeChannelGroup = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/groups",
            Some(json!({ "name": "Favorites", "channel_ids": [CUSTOM_NAMED] })),
            StatusCode::CREATED,
        )
        .await;
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    let _: TubeChannelGroup = alex
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/groups/{}", alex_group.id),
            Some(json!({ "name": "Top Picks", "channel_ids": [CUSTOM_NAMED] })),
            StatusCode::OK,
        )
        .await;
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // ---- Snapshot shape, limit, consistency, display_name fallback sorting -------------------
    let snap: TubeSubscriptionSnapshot =
        alex.get_json("/api/hub/tube/subscriptions/snapshot").await;
    assert_eq!(snap.total, 3);
    assert_eq!(snap.items.len(), 3);
    assert_eq!(snap.limit, TUBE_MAX_SUBSCRIPTIONS);
    assert!(!snap.enrichment_degraded);
    assert!(!snap.generated_at.is_empty());
    assert_eq!(snap.groups.len(), 1);
    assert_eq!(snap.groups[0].name, "Top Picks");
    assert_eq!(snap.groups[0].channel_ids, vec![CUSTOM_NAMED]);

    let ordered_ids: Vec<&str> = snap.items.iter().map(|i| i.channel_id.as_str()).collect();
    // display_name(): "@alpha_handle" ('@'=64) < "Beta Channel" ('b'=98) < "UCcustomIdOnly..." ('u'=117)
    assert_eq!(
        ordered_ids,
        vec![CUSTOM_HANDLE_ONLY, CUSTOM_NAMED, CUSTOM_ID_ONLY]
    );
    let named_item = snap
        .items
        .iter()
        .find(|i| i.channel_id == CUSTOM_NAMED)
        .unwrap();
    assert_eq!(named_item.group_ids, vec![alex_group.id.clone()]);
    assert!(named_item
        .avatar_url
        .as_deref()
        .unwrap()
        .starts_with("/api/hub/tube/img/r/"));

    // ---- Bulk validation & cross-user ownership checks ---------------------------------------
    assert_eq!(
        alex.send(
            Method::POST,
            "/api/hub/tube/subscriptions/bulk",
            Some(json!({ "action": { "type": "unsubscribe" }, "channel_ids": [] })),
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        alex.send(
            Method::POST,
            "/api/hub/tube/subscriptions/bulk",
            Some(json!({ "action": { "type": "unsubscribe" }, "channel_ids": ["bad-id"] })),
        )
        .await
        .status(),
        StatusCode::BAD_REQUEST
    );
    // Sam cannot modify Alex's group (404).
    assert_eq!(
        sam.send(
            Method::POST,
            "/api/hub/tube/subscriptions/bulk",
            Some(json!({
                "action": { "type": "add_to_group", "group_id": alex_group.id },
                "channel_ids": [AURORA_CHANNEL],
            })),
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        sam.send(
            Method::POST,
            "/api/hub/tube/subscriptions/bulk",
            Some(json!({
                "action": { "type": "remove_from_group", "group_id": alex_group.id },
                "channel_ids": [CUSTOM_NAMED],
            })),
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );

    // ---- Bulk add_to_group: ignores unsubscribed channels (counted in missing) ---------------
    let bulk_add: TubeSubscriptionBulkResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/subscriptions/bulk",
            Some(json!({
                "action": { "type": "add_to_group", "group_id": alex_group.id },
                "channel_ids": [CUSTOM_HANDLE_ONLY, UNSUBSCRIBED_CH],
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(bulk_add.affected, 1);
    assert_eq!(bulk_add.missing, 1);
    assert_eq!(bulk_add.total, 3);
    assert_eq!(
        bulk_add.groups[0].channel_ids,
        vec![CUSTOM_HANDLE_ONLY, CUSTOM_NAMED]
    );
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // ---- Bulk remove_from_group --------------------------------------------------------------
    let bulk_rm: TubeSubscriptionBulkResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/subscriptions/bulk",
            Some(json!({
                "action": { "type": "remove_from_group", "group_id": alex_group.id },
                "channel_ids": [CUSTOM_HANDLE_ONLY, CUSTOM_ID_ONLY],
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(bulk_rm.affected, 1);
    assert_eq!(bulk_rm.missing, 1);
    assert_eq!(bulk_rm.groups[0].channel_ids, vec![CUSTOM_NAMED]);
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // ---- Bulk unsubscribe captures group_ids before delete + round-trip restore --------------
    let bulk_unsub: TubeSubscriptionBulkResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/subscriptions/bulk",
            Some(json!({
                "action": { "type": "unsubscribe" },
                "channel_ids": [CUSTOM_NAMED, UNSUBSCRIBED_CH],
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(bulk_unsub.affected, 1);
    assert_eq!(bulk_unsub.missing, 1);
    assert_eq!(bulk_unsub.total, 2);
    assert_eq!(bulk_unsub.removed.len(), 1);
    assert_eq!(bulk_unsub.removed[0].channel_id, CUSTOM_NAMED);
    assert_eq!(bulk_unsub.removed[0].group_ids, vec![alex_group.id.clone()]);
    assert!(bulk_unsub.removed[0]
        .avatar_url
        .as_deref()
        .unwrap()
        .starts_with("/api/hub/tube/img/r/"));
    assert!(bulk_unsub.groups[0].channel_ids.is_empty());
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // Undo via POST /subscriptions/restore: preserves subscribed_at, metadata, avatar, group_ids,
    // and ignores foreign group_ids.
    let mut restore_item = bulk_unsub.removed[0].clone();
    restore_item.group_ids.push(sam_group.id.clone());
    let restored: TubeSubscriptionRestoreResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/subscriptions/restore",
            Some(json!({ "items": [restore_item] })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(restored.imported, 1);
    assert_eq!(restored.skipped, 0);
    assert_eq!(restored.total_count, 3);
    assert_eq!(restored.groups[0].channel_ids, vec![CUSTOM_NAMED]);
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    let snap_after_restore: TubeSubscriptionSnapshot =
        alex.get_json("/api/hub/tube/subscriptions/snapshot").await;
    let restored_named = snap_after_restore
        .items
        .iter()
        .find(|i| i.channel_id == CUSTOM_NAMED)
        .unwrap();
    assert_eq!(
        restored_named.subscribed_at,
        bulk_unsub.removed[0].subscribed_at
    );
    assert_eq!(restored_named.avatar_url, bulk_unsub.removed[0].avatar_url);
    assert_eq!(restored_named.group_ids, vec![alex_group.id.clone()]);
    assert!(restored_named.verified);
    assert!(
        srv.state
            .tube
            .cache
            .get_channel(CUSTOM_NAMED)
            .unwrap()
            .is_some(),
        "restore should ensure channel exists in tube-cache.sqlite"
    );

    // ---- DELETE /subscriptions (delete-all) guards & modes -----------------------------------
    // Missing confirm -> 400.
    assert_eq!(
        alex.send(Method::DELETE, "/api/hub/tube/subscriptions", None)
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
    // Stale confirm -> 409 with code `subscription_count_changed`.
    let stale_resp = alex
        .send(
            Method::DELETE,
            "/api/hub/tube/subscriptions?confirm=2",
            None,
        )
        .await;
    assert_eq!(stale_resp.status(), StatusCode::CONFLICT);
    assert_eq!(
        error_code(&stale_resp.text().await.unwrap()),
        "subscription_count_changed"
    );

    // Matching confirm with delete_groups=false keeps groups (emptied) & returns prior group_ids.
    let deleted_keep: TubeDeleteAllSubscriptionsResult = alex
        .send_json(
            Method::DELETE,
            "/api/hub/tube/subscriptions?confirm=3&delete_groups=false",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(deleted_keep.removed.len(), 3);
    assert_eq!(deleted_keep.groups_deleted, 0);
    assert_eq!(deleted_keep.groups.len(), 1);
    assert!(deleted_keep.groups[0].channel_ids.is_empty());
    assert_eq!(
        deleted_keep
            .removed
            .iter()
            .find(|i| i.channel_id == CUSTOM_NAMED)
            .unwrap()
            .group_ids,
        vec![alex_group.id.clone()]
    );
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // Sam's subscriptions and groups remain completely untouched.
    let sam_snap: TubeSubscriptionSnapshot =
        sam.get_json("/api/hub/tube/subscriptions/snapshot").await;
    assert_eq!(sam_snap.total, 1);
    assert_eq!(sam_snap.groups.len(), 1);
    assert_eq!(sam_snap.groups[0].channel_ids, vec![AURORA_CHANNEL]);

    // Restore all 3, then delete all WITH delete_groups=true.
    let restored_keep: TubeSubscriptionRestoreResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/subscriptions/restore",
            Some(json!({ "items": deleted_keep.removed })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(restored_keep.imported, 3);
    assert_eq!(restored_keep.groups[0].channel_ids, vec![CUSTOM_NAMED]);
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    let deleted_all: TubeDeleteAllSubscriptionsResult = alex
        .send_json(
            Method::DELETE,
            "/api/hub/tube/subscriptions?confirm=3&delete_groups=true",
            None,
            StatusCode::OK,
        )
        .await;
    assert_eq!(deleted_all.removed.len(), 3);
    assert_eq!(deleted_all.groups_deleted, 1);
    assert!(deleted_all.groups.is_empty());
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // Restoring after groups were deleted cleanly skips missing groups without error.
    let restored_after_wipe: TubeSubscriptionRestoreResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/subscriptions/restore",
            Some(json!({ "items": deleted_all.removed })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(restored_after_wipe.imported, 3);
    assert!(restored_after_wipe.groups.is_empty());
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // ---- Import backfill + cache registration + WS event on last batch -----------------------
    let first_import: TubeImportResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/import/subscriptions",
            Some(json!({
                "channels": [{ "channel_id": IMPORT_BACKFILL_CH }],
                "batch_index": 0,
                "total_batches": 1,
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(first_import.imported, 1);
    assert_eq!(first_import.skipped, 0);
    assert!(
        srv.state
            .tube
            .cache
            .get_channel(IMPORT_BACKFILL_CH)
            .unwrap()
            .is_some(),
        "import should register valid channels in tube-cache.sqlite"
    );
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    // Re-import backfills empty name & missing handle without double-counting `imported`.
    let reimport: TubeImportResult = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/import/subscriptions",
            Some(json!({
                "channels": [
                    {
                        "channel_id": IMPORT_BACKFILL_CH,
                        "name": "Backfilled Studio",
                        "handle": "@backfilledstudio",
                    },
                    {
                        "channel_id": CUSTOM_NAMED,
                        "name": "Ignored Overwrite",
                        "handle": "@ignored",
                    }
                ],
                "batch_index": 0,
                "total_batches": 1,
            })),
            StatusCode::OK,
        )
        .await;
    assert_eq!(reimport.imported, 0);
    assert_eq!(reimport.skipped, 2);
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    let final_snap: TubeSubscriptionSnapshot =
        alex.get_json("/api/hub/tube/subscriptions/snapshot").await;
    let backfilled = final_snap
        .items
        .iter()
        .find(|i| i.channel_id == IMPORT_BACKFILL_CH)
        .unwrap();
    assert_eq!(backfilled.name, "Backfilled Studio");
    assert_eq!(backfilled.handle.as_deref(), Some("@backfilledstudio"));
    let untouched = final_snap
        .items
        .iter()
        .find(|i| i.channel_id == CUSTOM_NAMED)
        .unwrap();
    assert_eq!(untouched.name, "Beta Channel");
    assert_eq!(untouched.handle.as_deref(), Some("@betachan"));

    // Single unsubscribe and group delete also emit TubeSubscriptionsChanged.
    let g_del: TubeChannelGroup = alex
        .send_json(
            Method::POST,
            "/api/hub/tube/groups",
            Some(json!({ "name": "Temp Group", "channel_ids": [IMPORT_BACKFILL_CH] })),
            StatusCode::CREATED,
        )
        .await;
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    let _: Value = alex
        .send_json(
            Method::DELETE,
            &format!("/api/hub/tube/subscriptions/{IMPORT_BACKFILL_CH}"),
            None,
            StatusCode::OK,
        )
        .await;
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;

    let _: Value = alex
        .send_json(
            Method::DELETE,
            &format!("/api/hub/tube/groups/{}", g_del.id),
            None,
            StatusCode::OK,
        )
        .await;
    wait_for_ws_event(&mut alex_ws, |ev| {
        matches!(ev, WsServerEvent::TubeSubscriptionsChanged)
    })
    .await;
}

// =============================================================================================
// Subscription import review
// =============================================================================================
//
// Only `tube_import_review_runs_with_the_background_classifier` runs the classifier; in the
// other tests every non-Topic channel stays unchecked.

const ALEX_ID: &str = "demo-alex";
const REVIEW: &str = "/api/hub/tube/import/review";
const REVIEW_STATUS: &str = "/api/hub/tube/import/review/status";
const REVIEW_SELECTION: &str = "/api/hub/tube/import/review/selection";
const REVIEW_COMMIT: &str = "/api/hub/tube/import/review/commit";

fn review_channel(n: usize) -> String {
    format!("UCimportReview{n:010}")
}

fn review_file(numbers: std::ops::Range<usize>) -> Value {
    let channels: Vec<Value> = numbers
        .map(|n| {
            let suffix = if n % 4 == 0 { " - Topic" } else { "" };
            json!({
                "channel_id": review_channel(n),
                "name": format!("Channel {n}{suffix}"),
                "handle": format!("review{n}"),
            })
        })
        .collect();
    json!({ "channels": channels })
}

async fn start_review(user: &User<'_>, numbers: std::ops::Range<usize>) -> TubeImportReview {
    user.send_json(
        Method::PUT,
        REVIEW,
        Some(review_file(numbers)),
        StatusCode::OK,
    )
    .await
}

async fn pending_review(user: &User<'_>) -> Option<TubeImportReview> {
    user.get_json::<TubeImportReviewResponse>(REVIEW)
        .await
        .review
}

async fn commit_review(
    user: &User<'_>,
    review_id: &str,
    channel_ids: &[String],
    expected: StatusCode,
) -> Value {
    user.send_json(
        Method::POST,
        REVIEW_COMMIT,
        Some(json!({ "review_id": review_id, "channel_ids": channel_ids })),
        expected,
    )
    .await
}

fn subscribed_ids(srv: &TestServer, user_id: &str) -> Vec<String> {
    srv.state
        .tube
        .account
        .list_subscribed_channel_ids(user_id)
        .expect("list subscriptions")
}

fn open_database(srv: &TestServer) -> rusqlite::Connection {
    rusqlite::Connection::open(srv._temp.path().join("data/mchub.sqlite")).expect("open sqlite")
}

fn review_rows_stored(srv: &TestServer, user_id: &str) -> (i64, i64) {
    let conn = open_database(srv);
    let count = |table: &str| -> i64 {
        conn.query_row(
            &format!("SELECT COUNT(*) FROM {table} WHERE user_id = ?1"),
            [user_id],
            |r| r.get(0),
        )
        .expect("count rows")
    };
    (
        count("tube_import_reviews"),
        count("tube_import_review_items"),
    )
}

#[tokio::test]
async fn tube_import_review_lifecycle_isolation_and_stale_ids() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let sam = User::login(&srv, "sam", "demo").await;
    let before = subscribed_ids(&srv, ALEX_ID).len();

    assert_eq!(pending_review(&alex).await, None);
    let idle: TubeImportReviewStatus = alex.get_json(REVIEW_STATUS).await;
    assert_eq!(idle, TubeImportReviewStatus::default());
    let missing = alex
        .send(
            Method::POST,
            REVIEW_COMMIT,
            Some(json!({ "review_id": "nope", "channel_ids": [review_channel(0)] })),
        )
        .await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        error_code(&missing.text().await.unwrap()),
        "import_review_missing"
    );
    let empty_file = alex
        .send(
            Method::PUT,
            REVIEW,
            Some(json!({ "channels": [{ "channel_id": "nope" }] })),
        )
        .await;
    assert_eq!(empty_file.status(), StatusCode::BAD_REQUEST);

    let mut ws = connect_ws(&alex).await;
    let first = start_review(&alex, 0..8).await;
    wait_for_ws_event(&mut ws, |ev| {
        matches!(ev, WsServerEvent::TubeImportReviewChanged)
    })
    .await;
    assert_eq!(first.items.len(), 8);
    assert_eq!(first.items[1].channel_id, review_channel(1));
    assert_eq!(first.items[1].handle.as_deref(), Some("@review1"));
    for (n, item) in first.items.iter().enumerate() {
        let topic = n % 4 == 0;
        assert_eq!(item.kind == TubeImportKind::Topic, topic, "item {n}");
        assert_eq!(item.selected, None);
        assert!(!(topic && item.is_selected(&first.defaults)));
    }
    assert_eq!((first.status.to_check, first.status.checked), (6, 0));
    assert_eq!(first.subscribed_total, before);
    assert_eq!(first.limit, TUBE_MAX_SUBSCRIPTIONS);

    // Another user sees and touches nothing of it.
    assert_eq!(pending_review(&sam).await, None);
    let _: Value = sam
        .send_json(Method::DELETE, REVIEW, None, StatusCode::OK)
        .await;
    start_review(&sam, 100..102).await;
    let denied = commit_review(
        &sam,
        &first.review_id,
        &[review_channel(1)],
        StatusCode::CONFLICT,
    )
    .await;
    assert_eq!(denied["code"], "import_review_replaced");
    assert_eq!(pending_review(&alex).await.expect("alex").items.len(), 8);

    // A new file replaces the old review; its id stops working.
    let second = start_review(&alex, 0..4).await;
    assert_ne!(second.review_id, first.review_id);
    let stale = alex
        .send(
            Method::POST,
            REVIEW_SELECTION,
            Some(json!({
                "review_id": first.review_id,
                "selection": { "type": "group", "kind": "topic", "selected": true },
            })),
        )
        .await;
    assert_eq!(stale.status(), StatusCode::CONFLICT);
    assert_eq!(
        error_code(&stale.text().await.unwrap()),
        "import_review_replaced"
    );

    for _ in 0..2 {
        let _: Value = alex
            .send_json(Method::DELETE, REVIEW, None, StatusCode::OK)
            .await;
    }
    assert_eq!(pending_review(&alex).await, None);
    assert_eq!(review_rows_stored(&srv, ALEX_ID), (0, 0));
}

#[tokio::test]
async fn tube_import_review_selection_and_partial_import() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let before = subscribed_ids(&srv, ALEX_ID).len();
    let review = start_review(&alex, 0..6).await;
    let select = |selection: Value| {
        let body = json!({ "review_id": review.review_id, "selection": selection });
        alex.send(Method::POST, REVIEW_SELECTION, Some(body))
    };

    let resp = select(json!({
        "type": "channels",
        "channel_ids": [review_channel(0), review_channel(1)],
        "selected": false,
    }))
    .await;
    assert_eq!(resp.status(), StatusCode::OK);
    let resp = select(json!({ "type": "group", "kind": "unavailable", "selected": true })).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let resp = select(json!({ "type": "group", "kind": "unchecked", "selected": true })).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let toggled = pending_review(&alex).await.expect("review");
    assert!(toggled.defaults.unchecked);
    assert_eq!(
        toggled.items[0].selected,
        Some(false),
        "Topic override kept"
    );
    assert_eq!(toggled.items[1].selected, None, "group override cleared");

    let foreign = commit_review(
        &alex,
        &review.review_id,
        &[review_channel(1), review_channel(99)],
        StatusCode::BAD_REQUEST,
    )
    .await;
    assert_eq!(foreign["code"], "bad_request");
    commit_review(&alex, &review.review_id, &[], StatusCode::BAD_REQUEST).await;
    assert_eq!(subscribed_ids(&srv, ALEX_ID).len(), before);

    let partial: TubeImportReviewCommitResult = serde_json::from_value(
        commit_review(
            &alex,
            &review.review_id,
            &[review_channel(1), review_channel(2), review_channel(1)],
            StatusCode::OK,
        )
        .await,
    )
    .expect("commit result");
    assert_eq!(partial.imported, 2);
    assert_eq!(partial.subscribed_total, before + 2);
    assert!(!partial.finished);
    assert_eq!(partial.still_checking, 2);
    assert!(srv
        .state
        .tube
        .cache
        .get_channel(&review_channel(1))
        .expect("cache read")
        .is_some());

    let open = pending_review(&alex).await.expect("review stays open");
    assert_eq!(open.items.len(), 4);
    assert_eq!(open.already_subscribed, 2);
    assert_eq!((open.status.to_check, open.status.checked), (4, 2));
    let status: TubeImportReviewStatus = alex.get_json(REVIEW_STATUS).await;
    assert_eq!(status, open.status);

    // Already-subscribed channels are skipped; importing the last lookups closes the review.
    let done: TubeImportReviewCommitResult = serde_json::from_value(
        commit_review(
            &alex,
            &review.review_id,
            &[review_channel(1), review_channel(3), review_channel(5)],
            StatusCode::OK,
        )
        .await,
    )
    .expect("commit result");
    assert_eq!(done.imported, 2);
    assert!(done.finished);
    assert_eq!(done.still_checking, 0);
    assert_eq!(pending_review(&alex).await, None);
    assert_eq!(review_rows_stored(&srv, ALEX_ID), (0, 0));
}

#[tokio::test]
async fn tube_import_review_runs_with_the_background_classifier() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let worker = tokio::spawn(mchub_server::tube::classify::run_import_classifier(
        std::sync::Arc::clone(&srv.state),
        shutdown_rx,
    ));
    let mut ws = connect_ws(&alex).await;

    // The worker is already idle, so finishing in time also proves that a new review wakes it.
    // It can also answer for some channels before this reply is built, so `checked` may not be 0.
    let review = start_review(&alex, 0..40).await;
    assert_eq!(review.status.to_check, 30);
    let classified = loop {
        wait_for_ws_event(&mut ws, |ev| {
            matches!(ev, WsServerEvent::TubeImportReviewChanged)
        })
        .await;
        let review = pending_review(&alex).await.expect("review");
        if review.status.checked == review.status.to_check {
            break review;
        }
    };
    assert!(!classified.status.check_paused);
    let of_kind = |kind: TubeImportKind| -> Vec<String> {
        classified
            .items
            .iter()
            .filter(|i| i.kind == kind)
            .map(|i| i.channel_id.clone())
            .collect()
    };
    assert_eq!(of_kind(TubeImportKind::Topic).len(), 10);
    assert!(of_kind(TubeImportKind::Unchecked).is_empty());
    let artists = of_kind(TubeImportKind::Artist);
    let others = of_kind(TubeImportKind::Other);
    assert!(!artists.is_empty() && !others.is_empty());
    let ticked: Vec<String> = classified
        .items
        .iter()
        .filter(|i| i.is_selected(&classified.defaults))
        .map(|i| i.channel_id.clone())
        .collect();
    assert_eq!(ticked, others, "only ordinary channels start ticked");

    // Ticking the artists as a group clears the override made inside it.
    for selection in [
        json!({ "type": "channels", "channel_ids": [artists[0]], "selected": false }),
        json!({ "type": "group", "kind": "artist", "selected": true }),
    ] {
        let body = json!({ "review_id": review.review_id, "selection": selection });
        let resp = alex.send(Method::POST, REVIEW_SELECTION, Some(body)).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }
    let toggled = pending_review(&alex).await.expect("review");
    assert!(toggled
        .items
        .iter()
        .filter(|i| i.kind == TubeImportKind::Artist)
        .all(|i| i.is_selected(&toggled.defaults)));

    // Nothing is left to look up, so importing closes the review.
    let done: TubeImportReviewCommitResult = serde_json::from_value(
        commit_review(&alex, &review.review_id, &others, StatusCode::OK).await,
    )
    .expect("commit result");
    assert_eq!(done.imported, others.len());
    assert!(done.finished);
    let subscribed = subscribed_ids(&srv, ALEX_ID);
    assert!(others.iter().all(|id| subscribed.contains(id)));
    assert!(!artists.iter().any(|id| subscribed.contains(id)));

    // The answers are remembered: the same file again needs no lookups.
    let again = start_review(&alex, 0..40).await;
    assert_eq!(again.already_subscribed, others.len());
    assert_eq!(again.status.checked, again.status.to_check);

    shutdown_tx.send(true).expect("signal shutdown");
    tokio::time::timeout(Duration::from_secs(5), worker)
        .await
        .expect("worker stops promptly")
        .expect("worker does not panic");
}

#[tokio::test]
async fn tube_import_review_large_file_limit_and_account_deletion() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;

    // Leave room for exactly two more subscriptions.
    let current = subscribed_ids(&srv, ALEX_ID).len();
    let filler: Vec<usize> = (0..TUBE_MAX_SUBSCRIPTIONS - current - 2).collect();
    for chunk in filler.chunks(1_000) {
        let channels: Vec<Value> = chunk
            .iter()
            .map(|n| json!({ "channel_id": review_channel(50_000 + n) }))
            .collect();
        let req = serde_json::from_value(
            json!({ "channels": channels, "batch_index": 0, "total_batches": 1 }),
        )
        .expect("import request");
        srv.state
            .tube
            .account
            .import_subscriptions_batch(ALEX_ID, &req)
            .expect("fill subscriptions");
    }

    let too_many = alex
        .send(Method::PUT, REVIEW, Some(review_file(0..10_001)))
        .await;
    assert_eq!(too_many.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let review = start_review(&alex, 0..10_000).await;
    assert_eq!(review.items.len(), 10_000);

    let wanted: Vec<String> = (1..4).map(review_channel).collect();
    let refused = commit_review(&alex, &review.review_id, &wanted, StatusCode::CONFLICT).await;
    assert_eq!(refused["code"], "subscription_limit");
    assert!(refused["error"].as_str().unwrap().contains("left: 2"));
    assert_eq!(
        subscribed_ids(&srv, ALEX_ID).len(),
        TUBE_MAX_SUBSCRIPTIONS - 2,
        "nothing is imported when the selection does not fit"
    );

    assert_eq!(review_rows_stored(&srv, ALEX_ID), (1, 10_000));
    srv.state
        .db
        .delete_user_mchub_data(ALEX_ID)
        .expect("delete user");
    assert_eq!(review_rows_stored(&srv, ALEX_ID), (0, 0));
}

#[test]
fn tube_import_review_tables_upgrade_a_v15_database() {
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("mchub.sqlite");
    {
        let db = Db::open(&db_path).expect("init db");
        db.upsert_user("u1", "alice", "Alice", false, None)
            .expect("user");
        rusqlite::Connection::open(&db_path)
            .expect("open sqlite")
            .execute_batch(
                "INSERT INTO tube_subscriptions (user_id, channel_id, created_at)
                 VALUES ('u1', 'UCimportReview0000000001', '2026-01-01T00:00:00.000Z');
                 DROP TABLE tube_import_review_items;
                 DROP TABLE tube_import_reviews;
                 UPDATE schema_meta SET schema_version = 15, min_reader_version = 10 WHERE id = 1;
                 PRAGMA user_version = 15;",
            )
            .expect("simulate v15 database");
    }

    let upgraded = Db::open(&db_path).expect("upgrade v15 -> latest");
    assert_eq!(
        upgraded.schema_version().expect("version"),
        LATEST_SCHEMA_VERSION
    );
    assert_eq!(
        upgraded.schema_min_reader_version().expect("min reader"),
        10
    );
    let conn = rusqlite::Connection::open(&db_path).expect("open sqlite");
    let kept: i64 = conn
        .query_row("SELECT COUNT(*) FROM tube_subscriptions", [], |r| r.get(0))
        .expect("count");
    assert_eq!(kept, 1);
    conn.execute_batch("SELECT * FROM tube_import_reviews, tube_import_review_items")
        .expect("new tables exist");
    let backed_up = std::fs::read_dir(temp.path().join("backups"))
        .expect("backups dir")
        .filter_map(Result::ok)
        .any(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("pre-migration-v15-to-v")
        });
    assert!(backed_up, "expected a pre-migration backup");
}

// =============================================================================================
// "For you"
// =============================================================================================

const FOR_YOU: &str = "/api/hub/tube/for-you";
const SIGNALS: &str = "/api/hub/tube/for-you/signals";
const TASTE: &str = "/api/hub/tube/for-you/taste";

/// Opens a video, waits until that is noted (it happens in the background) and finishes it.
async fn finish_video(user: &User<'_>, video_id: &str, channel_id: &str, title: &str) {
    let _: Value = user
        .get_json(&format!("/api/hub/tube/watch/{video_id}"))
        .await;
    let opened = || -> bool {
        open_database(user.srv)
            .query_row(
                "SELECT COUNT(*) FROM tube_signals WHERE video_id = ?1 AND opened_at IS NOT NULL",
                [video_id],
                |r| r.get(0),
            )
            .expect("opened")
    };
    for _ in 0..100 {
        if opened() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    report_finished(user, video_id, channel_id, title).await;
}

async fn report_finished(user: &User<'_>, video_id: &str, channel_id: &str, title: &str) {
    let _: Value = user
        .send_json(
            Method::POST,
            "/api/hub/tube/progress",
            Some(json!({
                "video_id": video_id, "position_secs": 590.0, "duration_secs": 600.0,
                "title": title, "channel_id": channel_id, "channel_name": "Channel",
            })),
            StatusCode::OK,
        )
        .await;
}

async fn signal(user: &User<'_>, video_id: &str, kind: &str) {
    let reply: Value = user
        .send_json(
            Method::POST,
            SIGNALS,
            Some(json!({ "signals": [{ "video_id": video_id, "kind": kind }] })),
            StatusCode::OK,
        )
        .await;
    // The same whatever happened: a count would reveal what the shared cache knows.
    assert_eq!(reply, json!({ "ok": true }));
}

/// Rows learned from for one person, read straight from the database.
fn signals_stored(srv: &TestServer, user_id: &str) -> i64 {
    open_database(srv)
        .query_row(
            "SELECT COUNT(*) FROM tube_signals WHERE user_id = ?1",
            [user_id],
            |r| r.get(0),
        )
        .expect("count")
}

fn ids(page: &TubeForYouResponse) -> Vec<&str> {
    page.items
        .iter()
        .map(|i| i.video.video_id.as_str())
        .collect()
}

async fn drop_subscriptions(user: &User<'_>) {
    let all: TubeSubscriptionSnapshot = user.get_json("/api/hub/tube/subscriptions/snapshot").await;
    let path = format!("/api/hub/tube/subscriptions?confirm={}", all.total);
    let resp = user.send(Method::DELETE, &path, None).await;
    assert!(resp.status().is_success(), "{}", resp.status());
}

#[tokio::test]
async fn for_you_learns_explains_and_forgets_per_person() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let sam = User::login(&srv, "sam", "demo").await;
    drop_subscriptions(&alex).await;
    drop_subscriptions(&sam).await;

    let empty: TubeForYouResponse = alex.get_json(FOR_YOU).await;
    assert!(empty.items.is_empty(), "nothing to go on yet");
    assert_eq!(empty.stage, TubeTasteStage::Starting);

    finish_video(
        &alex,
        AURORA_VIDEO,
        AURORA_CHANNEL,
        "How Auroras Actually Work",
    )
    .await;
    // No refresh needed: an empty page is never kept.
    let page: TubeForYouResponse = alex.get_json(FOR_YOU).await;
    assert!(!page.items.is_empty());
    assert!(!ids(&page).contains(&AURORA_VIDEO), "already watched");
    assert!(page.items.iter().any(|i| i.reason
        == TubeForYouReason::SimilarTo {
            title: "How Auroras Actually Work (Filmed in 4K)".into()
        }));
    assert!(page
        .items
        .iter()
        .all(|i| i.video.kind != TubeVideoKind::Upcoming && !i.video.is_members_only));

    // What one person watches never reaches another person's page.
    let other: TubeForYouResponse = sam.get_json(&format!("{FOR_YOU}?refresh=1")).await;
    assert!(other.items.is_empty());
    let status: TubeTasteStatus = alex.get_json(TASTE).await;
    assert_eq!((status.examples, status.up_next), (1, false));
    let status: TubeTasteStatus = sam.get_json(TASTE).await;
    assert_eq!(status.examples, 0);

    // "Not interested" hides the video here and next to other videos, until undone.
    let gone = page.items[0].video.video_id.clone();
    signal(&alex, &gone, "not_interested").await;
    let after: TubeForYouResponse = alex.get_json(FOR_YOU).await;
    assert!(!ids(&after).contains(&gone.as_str()));
    let watch_path = format!("/api/hub/tube/watch/{AURORA_VIDEO}");
    let related = |w: &TubeWatchResponse| w.related.iter().any(|v| v.video_id == gone);
    assert!(!related(&alex.get_json(&watch_path).await));
    assert!(related(&sam.get_json(&watch_path).await), "only for alex");
    signal(&alex, &gone, "undo_not_interested").await;
    assert!(related(&alex.get_json(&watch_path).await));

    // Reset forgets the taste and leaves the history alone.
    let status: TubeTasteStatus = alex
        .send_json(Method::DELETE, TASTE, None, StatusCode::OK)
        .await;
    assert_eq!(status.examples, 0);
    let page: TubeForYouResponse = alex.get_json(FOR_YOU).await;
    assert!(page.items.is_empty());
    let history: TubeHistoryResponse = alex.get_json("/api/hub/tube/history").await;
    assert_eq!(history.items.len(), 1);
}

#[tokio::test]
async fn for_you_never_shows_what_others_brought_into_the_cache() {
    let srv = spawn_demo_server().await;
    let sam = User::login(&srv, "sam", "demo").await;
    drop_subscriptions(&sam).await;
    let _: Value = sam
        .send_json(
            Method::PUT,
            &format!("/api/hub/tube/subscriptions/{AURORA_CHANNEL}"),
            Some(json!({ "channel_name": "Aurora Labs" })),
            StatusCode::OK,
        )
        .await;
    // Every demo video is in the shared cache, Aurora's included, as if someone else had
    // opened them. Sam follows the channel, but only its feed counts, and that is empty here.
    let page: TubeForYouResponse = sam.get_json(FOR_YOU).await;
    assert_eq!(ids(&page), Vec::<&str>::new());

    // Claiming to have watched something must not reveal that someone else opened it, which is
    // what its related list turning up here would do.
    report_finished(&sam, AURORA_VIDEO, AURORA_CHANNEL, "Auroras").await;
    let page: TubeForYouResponse = sam.get_json(&format!("{FOR_YOU}?refresh=1")).await;
    assert_eq!(ids(&page), Vec::<&str>::new());

    finish_video(&sam, AURORA_VIDEO, AURORA_CHANNEL, "Auroras").await;
    let page: TubeForYouResponse = sam.get_json(FOR_YOU).await;
    assert!(!page.items.is_empty());
    assert!(
        page.items.iter().all(|i| i.video.published_at.is_none()),
        "exact dates can tell when someone opened a video"
    );
}

#[tokio::test]
async fn autoplay_follows_a_proven_taste_without_holding_up_the_watch_page() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let watch_path = format!("/api/hub/tube/watch/{AURORA_VIDEO}");
    let first: TubeWatchResponse = alex.get_json(&watch_path).await;
    assert_eq!(first.up_next_id, None, "nothing learned yet");
    let playable: Vec<&TubeVideoSummary> = first
        .related
        .iter()
        .filter(|v| v.kind != TubeVideoKind::Upcoming)
        .collect();
    let dull = playable[0].channel_id.clone();
    let liked = playable
        .iter()
        .find(|v| v.channel_id != dull)
        .expect("a second channel")
        .channel_id
        .clone();

    // Sixty evenings: they pass over YouTube's first suggestion and finish the second.
    let now = chrono::Utc::now().timestamp();
    let earlier = |channel: &str, enjoyed: f64| Event {
        facts: VideoFacts {
            video_id: format!("earlier {channel}"),
            channel_id: channel.to_string(),
            ..VideoFacts::default()
        },
        chosen_at: now,
        at: now,
        enjoyed,
        weight: 5.0,
        kind: EventKind::Watched,
        offered: false,
    };
    // What McHub thought of the two channels while showing them.
    let taste = Taste::learn(
        vec![earlier(&dull, 0.0), earlier(&liked, 1.0)],
        &[],
        &Default::default(),
        &Default::default(),
        now,
    );
    let account = &srv.state.tube.account;
    for day in 0..60_i64 {
        let start = now - (61 - day) * 86_400;
        let video = |kind: &str, channel: &str| VideoFacts {
            video_id: format!("{kind}{day:010}"),
            channel_id: channel.to_string(),
            title: "Untitled".into(),
            ..VideoFacts::default()
        };
        let source = video("s", PIXEL_CHANNEL);
        let cards = [video("d", &dull), video("l", &liked)];
        let shown: Vec<ShownCard> = cards
            .iter()
            .enumerate()
            .map(|(place, facts)| ShownCard {
                facts: facts.clone(),
                beside: source.video_id.clone(),
                prediction: taste.predict(facts, Some(place)),
            })
            .collect();
        account
            .note_opened(ALEX_ID, &source, true, start, || true)
            .expect("opened");
        account
            .note_shown(ALEX_ID, &shown, taste.learned_at(), start + 10, || true)
            .expect("shown");
        account
            .note_opened(ALEX_ID, &cards[1], true, start + 610, || true)
            .expect("picked");
    }
    // Playback reports carry the server's own clock, so finish them all here.
    open_database(&srv)
        .execute_batch(
            "UPDATE tube_signals SET best_fraction = 1.0, best_secs = 600,
                 watched_at = opened_at + 600 WHERE opened_at IS NOT NULL;
             UPDATE tube_offers SET enjoyed = 1.0 WHERE picked_at IS NOT NULL;",
        )
        .expect("finished");
    srv.state.tube.for_you.forget(ALEX_ID);

    // The answer never waits for the learning it starts, so the pick comes with a later one.
    let mut pick = None;
    for _ in 0..100 {
        let watch: TubeWatchResponse = alex.get_json(&watch_path).await;
        pick = watch.up_next_id.map(|id| {
            let chosen = watch.related.iter().find(|v| v.video_id == id);
            chosen.expect("from the list").channel_id.clone()
        });
        if pick.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    assert_eq!(pick.as_deref(), Some(liked.as_str()));

    // Learning off: YouTube's order, at once.
    let mut prefs: Value = alex.get_json("/api/hub/tube/prefs").await;
    let mut prefs = prefs["prefs"].take();
    prefs["personalize"] = json!(false);
    let _: Value = alex
        .send_json(
            Method::PUT,
            "/api/hub/tube/prefs",
            Some(prefs),
            StatusCode::OK,
        )
        .await;
    let watch: TubeWatchResponse = alex.get_json(&watch_path).await;
    assert_eq!(watch.up_next_id, None);
}

#[tokio::test]
async fn suggestions_are_judged_by_what_was_predicted_when_they_were_shown() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let watch: TubeWatchResponse = alex
        .get_json(&format!("/api/hub/tube/watch/{AURORA_VIDEO}"))
        .await;
    // What was opened is noted in the background.
    for _ in 0..100 {
        if signals_stored(&srv, ALEX_ID) > 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let cards: Vec<&TubeVideoSummary> = watch
        .related
        .iter()
        .filter(|v| v.kind == TubeVideoKind::Video)
        .take(3)
        .collect();
    let shown: Vec<Value> = cards
        .iter()
        .enumerate()
        .map(|(place, v)| {
            json!({ "video_id": v.video_id, "kind": "shown",
                    "beside": AURORA_VIDEO, "place": place })
        })
        .collect();
    let _: Value = alex
        .send_json(
            Method::POST,
            SIGNALS,
            Some(json!({ "signals": shown })),
            StatusCode::OK,
        )
        .await;
    // (video, prediction, picked, enjoyed)
    type Offer = (String, String, bool, Option<f64>);
    let offers = || -> Vec<Offer> {
        let conn = open_database(&srv);
        let mut stmt = conn
            .prepare(
                "SELECT video_id, prediction, picked_at IS NOT NULL, enjoyed FROM tube_offers
                 WHERE user_id = ?1 AND beside = ?2",
            )
            .expect("prepare");
        let rows = stmt.query_map([ALEX_ID, AURORA_VIDEO], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        });
        rows.expect("query")
            .collect::<Result<_, _>>()
            .expect("rows")
    };
    let before = offers();
    assert_eq!(before.len(), 3);
    assert!(before.iter().all(|o| !o.1.is_empty() && !o.2));
    let of = |offers: &[Offer], id: &str| offers.iter().find(|o| o.0 == id).cloned();

    // They pick the second; later the third starts by itself.
    let (picked, played) = (&cards[1].video_id, &cards[2].video_id);
    let _: Value = alex
        .get_json(&format!("/api/hub/tube/watch/{picked}"))
        .await;
    let _: Value = alex
        .get_json(&format!("/api/hub/tube/watch/{played}?auto=1"))
        .await;
    for _ in 0..100 {
        let now = offers();
        if now.len() == 2 && now.iter().any(|o| o.2) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    report_finished(&alex, picked, &cards[1].channel_id, "Picked").await;
    let after = offers();
    assert_eq!(after.len(), 2);
    assert_eq!(of(&after, played), None, "neither picked nor passed over");
    assert_eq!(
        of(&after, &cards[0].video_id),
        of(&before, &cards[0].video_id)
    );
    let was = of(&before, picked).expect("shown").1;
    assert_eq!(
        of(&after, picked),
        Some((picked.clone(), was, true, Some(1.0)))
    );
}

#[tokio::test]
async fn a_rejection_does_not_reach_the_predictions_for_what_was_on_screen_with_it() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    let sam = User::login(&srv, "sam", "demo").await;
    let shown = [
        json!({ "video_id": "mcdPixelF01", "kind": "shown" }),
        json!({ "video_id": "mcdKitchn01", "kind": "shown" }),
    ];
    let rejection = json!({ "video_id": "mcdPixelF01", "kind": "not_interested" });
    for (user, signals) in [
        (&sam, shown.to_vec()),
        // Listed first on purpose: the order in the request does not matter.
        (&alex, [&[rejection], &shown[..]].concat()),
    ] {
        let _: Value = user
            .send_json(
                Method::POST,
                SIGNALS,
                Some(json!({ "signals": signals })),
                StatusCode::OK,
            )
            .await;
    }
    let conn = open_database(&srv);
    let distinct: i64 = conn
        .query_row(
            "SELECT COUNT(DISTINCT prediction) FROM tube_offers WHERE video_id = 'mcdPixelF01'",
            [],
            |r| r.get(0),
        )
        .expect("count");
    let rows: i64 = conn
        .query_row("SELECT COUNT(*) FROM tube_offers", [], |r| r.get(0))
        .expect("count");
    assert_eq!(
        (rows, distinct),
        (4, 1),
        "same as for someone with no opinion"
    );
}

#[tokio::test]
async fn for_you_pages_without_repeats_and_validates_input() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    finish_video(&alex, AURORA_VIDEO, AURORA_CHANNEL, "Auroras").await;

    let first: TubeForYouResponse = alex.get_json(FOR_YOU).await;
    let again: TubeForYouResponse = alex.get_json(FOR_YOU).await;
    assert_eq!(ids(&first), ids(&again), "stable between visits");
    let mut seen: Vec<String> = ids(&first).iter().map(|s| s.to_string()).collect();
    let mut cursor = first.next_cursor.clone();
    while let Some(next) = cursor {
        let page: TubeForYouResponse = alex.get_json(&format!("{FOR_YOU}?cursor={next}")).await;
        seen.extend(ids(&page).iter().map(|s| s.to_string()));
        cursor = page.next_cursor;
    }
    let unique: std::collections::HashSet<&String> = seen.iter().collect();
    assert_eq!(unique.len(), seen.len());

    for bad in ["nonsense", "1", "1.x", "-1.0"] {
        let resp = alex.get(&format!("{FOR_YOU}?cursor={bad}")).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "{bad}");
    }
    // A cursor from before a restart keeps working.
    let resp = alex.get(&format!("{FOR_YOU}?cursor=987654.24")).await;
    assert_eq!(resp.status(), StatusCode::OK);

    let too_many: Vec<Value> = (0..101)
        .map(|_| json!({ "video_id": AURORA_VIDEO, "kind": "shown" }))
        .collect();
    for body in [
        json!({ "signals": too_many }),
        json!({ "signals": [{ "video_id": "../etc", "kind": "shown" }] }),
        json!({ "signals": [{ "video_id": AURORA_VIDEO, "kind": "other" }] }),
        json!({ "signals": [{ "video_id": AURORA_VIDEO, "kind": "shown", "beside": "../etc" }] }),
        json!({}),
    ] {
        let resp = alex.send(Method::POST, SIGNALS, Some(body)).await;
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
    // Unknown videos are ignored rather than stored on the client's word.
    let before = signals_stored(&srv, ALEX_ID);
    signal(&alex, "neverListed", "shown").await;
    assert_eq!(signals_stored(&srv, ALEX_ID), before);
    signal(&alex, "mcdPixelF01", "shown").await;
    assert_eq!(signals_stored(&srv, ALEX_ID), before + 1);

    for (method, path) in [
        (Method::GET, FOR_YOU),
        (Method::GET, "/api/hub/tube/for-you/popular"),
        (Method::POST, SIGNALS),
        (Method::GET, TASTE),
        (Method::DELETE, TASTE),
    ] {
        let resp = http()
            .request(method, srv.url(path))
            .header(reqwest::header::ORIGIN, &srv.origin)
            .send()
            .await
            .expect("anonymous request");
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "{path}");
    }
}

#[tokio::test]
async fn for_you_can_be_switched_off_and_old_clients_cannot_switch_it_on() {
    let srv = spawn_demo_server().await;
    let alex = User::login(&srv, "alex", "demo").await;
    finish_video(&alex, AURORA_VIDEO, AURORA_CHANNEL, "Auroras").await;

    let env: TubePrefsEnvelope = alex.get_json("/api/hub/tube/prefs").await;
    assert!(env.prefs.personalize, "on by default");
    let mut prefs = serde_json::to_value(&env.prefs).expect("prefs json");
    prefs["personalize"] = json!(false);
    let put = |body: Value| {
        alex.send_json::<TubePrefsEnvelope>(
            Method::PUT,
            "/api/hub/tube/prefs",
            Some(body),
            StatusCode::OK,
        )
    };
    assert!(!put(prefs.clone()).await.prefs.personalize);

    let page: TubeForYouResponse = alex.get_json(FOR_YOU).await;
    assert_eq!((page.items.len(), page.stage), (0, TubeTasteStage::Off));
    let status: TubeTasteStatus = alex.get_json(TASTE).await;
    assert_eq!((status.stage, status.examples), (TubeTasteStage::Off, 0));
    let before = signals_stored(&srv, ALEX_ID);
    signal(&alex, "mcdPixelF01", "not_interested").await;
    assert_eq!(signals_stored(&srv, ALEX_ID), before, "nothing is recorded");

    // A page loaded before this setting existed saves preferences without it.
    prefs.as_object_mut().unwrap().remove("personalize");
    prefs["autoplay"] = json!(false);
    let env = put(prefs.clone()).await;
    assert!(!env.prefs.personalize && !env.prefs.autoplay);

    prefs["personalize"] = json!(true);
    assert!(put(prefs).await.prefs.personalize);
    let page: TubeForYouResponse = alex.get_json(FOR_YOU).await;
    assert!(!page.items.is_empty(), "what was learned before is kept");
}

#[tokio::test]
async fn popular_on_this_server_hides_who_watched() {
    let srv = spawn_demo_server().await;
    let sam = User::login(&srv, "sam", "demo").await;
    for n in 1..=3 {
        let id = format!("friend-{n}");
        srv.state
            .db
            .upsert_user(
                &id,
                &format!("friend{n}"),
                &format!("Friend {n}"),
                false,
                None,
            )
            .expect("user");
        let req = serde_json::from_value(json!({
            "video_id": "mcdKitchn01", "position_secs": 600.0, "duration_secs": 600.0,
            "title": "Title typed by a client", "channel_id": AURORA_CHANNEL,
        }))
        .expect("progress");
        srv.state
            .tube
            .account
            .record_progress(&id, &req)
            .expect("progress");
    }
    let resp = sam.get("/api/hub/tube/for-you/popular").await;
    let body = resp.text().await.expect("body");
    let popular: TubePopularResponse = serde_json::from_str(&body).expect("popular");
    assert_eq!(popular.items.len(), 1);
    assert_eq!(popular.items[0].video_id, "mcdKitchn01");
    assert!(!body.contains("Title typed by a client") && !body.contains("riend"));
}

#[test]
fn tube_signal_tables_upgrade_a_v16_database() {
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("mchub.sqlite");
    {
        let db = Db::open(&db_path).expect("init db");
        db.upsert_user("u1", "alice", "Alice", false, None)
            .expect("user");
        rusqlite::Connection::open(&db_path)
            .expect("open sqlite")
            .execute_batch(
                "INSERT INTO tube_watch (user_id, video_id, completed, watched_at)
                 VALUES ('u1', 'mcdAurora01', 1, '2026-01-01T00:00:00.000Z');
                 DROP INDEX idx_tube_watch_finished;
                 DROP TABLE tube_signals;
                 DROP TABLE tube_offers;
                 DROP TABLE tube_taste_resets;
                 UPDATE schema_meta SET schema_version = 16, min_reader_version = 10 WHERE id = 1;
                 PRAGMA user_version = 16;",
            )
            .expect("simulate v16 database");
    }
    let upgraded = Db::open(&db_path).expect("upgrade v16 -> latest");
    assert_eq!(
        upgraded.schema_version().expect("version"),
        LATEST_SCHEMA_VERSION
    );
    assert_eq!(
        upgraded.schema_min_reader_version().expect("min reader"),
        10
    );
    let conn = rusqlite::Connection::open(&db_path).expect("open sqlite");
    let kept: i64 = conn
        .query_row("SELECT COUNT(*) FROM tube_watch", [], |r| r.get(0))
        .expect("count");
    assert_eq!(kept, 1);
    conn.execute_batch("SELECT * FROM tube_signals, tube_offers, tube_taste_resets")
        .expect("new tables exist");
}
