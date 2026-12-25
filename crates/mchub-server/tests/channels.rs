use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::http::{header, HeaderValue};
use futures::StreamExt;
use mchub_models::{
    AdminAuditEntry, AdminChannelsResponse, ChannelMessagesResponse, ChannelSummary,
    ChannelsResponse, ChatMessage, CreateChannelRequest, EditMessageRequest, LoginRequest,
    ReorderChannelsRequest, SendMessageRequest, SessionResponse, ToggleReactionRequest,
    UpdateChannelRequest, WsServerEvent, MAX_ACTIVE_CHANNELS,
};
use mchub_server::{
    build_router,
    config::Config,
    db::{Db, LATEST_SCHEMA_VERSION},
    state::AppState,
};
use rusqlite::Connection;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

struct TestServer {
    addr: SocketAddr,
    origin: String,
    _state: Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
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
        _state: state,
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

async fn recv_channels_updated(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Vec<ChannelSummary> {
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for ChannelsUpdated WS event"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        let ev: WsServerEvent = serde_json::from_str(&text).expect("parse WS event");
                        if let WsServerEvent::ChannelsUpdated { channels } = ev {
                            return channels;
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame waiting for ChannelsUpdated: {other:?}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn admin_channels_authz_and_csrf_enforced() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();

    // Unauthenticated callers get 401.
    let resp = client
        .get(srv.url("/api/hub/admin/channels"))
        .send()
        .await
        .expect("unauth get");
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "Anime".into(),
            description: "Anime chat".into(),
            icon: "sparkles".into(),
        })
        .send()
        .await
        .expect("unauth post");
    assert_eq!(resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Non-admin member gets 403 on all admin channel routes.
    let (member_cookie, _) = login(&client, &srv, "alex", "demo").await;
    let resp = client
        .get(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &member_cookie)
        .send()
        .await
        .expect("member get");
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &member_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "Anime".into(),
            description: "Anime chat".into(),
            icon: "sparkles".into(),
        })
        .send()
        .await
        .expect("member post");
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let resp = client
        .patch(srv.url("/api/hub/admin/channels/tv"))
        .header(reqwest::header::COOKIE, &member_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateChannelRequest {
            name: Some("Renamed".into()),
            ..Default::default()
        })
        .send()
        .await
        .expect("member patch");
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let resp = client
        .post(srv.url("/api/hub/admin/channels/reorder"))
        .header(reqwest::header::COOKIE, &member_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ReorderChannelsRequest {
            slugs: vec!["movies".into(), "tv".into(), "live-tv".into()],
        })
        .send()
        .await
        .expect("member reorder");
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    // Admin mutating endpoints reject missing or cross-origin Origin headers (CSRF).
    let (admin_cookie, _) = login(&client, &srv, "admin", "admin").await;

    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .json(&CreateChannelRequest {
            name: "No Origin".into(),
            description: String::new(),
            icon: "hash".into(),
        })
        .send()
        .await
        .expect("missing origin create");
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let resp = client
        .patch(srv.url("/api/hub/admin/channels/tv"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, "https://evil.example")
        .json(&UpdateChannelRequest {
            name: Some("Cross Origin".into()),
            ..Default::default()
        })
        .send()
        .await
        .expect("evil origin patch");
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);

    let resp = client
        .post(srv.url("/api/hub/admin/channels/reorder"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, "https://evil.example")
        .json(&ReorderChannelsRequest {
            slugs: vec!["movies".into(), "tv".into(), "live-tv".into()],
        })
        .send()
        .await
        .expect("evil origin reorder");
    assert_eq!(resp.status(), reqwest::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn channel_validation_slug_uniqueness_immutability_and_cap() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();
    let (admin_cookie, admin_sess) = login(&client, &srv, "admin", "admin").await;

    // Empty name -> 400.
    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "   ".into(),
            description: String::new(),
            icon: "hash".into(),
        })
        .send()
        .await
        .expect("empty name");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Name > 40 chars -> 400.
    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "a".repeat(41),
            description: String::new(),
            icon: "hash".into(),
        })
        .send()
        .await
        .expect("long name");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Description > 140 chars -> 400.
    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "Valid Name".into(),
            description: "d".repeat(141),
            icon: "hash".into(),
        })
        .send()
        .await
        .expect("long description");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Disallowed icon -> 400.
    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "Bad Icon".into(),
            description: String::new(),
            icon: "not-in-allowlist".into(),
        })
        .send()
        .await
        .expect("bad icon");
    assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);

    // Duplicate names produce unique derived slugs and trim fields.
    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "  Sci-Fi & Anime  ".into(),
            description: "  Space operas and anime picks.  ".into(),
            icon: "sparkles".into(),
        })
        .send()
        .await
        .expect("create first sci-fi");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let ch1: ChannelSummary = resp.json().await.expect("parse ch1");
    assert_eq!(ch1.slug, "sci-fi-anime");
    assert_eq!(ch1.name, "Sci-Fi & Anime");
    assert_eq!(ch1.description, "Space operas and anime picks.");
    assert_eq!(ch1.icon, "sparkles");
    assert_eq!(ch1.created_by.as_deref(), Some(admin_sess.user.id.as_str()));

    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "Sci-Fi & Anime".into(),
            description: "Overflow room".into(),
            icon: "star".into(),
        })
        .send()
        .await
        .expect("create second sci-fi");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let ch2: ChannelSummary = resp.json().await.expect("parse ch2");
    assert_eq!(ch2.slug, "sci-fi-anime-2");

    // Slug is immutable even if name changes or a slug field is passed in raw JSON.
    let resp = client
        .patch(srv.url("/api/hub/admin/channels/sci-fi-anime"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&json!({
            "slug": "mutated-slug",
            "name": "Anime Club",
            "description": "Updated topic",
            "icon": "flame"
        }))
        .send()
        .await
        .expect("patch channel");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let patched: ChannelSummary = resp.json().await.expect("parse patched");
    assert_eq!(patched.slug, "sci-fi-anime");
    assert_eq!(patched.name, "Anime Club");
    assert_eq!(patched.description, "Updated topic");
    assert_eq!(patched.icon, "flame");

    // Fill up to MAX_ACTIVE_CHANNELS (3 seeded + 2 created = 5 so far -> create 19 more = 24).
    for idx in 1..=(MAX_ACTIVE_CHANNELS - 5) {
        let resp = client
            .post(srv.url("/api/hub/admin/channels"))
            .header(reqwest::header::COOKIE, &admin_cookie)
            .header(reqwest::header::ORIGIN, &srv.origin)
            .json(&CreateChannelRequest {
                name: format!("Room {idx}"),
                description: String::new(),
                icon: "hash".into(),
            })
            .send()
            .await
            .expect("fill active cap");
        assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    }

    // The 25th active channel must be rejected.
    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "Overflow 25".into(),
            description: String::new(),
            icon: "hash".into(),
        })
        .send()
        .await
        .expect("25th active channel");
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Audit log recorded create & update actions.
    let audit: Vec<AdminAuditEntry> = client
        .get(srv.url("/api/hub/admin/audit?limit=50"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get audit")
        .json()
        .await
        .expect("parse audit");
    assert!(audit.iter().any(|e| e.action == "channel_created"));
    assert!(audit.iter().any(|e| e.action == "channel_updated"));
}

#[tokio::test]
async fn channel_reorder_updates_admin_and_member_order() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();
    let (admin_cookie, _) = login(&client, &srv, "admin", "admin").await;
    let (member_cookie, _) = login(&client, &srv, "alex", "demo").await;

    // Invalid reorder payloads rejected with 400.
    for bad_slugs in [
        vec![],
        vec!["tv".to_string(), "tv".to_string(), "movies".to_string()],
        vec!["tv".to_string(), "movies".to_string()],
        vec![
            "tv".to_string(),
            "movies".to_string(),
            "live-tv".to_string(),
            "missing".to_string(),
        ],
    ] {
        let resp = client
            .post(srv.url("/api/hub/admin/channels/reorder"))
            .header(reqwest::header::COOKIE, &admin_cookie)
            .header(reqwest::header::ORIGIN, &srv.origin)
            .json(&ReorderChannelsRequest { slugs: bad_slugs })
            .send()
            .await
            .expect("bad reorder");
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
    }

    // Reorder to [live-tv, movies, tv].
    let desired = vec![
        "live-tv".to_string(),
        "movies".to_string(),
        "tv".to_string(),
    ];
    let resp = client
        .post(srv.url("/api/hub/admin/channels/reorder"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ReorderChannelsRequest {
            slugs: desired.clone(),
        })
        .send()
        .await
        .expect("reorder channels");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let admin_res: AdminChannelsResponse = resp.json().await.expect("parse reorder resp");
    let admin_slugs: Vec<String> = admin_res.channels.iter().map(|c| c.slug.clone()).collect();
    assert_eq!(admin_slugs, desired);

    let member_res: ChannelsResponse = client
        .get(srv.url("/api/hub/chat/channels"))
        .header(reqwest::header::COOKIE, &member_cookie)
        .send()
        .await
        .expect("member list channels")
        .json()
        .await
        .expect("parse member channels");
    let member_slugs: Vec<String> = member_res.channels.iter().map(|c| c.slug.clone()).collect();
    assert_eq!(member_slugs, desired);
}

#[tokio::test]
async fn archived_channel_hidden_blocks_writes_ignores_unreads_and_blocks_last_active() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();
    let (admin_cookie, _) = login(&client, &srv, "admin", "admin").await;
    let (alex_cookie, _) = login(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login(&client, &srv, "sam", "demo").await;

    // Post a message in live-tv as sam so alex has an unread message there.
    let resp = client
        .post(srv.url("/api/hub/chat/channels/live-tv/messages"))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Kickoff in 5 minutes!".into(),
            parent_id: None,
            thread_title: Some("Kickoff".into()),
            media_ref: None,
        })
        .send()
        .await
        .expect("sam post in live-tv");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    let posted: ChatMessage = resp.json().await.expect("parse posted");

    // Before archiving, live-tv appears in alex's channel list with unread > 0.
    let before: ChannelsResponse = client
        .get(srv.url("/api/hub/chat/channels"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("alex channels before archive")
        .json()
        .await
        .expect("parse before");
    let live_before = before
        .channels
        .iter()
        .find(|c| c.slug == "live-tv")
        .expect("live-tv present before archive");
    assert!(live_before.unread_count > 0);

    // Archive live-tv as admin.
    let resp = client
        .patch(srv.url("/api/hub/admin/channels/live-tv"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateChannelRequest {
            archived: Some(true),
            ..Default::default()
        })
        .send()
        .await
        .expect("archive live-tv");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let archived_ch: ChannelSummary = resp.json().await.expect("parse archived");
    assert!(archived_ch.is_archived());

    // Member listing hides live-tv, so member unread totals ignore archived channels.
    let after: ChannelsResponse = client
        .get(srv.url("/api/hub/chat/channels"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("alex channels after archive")
        .json()
        .await
        .expect("parse after");
    assert!(!after.channels.iter().any(|c| c.slug == "live-tv"));

    // Admin listing STILL includes live-tv with archived_at populated.
    let admin_list: AdminChannelsResponse = client
        .get(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin list channels")
        .json()
        .await
        .expect("parse admin list");
    assert_eq!(admin_list.active_count, 2);
    assert!(admin_list
        .channels
        .iter()
        .any(|c| c.slug == "live-tv" && c.is_archived()));

    // Direct link to archived channel loads messages in read-only state with unread_count = 0.
    let direct: ChannelMessagesResponse = client
        .get(srv.url("/api/hub/chat/channels/live-tv/messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("direct get archived messages")
        .json()
        .await
        .expect("parse direct");
    assert!(direct.channel.is_archived());
    assert_eq!(direct.channel.unread_count, 0);
    assert!(direct.messages.iter().any(|m| m.id == posted.id));

    // Posting into archived channel returns 409.
    let resp = client
        .post(srv.url("/api/hub/chat/channels/live-tv/messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Should fail".into(),
            parent_id: None,
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("post in archived");
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Replying to a message in archived channel returns 409.
    let resp = client
        .post(srv.url("/api/hub/chat/channels/live-tv/messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Reply should fail".into(),
            parent_id: Some(posted.id.clone()),
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("reply in archived");
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Reacting to a message in archived channel returns 409.
    let resp = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", posted.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "thumbs_up".into(),
        })
        .send()
        .await
        .expect("react in archived");
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Editing a message in archived channel returns 409.
    let resp = client
        .patch(srv.url(&format!("/api/hub/chat/messages/{}", posted.id)))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&EditMessageRequest {
            body: "Edited after archive".into(),
        })
        .send()
        .await
        .expect("edit in archived");
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Archive movies (leaving only tv active), then archiving tv MUST fail with 409.
    let resp = client
        .patch(srv.url("/api/hub/admin/channels/movies"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateChannelRequest {
            archived: Some(true),
            ..Default::default()
        })
        .send()
        .await
        .expect("archive movies");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let resp = client
        .patch(srv.url("/api/hub/admin/channels/tv"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateChannelRequest {
            archived: Some(true),
            ..Default::default()
        })
        .send()
        .await
        .expect("archive last active tv");
    assert_eq!(resp.status(), reqwest::StatusCode::CONFLICT);

    // Unarchiving live-tv restores posting and visibility.
    let resp = client
        .patch(srv.url("/api/hub/admin/channels/live-tv"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateChannelRequest {
            archived: Some(false),
            ..Default::default()
        })
        .send()
        .await
        .expect("unarchive live-tv");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    let restored: ChannelSummary = resp.json().await.expect("parse restored");
    assert!(!restored.is_archived());

    let resp = client
        .post(srv.url("/api/hub/chat/channels/live-tv/messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Back online!".into(),
            parent_id: None,
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("post after unarchive");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
}

#[tokio::test]
async fn channels_updated_ws_event_broadcast_on_create_reorder_and_archive() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();
    let (admin_cookie, _) = login(&client, &srv, "admin", "admin").await;
    let (alex_cookie, _) = login(&client, &srv, "alex", "demo").await;

    let mut ws = connect_ws(&srv, &alex_cookie).await;

    // 1. Create a channel -> WS emits ChannelsUpdated containing the new slug.
    let resp = client
        .post(srv.url("/api/hub/admin/channels"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateChannelRequest {
            name: "Documentaries".into(),
            description: "Nature & history docs".into(),
            icon: "globe".into(),
        })
        .send()
        .await
        .expect("create docs channel");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);

    let ev_channels = recv_channels_updated(&mut ws).await;
    let slugs: Vec<&str> = ev_channels.iter().map(|c| c.slug.as_str()).collect();
    assert_eq!(slugs, vec!["tv", "movies", "live-tv", "documentaries"]);

    // 2. Reorder -> WS emits ChannelsUpdated in the new sort_order.
    let resp = client
        .post(srv.url("/api/hub/admin/channels/reorder"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ReorderChannelsRequest {
            slugs: vec![
                "documentaries".into(),
                "tv".into(),
                "movies".into(),
                "live-tv".into(),
            ],
        })
        .send()
        .await
        .expect("reorder channels");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let ev_channels = recv_channels_updated(&mut ws).await;
    let slugs: Vec<&str> = ev_channels.iter().map(|c| c.slug.as_str()).collect();
    assert_eq!(slugs, vec!["documentaries", "tv", "movies", "live-tv"]);

    // 3. Archive -> WS emits ChannelsUpdated excluding the archived slug.
    let resp = client
        .patch(srv.url("/api/hub/admin/channels/documentaries"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateChannelRequest {
            archived: Some(true),
            ..Default::default()
        })
        .send()
        .await
        .expect("archive docs channel");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);

    let ev_channels = recv_channels_updated(&mut ws).await;
    let slugs: Vec<&str> = ev_channels.iter().map(|c| c.slug.as_str()).collect();
    assert_eq!(slugs, vec!["tv", "movies", "live-tv"]);
}

#[test]
fn migration_v5_to_latest_adds_channel_columns_and_backfills_seeded_channels() {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("mkdir data");
    let db_path = data_dir.join("mchub.sqlite");

    // Seed a v5 database whose channels table lacks archived_at, created_by, icon, and sort_order.
    {
        let conn = Connection::open(&db_path).expect("open v5 sqlite");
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
                expires_at TEXT NOT NULL,
                last_seen_at TEXT,
                user_agent TEXT,
                ip_prefix TEXT
            );
            CREATE TABLE channels (
                slug TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL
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
            CREATE TABLE channel_read_state (
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                channel_slug TEXT NOT NULL REFERENCES channels(slug) ON DELETE CASCADE,
                last_read_message_id TEXT,
                last_read_at TEXT NOT NULL,
                PRIMARY KEY (user_id, channel_slug)
            );
            INSERT INTO channels (slug, name, description) VALUES
                ('tv', 'TV Shows', 'Series talk'),
                ('movies', 'Movies', 'Film talk'),
                ('live-tv', 'Live TV', 'Live chatter');
            PRAGMA user_version = 5;
            ",
        )
        .expect("seed v5 schema");
    }

    let db = Db::open(&db_path).expect("open and migrate v5 -> latest");
    assert_eq!(
        db.schema_version().expect("schema version"),
        LATEST_SCHEMA_VERSION
    );

    let backup_dir = data_dir.join("backups");
    let expected_prefix = format!("pre-migration-v5-to-v{LATEST_SCHEMA_VERSION}-");
    let pre_mig_files: Vec<String> = std::fs::read_dir(&backup_dir)
        .expect("read backups dir")
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with(&expected_prefix) && n.ends_with(".sqlite"))
        .collect();
    assert_eq!(
        pre_mig_files.len(),
        1,
        "expected one {expected_prefix} backup, got {pre_mig_files:?}"
    );

    let channels = db.list_all_channels().expect("list migrated channels");
    assert_eq!(channels.len(), 3);
    assert_eq!(channels[0].slug, "tv");
    assert_eq!(channels[0].sort_order, 1);
    assert_eq!(channels[0].icon, "tv");
    assert_eq!(channels[0].archived_at, None);
    assert_eq!(channels[0].created_by, None);

    assert_eq!(channels[1].slug, "movies");
    assert_eq!(channels[1].sort_order, 2);
    assert_eq!(channels[1].icon, "film");

    assert_eq!(channels[2].slug, "live-tv");
    assert_eq!(channels[2].sort_order, 3);
    assert_eq!(channels[2].icon, "radio");

    // Verify new channel creation works cleanly on the migrated database.
    let created = db
        .create_channel("4K Releases", "HDR showcases", "star", "admin-1")
        .expect("create channel on migrated db");
    assert_eq!(created.slug, "4k-releases");
    assert_eq!(created.sort_order, 4);
    assert_eq!(created.created_by.as_deref(), Some("admin-1"));

    // The Music channel is added once; what an admin made of it afterwards stays.
    db.ensure_music_channel().expect("add the Music channel");
    let (music, _) = db
        .update_channel("music", Some("Songs"), None, None, Some(true))
        .expect("rename and archive the Music channel");
    assert_eq!(music.icon, "music");
    db.ensure_music_channel().expect("start again");
    let channels = db.list_all_channels().expect("list channels again");
    assert_eq!(channels.len(), 5);
    let music = channels
        .iter()
        .find(|c| c.slug == "music")
        .expect("the Music channel");
    assert_eq!(music.name, "Songs");
    assert!(music.archived_at.is_some());
}
