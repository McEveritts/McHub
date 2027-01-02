//! The YouTube account of the instance: an admin signs McHub in, and every video is asked for
//! with that account.

use futures::future::BoxFuture;
use mchub_server::crypto::Crypto;
use mchub_server::{build_router, config::Config, state::AppState};
use mchub_youtube::innertube::transport::{HttpReply, HttpRequest, Transport};
use mchub_youtube::{JscMode, YouTubeEngine, YouTubeEngineConfig, YouTubeError};
use reqwest::{Method, StatusCode};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const VID: &str = "AbCdEfGhIjK";
const ACCOUNT: &str = "/api/hub/admin/tube/account";
const HEALTH: &str = "/api/hub/admin/tube/health";
const SETTING: &str = "tube_youtube_account";
const COOKIES: &str = "SAPISID=first/secret; LOGIN_INFO=AFmmF2s:secret";
const OTHER_COOKIES: &str = "SAPISID=second/secret; LOGIN_INFO=AFmmF2s:secret";

/// Keeps what it was asked, and with which cookies.
#[derive(Default)]
struct FakeYouTube {
    accepts_cookies: AtomicBool,
    asked: Mutex<Vec<(String, Option<String>)>>,
}

impl FakeYouTube {
    /// The cookies of every request for `endpoint`.
    fn cookies_for(&self, endpoint: &str) -> Vec<Option<String>> {
        let asked = self.asked.lock().unwrap();
        let wanted = asked.iter().filter(|(name, _)| name == endpoint);
        wanted.map(|(_, cookies)| cookies.clone()).collect()
    }
}

impl Transport for FakeYouTube {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpReply, YouTubeError>> {
        let path = request.url.split('?').next().unwrap_or_default();
        let endpoint = match path.rsplit('/').next().unwrap_or_default() {
            "" => "home",
            name => name,
        };
        let answer = match endpoint {
            "home" if self.accepts_cookies.load(Ordering::SeqCst) => {
                r#"<script>ytcfg.set({"LOGGED_IN":true,"VISITOR_DATA":"CgtBY2NvdW50VmlzaXQ%3D","USER_SESSION_ID":"1234","SESSION_INDEX":"0","DELEGATED_SESSION_ID":null,"IS_DBSC":false});var logo={"iconType":"YOUTUBE_PREMIUM_LOGO"};</script>"#.to_string()
            }
            "home" => r#"<script>ytcfg.set({"LOGGED_IN":false,"VISITOR_DATA":"CgtBbm9ueW1vdXM%3D"});</script>"#.to_string(),
            "player" => player().to_string(),
            "next" => include_str!("../../mchub-youtube/tests/fixtures/next.json").to_string(),
            // Signed-in clients need the player script.
            "iframe_api" => r#"x = "https:\/\/www.youtube.com\/s\/player\/0004de42\/www-widgetapi""#.to_string(),
            "base.js" | "tv-player-ias.js" => "var a={signatureTimestamp:20450}".to_string(),
            other => panic!("nobody was expected to ask for {other}"),
        };
        let cookies = request.headers.iter().find(|(name, _)| *name == "Cookie");
        let cookies = cookies.map(|(_, value)| value.clone());
        let mut asked = self.asked.lock().unwrap();
        asked.push((endpoint.to_string(), cookies));
        Box::pin(async move {
            Ok(HttpReply {
                status: 200,
                body: answer.into(),
                ..Default::default()
            })
        })
    }
}

fn player() -> Value {
    let expire = chrono::Utc::now().timestamp() + 21_540;
    let format = |itag: u32, mime: &str| {
        json!({
            "itag": itag,
            "url": format!("https://rr1---sn-a.googlevideo.com/videoplayback?expire={expire}&itag={itag}"),
            "mimeType": mime,
            "bitrate": 100_000, "width": 1280, "height": 720, "fps": 25,
            "qualityLabel": "720p", "contentLength": "9000000", "approxDurationMs": "213000",
            "initRange": {"start": "0", "end": "700"},
            "indexRange": {"start": "701", "end": "1200"},
        })
    };
    json!({
        "playabilityStatus": {"status": "OK"},
        "videoDetails": {
            "videoId": VID, "title": "A video", "lengthSeconds": "213",
            "channelId": "UCabcdefghijklmnopqrstuv", "author": "A channel",
        },
        "streamingData": {
            "expiresInSeconds": "21540",
            "adaptiveFormats": [
                format(136, "video/mp4; codecs=\"avc1.4d401f\""),
                format(140, "audio/mp4; codecs=\"mp4a.40.2\""),
            ],
        },
    })
}

struct TestServer {
    origin: String,
    state: Arc<AppState>,
    youtube: Arc<FakeYouTube>,
    http: reqwest::Client,
    admin: String,
    viewer: String,
}

/// McHub with an admin and a viewer, on what an earlier one left in `dir`.
async fn spawn_server(dir: &Path) -> TestServer {
    spawn_server_with(dir, |_| {}).await
}

async fn spawn_server_with(dir: &Path, configure: impl FnOnce(&mut Config)) -> TestServer {
    let [data_dir, dist_dir] = ["data", "dist"].map(|name| dir.join(name));
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&dist_dir).unwrap();
    std::fs::write(dist_dir.join("index.html"), "<!doctype html>").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_origin = Some(origin.clone());
    config.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = false;
    configure(&mut config);

    let youtube = Arc::new(FakeYouTube::default());
    let engine_config = YouTubeEngineConfig {
        jsc_mode: JscMode::InProcess,
        ..Default::default()
    };
    let engine = YouTubeEngine::with_transport(engine_config, youtube.clone()).unwrap();
    let visitor = engine.visitor_session();
    assert!(visitor.seed_visitor_data("CgtWaXNpdG9yMTIz", chrono::Utc::now()));
    let state = AppState::with_youtube(config, Some(engine)).unwrap();
    let [admin, viewer] =
        [("u1", "alex", true), ("u2", "sam", false)].map(|(id, name, is_admin)| {
            let user = state.db.upsert_user(id, name, name, is_admin, None);
            let token = Crypto::generate_session_token();
            let token_hash = Crypto::hash_token(&token);
            let jellyfin = state.crypto.encrypt_str("token").unwrap();
            let expires = (chrono::Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
            state
                .db
                .create_session(
                    &token_hash,
                    &user.unwrap().id,
                    &jellyfin,
                    "device",
                    None,
                    None,
                    None,
                    None,
                    &expires,
                    None,
                    None,
                )
                .unwrap();
            state.session_validation_cache.mark_validated(&token_hash);
            format!("mchub_session={token}")
        });

    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(listener, service).await
    });
    TestServer {
        origin,
        state,
        youtube,
        http: reqwest::Client::new(),
        admin,
        viewer,
    }
}

impl TestServer {
    /// Nothing McHub answers may contain the cookies.
    async fn ask(
        &self,
        session: &str,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut request = self
            .http
            .request(method, format!("{}{path}", self.origin))
            .header(reqwest::header::COOKIE, session)
            .header(reqwest::header::ORIGIN, &self.origin);
        if let Some(body) = body {
            request = request.json(&body);
        }
        let resp = request.send().await.unwrap();
        let status = resp.status();
        let text = resp.text().await.unwrap();
        assert!(!text.contains("secret"), "{path}: {text}");
        (status, serde_json::from_str(&text).unwrap_or_default())
    }

    async fn sign_in(&self, cookies: &str) -> (StatusCode, Value) {
        let body = json!({ "cookies": cookies });
        self.ask(&self.admin, Method::PUT, ACCOUNT, Some(body))
            .await
    }

    async fn play(&self) -> (StatusCode, Value) {
        let path = format!("/api/hub/tube/play/{VID}");
        self.ask(&self.viewer, Method::GET, &path, None).await
    }

    fn stored(&self) -> Option<String> {
        self.state.db.get_app_setting(SETTING).unwrap()
    }
}

#[tokio::test]
async fn videos_are_asked_for_with_the_account_and_never_without() {
    let dir = tempfile::tempdir().unwrap();
    let server = spawn_server(dir.path()).await;
    let (_, health) = server.ask(&server.admin, Method::GET, HEALTH, None).await;
    assert_eq!(health["account"]["state"], "missing");

    let (status, refused) = server.play().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{refused}");
    assert_eq!(refused["code"], "tube_account_required");
    assert!(server.youtube.cookies_for("player").is_empty());

    server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
    let (status, health) = server.sign_in(COOKIES).await;
    assert_eq!(status, StatusCode::OK, "{health}");
    assert_eq!(health["account"]["state"], "signed_in");
    assert_eq!(health["account"]["premium"], true);

    let (status, played) = server.play().await;
    assert_eq!(status, StatusCode::OK, "{played}");
    let sent = server.youtube.cookies_for("player");
    assert!(!sent.is_empty());
    for cookies in sent {
        assert!(cookies.unwrap().contains("first/secret"));
    }
    // What isn't a video is none of the account's business.
    let related = server.youtube.cookies_for("next");
    assert!(related.iter().all(Option::is_none), "{related:?}");
}

#[tokio::test]
async fn the_account_outlives_a_restart_until_it_is_removed() {
    let dir = tempfile::tempdir().unwrap();
    let server = spawn_server(dir.path()).await;
    server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
    assert_eq!(server.sign_in(COOKIES).await.0, StatusCode::OK);
    assert!(!server.stored().unwrap().contains("secret"));

    let server = spawn_server(dir.path()).await;
    server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
    let (_, health) = server.ask(&server.admin, Method::GET, HEALTH, None).await;
    assert_eq!(health["account"]["state"], "unchecked");
    assert_eq!(server.play().await.0, StatusCode::OK);

    let removed = server.ask(&server.admin, Method::DELETE, ACCOUNT, None);
    let (status, health) = removed.await;
    assert_eq!(status, StatusCode::OK, "{health}");
    assert_eq!(health["account"]["state"], "missing");
    assert_eq!(server.stored(), None);

    let audit = "/api/hub/admin/audit";
    let (status, audit) = server.ask(&server.admin, Method::GET, audit, None).await;
    assert_eq!(status, StatusCode::OK, "{audit}");
    for action in ["tube_account_signed_in", "tube_account_removed"] {
        assert!(audit.to_string().contains(action), "{audit}");
    }
}

#[tokio::test]
async fn cookies_youtube_refuses_leave_the_account_in_use_alone() {
    let dir = tempfile::tempdir().unwrap();
    let server = spawn_server(dir.path()).await;
    server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
    assert_eq!(server.sign_in(COOKIES).await.0, StatusCode::OK);
    let before = server.stored();

    server
        .youtube
        .accepts_cookies
        .store(false, Ordering::SeqCst);
    for (cookies, code) in [
        ("not a secret cookie", "tube_account_unreadable"),
        (OTHER_COOKIES, "tube_account_refused"),
    ] {
        let (status, refused) = server.sign_in(cookies).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{refused}");
        assert_eq!(refused["code"], code);
    }
    assert_eq!(server.stored(), before);
    assert_eq!(server.play().await.0, StatusCode::OK);
    let sent = server.youtube.cookies_for("player");
    assert!(sent
        .iter()
        .all(|cookies| cookies.as_ref().unwrap().contains("first/secret")));
}

#[tokio::test]
async fn only_admins_manage_the_account() {
    let dir = tempfile::tempdir().unwrap();
    let server = spawn_server(dir.path()).await;
    server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
    let body = json!({ "cookies": COOKIES });
    for (method, body) in [(Method::PUT, Some(body)), (Method::DELETE, None)] {
        let (status, _) = server.ask(&server.viewer, method, ACCOUNT, body).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
    }
    assert!(server.youtube.cookies_for("home").is_empty());
    assert_eq!(server.stored(), None);
}

#[tokio::test]
async fn signed_out_account_queues_one_alert_per_dead_session() {
    use std::sync::atomic::AtomicUsize;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let hook_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hook_addr = hook_listener.local_addr().unwrap();
    let delivered = Arc::new(AtomicUsize::new(0));
    let delivered_bg = Arc::clone(&delivered);
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = hook_listener.accept().await {
            delivered_bg.fetch_add(1, Ordering::SeqCst);
            let mut buf = [0u8; 4096];
            let _ = sock.read(&mut buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok")
                .await;
        }
    });
    let hook_url = format!("http://{hook_addr}/mchub-test");

    let server = spawn_server_with(dir.path(), |cfg| {
        cfg.alert_ntfy_url = Some(hook_url.clone());
    })
    .await;

    server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
    let (status, health) = server.sign_in(COOKIES).await;
    assert_eq!(status, StatusCode::OK, "{health}");
    assert_eq!(health["account"]["device_bound"], false);

    // Restart with the stored account while YouTube now refuses its cookies.
    let server = spawn_server_with(dir.path(), |cfg| {
        cfg.alert_ntfy_url = Some(hook_url.clone());
    })
    .await;
    let (status, _) = server.play().await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);

    mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
    // Wait for real delivery so the partial `status = 'pending'` unique index is no longer held.
    for _ in 0..50 {
        if delivered.load(Ordering::SeqCst) >= 1
            && server.state.db.alert_outbox_health().unwrap().pending_count == 0
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(delivered.load(Ordering::SeqCst), 1);
    assert_eq!(
        server.state.db.alert_outbox_health().unwrap().pending_count,
        0
    );

    // Subsequent 10-minute upkeep ticks must NOT queue or send another alert for the same outage.
    mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
    mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert_eq!(delivered.load(Ordering::SeqCst), 1);
    assert_eq!(
        server.state.db.alert_outbox_health().unwrap().pending_count,
        0
    );

    // A second, distinct account that later signs out gets its own alert.
    server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
    assert_eq!(server.sign_in(OTHER_COOKIES).await.0, StatusCode::OK);
    let server = spawn_server_with(dir.path(), |cfg| {
        cfg.alert_ntfy_url = Some(hook_url.clone());
    })
    .await;
    assert_eq!(server.play().await.0, StatusCode::SERVICE_UNAVAILABLE);
    mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
    for _ in 0..50 {
        if delivered.load(Ordering::SeqCst) >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert_eq!(delivered.load(Ordering::SeqCst), 2);
}

#[cfg(unix)]
mod keeper_tests {
    use super::*;
    use std::collections::VecDeque;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::UnixListener;

    const KEEPER_ACCOUNT: &str = "/api/hub/admin/tube/account/keeper";
    const REFRESHED_COOKIES: &str = "SAPISID=first/secret; LOGIN_INFO=AFmmF2s:refreshed";

    struct MockKeeper {
        path: std::path::PathBuf,
        seen: Arc<Mutex<Vec<String>>>,
        replies: Arc<Mutex<VecDeque<Value>>>,
    }

    impl MockKeeper {
        fn start(dir: &Path) -> Self {
            let path = dir.join("keeper.sock");
            let listener = UnixListener::bind(&path).unwrap();
            let seen = Arc::new(Mutex::new(Vec::new()));
            let replies: Arc<Mutex<VecDeque<Value>>> = Arc::new(Mutex::new(VecDeque::new()));
            let seen_bg = Arc::clone(&seen);
            let replies_bg = Arc::clone(&replies);
            tokio::spawn(async move {
                while let Ok((stream, _)) = listener.accept().await {
                    let seen_bg = Arc::clone(&seen_bg);
                    let replies_bg = Arc::clone(&replies_bg);
                    tokio::spawn(async move {
                        let (reader, mut writer) = stream.into_split();
                        let mut line = String::new();
                        let mut reader = BufReader::new(reader);
                        let _ = reader.read_line(&mut line).await;
                        seen_bg.lock().unwrap().push(line.trim().to_string());
                        let reply = replies_bg.lock().unwrap().pop_front().unwrap_or_else(
                            || json!({"ok": false, "code": "error", "message": "no mock reply"}),
                        );
                        let payload = format!("{reply}\n");
                        let _ = writer.write_all(payload.as_bytes()).await;
                        let _ = writer.shutdown().await;
                    });
                }
            });
            Self {
                path,
                seen,
                replies,
            }
        }

        fn push(&self, reply: Value) {
            self.replies.lock().unwrap().push_back(reply);
        }

        fn commands(&self) -> Vec<String> {
            self.seen.lock().unwrap().clone()
        }
    }

    #[tokio::test]
    async fn missing_account_never_touches_keeper_and_admin_adopt_uses_read_only() {
        let dir = tempfile::tempdir().unwrap();
        let keeper = MockKeeper::start(dir.path());
        let socket = keeper.path.clone();

        let server = spawn_server_with(dir.path(), move |cfg| {
            cfg.tube.account_keeper_socket = Some(socket);
        })
        .await;

        let (_, health) = server.ask(&server.admin, Method::GET, HEALTH, None).await;
        assert_eq!(health["account"]["state"], "missing");
        assert_eq!(health["account_keeper_configured"], true);

        // Upkeep must NEVER touch the keeper while the account is missing.
        mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
        assert!(keeper.commands().is_empty());

        // Viewers cannot adopt the keeper account.
        let (status, _) = server
            .ask(&server.viewer, Method::POST, KEEPER_ACCOUNT, None)
            .await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert!(keeper.commands().is_empty());

        // Admin clicks "Use keeper's account": issues `read` only and signs McHub in.
        server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
        keeper.push(json!({"ok": true, "cookies": COOKIES}));
        let (status, health) = server
            .ask(&server.admin, Method::POST, KEEPER_ACCOUNT, None)
            .await;
        assert_eq!(status, StatusCode::OK, "{health}");
        assert_eq!(health["account"]["state"], "signed_in");
        assert_eq!(keeper.commands(), vec!["read"]);
        assert!(server.stored().is_some());
    }

    #[tokio::test]
    async fn signed_out_account_recovers_via_read_then_renew_and_stops_on_busy_or_other_account() {
        let dir = tempfile::tempdir().unwrap();
        let keeper = MockKeeper::start(dir.path());
        let socket = keeper.path.clone();

        // 1. Seed initial signed-in account.
        let server = spawn_server_with(dir.path(), move |cfg| {
            cfg.tube.account_keeper_socket = Some(socket);
            cfg.alert_ntfy_url = Some("http://127.0.0.1:1/mchub-test".to_string());
        })
        .await;
        server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
        assert_eq!(server.sign_in(COOKIES).await.0, StatusCode::OK);

        // 2. Restart and mark YouTube refusing cookies so the stored session becomes SignedOut.
        let socket = keeper.path.clone();
        let server = spawn_server_with(dir.path(), move |cfg| {
            cfg.tube.account_keeper_socket = Some(socket);
            cfg.alert_ntfy_url = Some("http://127.0.0.1:1/mchub-test".to_string());
        })
        .await;
        assert_eq!(server.play().await.0, StatusCode::SERVICE_UNAVAILABLE);

        // `read` returns refreshed cookies and YouTube accepts them -> recovers without `renew` or alert.
        server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
        keeper.push(json!({"ok": true, "cookies": REFRESHED_COOKIES}));
        mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
        assert_eq!(keeper.commands(), vec!["read"]);
        let (_, health) = server.ask(&server.admin, Method::GET, HEALTH, None).await;
        assert_eq!(health["account"]["state"], "signed_in");
        assert_eq!(
            server.state.db.alert_outbox_health().unwrap().pending_count,
            0
        );

        // 3. Restart into SignedOut again: `read` reports signed_out -> falls back to one `renew`.
        let socket = keeper.path.clone();
        let server = spawn_server_with(dir.path(), move |cfg| {
            cfg.tube.account_keeper_socket = Some(socket);
            cfg.alert_ntfy_url = Some("http://127.0.0.1:1/mchub-test".to_string());
        })
        .await;
        assert_eq!(server.play().await.0, StatusCode::SERVICE_UNAVAILABLE);
        server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
        keeper.push(json!({"ok": false, "code": "signed_out", "message": "not signed in"}));
        keeper.push(json!({"ok": true, "cookies": COOKIES}));
        mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
        assert_eq!(keeper.commands(), vec!["read", "read", "renew"]);
        let (_, health) = server.ask(&server.admin, Method::GET, HEALTH, None).await;
        assert_eq!(health["account"]["state"], "signed_in");
        assert_eq!(
            server.state.db.alert_outbox_health().unwrap().pending_count,
            0
        );

        // 4. Temporary `busy` on `read`: alerts once, does not launch `renew`, and recovers on a
        //    later `read` tick once the login window closes.
        let socket = keeper.path.clone();
        let server = spawn_server_with(dir.path(), move |cfg| {
            cfg.tube.account_keeper_socket = Some(socket);
            cfg.alert_ntfy_url = Some("http://127.0.0.1:1/mchub-test".to_string());
        })
        .await;
        assert_eq!(server.play().await.0, StatusCode::SERVICE_UNAVAILABLE);
        keeper.push(json!({"ok": false, "code": "busy", "message": "login window open"}));
        mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
        assert_eq!(keeper.commands(), vec!["read", "read", "renew", "read"]);
        let (_, health) = server.ask(&server.admin, Method::GET, HEALTH, None).await;
        assert_eq!(health["account"]["state"], "signed_out");
        assert_eq!(health["account_keeper_error"], "login window open");
        assert_eq!(
            server.state.db.alert_outbox_health().unwrap().pending_count,
            1
        );

        // Next tick after the login window closes recovers cleanly via `read` without `renew`.
        server.youtube.accepts_cookies.store(true, Ordering::SeqCst);
        keeper.push(json!({"ok": true, "cookies": REFRESHED_COOKIES}));
        mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
        assert_eq!(
            keeper.commands(),
            vec!["read", "read", "renew", "read", "read"]
        );
        let (_, health) = server.ask(&server.admin, Method::GET, HEALTH, None).await;
        assert_eq!(health["account"]["state"], "signed_in");
        assert!(health.get("account_keeper_error").is_none());

        // 5. Definitive `no_profile` failure stops retrying on subsequent ticks.
        let socket = keeper.path.clone();
        let server = spawn_server_with(dir.path(), move |cfg| {
            cfg.tube.account_keeper_socket = Some(socket);
            cfg.alert_ntfy_url = Some("http://127.0.0.1:1/mchub-test".to_string());
        })
        .await;
        assert_eq!(server.play().await.0, StatusCode::SERVICE_UNAVAILABLE);
        keeper.push(json!({"ok": false, "code": "no_profile", "message": "run login first"}));
        mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
        mchub_server::tube::upkeep::handle_signed_out_if_needed(&server.state).await;
        assert_eq!(
            keeper.commands(),
            vec!["read", "read", "renew", "read", "read", "read"]
        );
        let (_, health) = server.ask(&server.admin, Method::GET, HEALTH, None).await;
        assert_eq!(health["account"]["state"], "signed_out");
        assert_eq!(health["account_keeper_error"], "run login first");
    }

    #[tokio::test]
    async fn unconfigured_keeper_endpoint_returns_service_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let server = spawn_server(dir.path()).await;
        let (status, body) = server
            .ask(&server.admin, Method::POST, KEEPER_ACCOUNT, None)
            .await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
        assert_eq!(body["code"], "tube_keeper_unconfigured");
    }
}
