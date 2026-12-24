use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use std::collections::HashMap;

use axum::{
    extract::{Path, Query},
    http::{header, HeaderMap, HeaderValue, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use futures::{SinkExt, StreamExt};
use mchub_models::requests::{requests_paths, DiscoverSection};
use mchub_models::{
    derive_issue_summary, AdminAuditEntry, AdminLivePulseResponse, AlertTestResponse, Announcement,
    AnnouncementTone, AnnouncementsResponse, BackupFileInfo, BackupStatusResponse,
    ChannelsResponse, ChatMessage, CreateAnnouncementRequest, CreateIssueCommentRequest,
    CreateIssueRequest, CreateMuteRequest, DeviceFormFactor, DuplicateCheckResponse,
    EditMessageRequest, IssueComment, IssueDetailResponse, IssueSeverity, IssueStatus,
    IssueSummary, LoginRequest, MarkChannelReadRequest, MarkChannelReadResponse, MediaHomeResponse,
    MediaKind, MergeIssueRequest, MergeIssueResponse, MessageReactionsResponse, NotificationKind,
    NotificationReadResponse, NotificationsResponse, OpsStatusResponse, PinMessageRequest,
    Platform, PlaybackContextResponse, QuickConnectAuthorizeRequest, QuickConnectAuthorizeResponse,
    QuickConnectStatus, RefreshMetadataResponse, RequestBootstrapResponse, RequestsPagedTitles,
    ScreenshotUploadResponse, SeerrAuthType, SeerrConnectRequest, SendMessageRequest,
    SessionResponse, SyncSnapshotResponse, SyncedDraft, ThreadResponse, ToggleReactionRequest,
    UpcomingDrop, UpdateIssueRequest, UpdateWorkspaceStateRequest, UpsertDraftRequest,
    UsageInsightsResponse, UserMute, UserSummary, UserWorkspaceState, VoteResponse, WsClientEvent,
    WsServerEvent, MAX_SCREENSHOT_BYTES,
};
use mchub_server::{build_router, config::Config, state::AppState};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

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

    fn db_path(&self) -> std::path::PathBuf {
        self._temp.path().join("data").join("mchub.sqlite")
    }
}

async fn spawn_mchub_with_config(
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

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir.clone());
    config.public_origin = Some(origin.clone());
    config.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = demo_mode;
    customize(&mut config, &dist_dir);

    let state = AppState::new(config).expect("init AppState");
    if demo_mode {
        state.db.seed_demo_data().expect("seed demo data");
    }

    let router = build_router(Arc::clone(&state));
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

async fn spawn_mchub(
    demo_mode: bool,
    jellyfin_url: Option<String>,
    jellyseerr_url: Option<String>,
) -> TestServer {
    spawn_mchub_with_config(demo_mode, |cfg, _| {
        cfg.jellyfin_url = jellyfin_url;
        cfg.jellyseerr_url = jellyseerr_url;
    })
    .await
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
    match next_ws_event(&mut ws_stream).await {
        WsServerEvent::Ready { .. } => {}
        other => panic!("expected Ready event, got {other:?}"),
    }
    ws_stream
}

fn test_http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build reqwest client")
}

fn extract_mchub_cookie(headers: &reqwest::header::HeaderMap) -> Option<String> {
    for val in headers.get_all(reqwest::header::SET_COOKIE) {
        if let Ok(s) = val.to_str() {
            if let Some(first) = s.split(';').next() {
                if first.trim_start().starts_with("mchub_session=") {
                    return Some(first.trim().to_string());
                }
            }
        }
    }
    None
}

async fn next_ws_event<S>(stream: &mut S) -> WsServerEvent
where
    S: futures::Stream<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for WebSocket event"),
            msg = stream.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(txt))) => {
                        return serde_json::from_str::<WsServerEvent>(&txt)
                            .unwrap_or_else(|e| panic!("invalid WsServerEvent '{txt}': {e}"));
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WebSocket frame: {other:?}"),
                }
            }
        }
    }
}

async fn wait_for_ws_event<S, F>(stream: &mut S, mut pred: F) -> WsServerEvent
where
    S: futures::Stream<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    F: FnMut(&WsServerEvent) -> bool,
{
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);

    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for matching WebSocket event"),
            msg = stream.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(txt))) => {
                        let ev = serde_json::from_str::<WsServerEvent>(&txt)
                            .unwrap_or_else(|e| panic!("invalid WsServerEvent '{txt}': {e}"));
                        if pred(&ev) {
                            return ev;
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WebSocket frame while waiting: {other:?}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn fail_closed_without_demo_or_jellyfin() {
    let srv = spawn_mchub(false, None, None).await;
    let client = test_http_client();

    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: "alex".to_string(),
            password: "demo".to_string(),
        })
        .send()
        .await
        .expect("send login request");

    assert_eq!(resp.status(), reqwest::StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn demo_auth_chat_threads_ws_and_issues_lifecycle() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();

    // 1. Login as non-admin demo user "alex"
    let login_resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: "alex".to_string(),
            password: "demo".to_string(),
        })
        .send()
        .await
        .expect("login as alex");

    assert_eq!(login_resp.status(), reqwest::StatusCode::OK);
    let set_cookie_raw = login_resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join("; ");
    assert!(set_cookie_raw.contains("mchub_session="));
    assert!(set_cookie_raw.to_ascii_lowercase().contains("httponly"));
    assert!(set_cookie_raw.to_ascii_lowercase().contains("samesite=lax"));

    let alex_cookie = extract_mchub_cookie(login_resp.headers()).expect("extract alex cookie");
    let alex_session: SessionResponse = login_resp.json().await.expect("parse alex session");
    assert_eq!(alex_session.user.username, "alex");
    assert!(!alex_session.user.is_admin);

    // 2. Fetch /api/hub/media/home
    let home_resp = client
        .get(srv.url("/api/hub/media/home"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("fetch media home");
    assert_eq!(home_resp.status(), reqwest::StatusCode::OK);
    let home: MediaHomeResponse = home_resp.json().await.expect("parse media home");
    assert!(home.jellyfin_online);
    assert!(!home.recent_movies.is_empty());
    assert!(!home.recent_shows.is_empty());

    // 3. Connect WebSocket with Cookie and matching Origin
    let mut ws_req = format!("ws://{}/api/hub/ws", srv.addr)
        .into_client_request()
        .expect("ws request");
    ws_req.headers_mut().insert(
        header::COOKIE,
        HeaderValue::from_str(&alex_cookie).expect("cookie header"),
    );
    ws_req.headers_mut().insert(
        header::ORIGIN,
        HeaderValue::from_str(&srv.origin).expect("origin header"),
    );
    let (mut ws_stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect WebSocket");

    match next_ws_event(&mut ws_stream).await {
        WsServerEvent::Ready { user, online } => {
            assert_eq!(user.username, "alex");
            assert!(online.iter().any(|u| u.username == "alex"));
        }
        other => panic!("expected Ready event, got {other:?}"),
    }

    // 4. Post top-level message in #tv and verify live WS broadcast
    let create_msg_resp = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Season 2 finale was wild!".to_string(),
            parent_id: None,
            thread_title: Some("Severance S2 Finale".to_string()),
            media_ref: None,
        })
        .send()
        .await
        .expect("post top-level message");
    assert_eq!(create_msg_resp.status(), reqwest::StatusCode::CREATED);
    let root_msg: ChatMessage = create_msg_resp.json().await.expect("parse root msg");
    assert_eq!(
        root_msg.thread_title.as_deref(),
        Some("Severance S2 Finale")
    );

    let ev = wait_for_ws_event(
        &mut ws_stream,
        |e| matches!(e, WsServerEvent::MessageCreated { message } if message.id == root_msg.id),
    )
    .await;
    assert!(matches!(ev, WsServerEvent::MessageCreated { .. }));

    // 5. Post reply in thread and fetch /thread
    let reply_resp = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Agreed, that hallway scene!".to_string(),
            parent_id: Some(root_msg.id.clone()),
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("post reply");
    assert_eq!(reply_resp.status(), reqwest::StatusCode::CREATED);
    let reply_msg: ChatMessage = reply_resp.json().await.expect("parse reply");

    wait_for_ws_event(
        &mut ws_stream,
        |e| matches!(e, WsServerEvent::MessageCreated { message } if message.id == reply_msg.id),
    )
    .await;

    let thread_resp = client
        .get(srv.url(&format!("/api/hub/chat/messages/{}/thread", root_msg.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("get thread");
    assert_eq!(thread_resp.status(), reqwest::StatusCode::OK);
    let thread: ThreadResponse = thread_resp.json().await.expect("parse thread");
    assert_eq!(thread.root.id, root_msg.id);
    assert_eq!(thread.replies.len(), 1);
    assert_eq!(thread.replies[0].id, reply_msg.id);

    // 6. Non-admin cannot pin (403)
    let forbid_pin = client
        .patch(srv.url(&format!("/api/hub/chat/messages/{}/pin", root_msg.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&PinMessageRequest { pinned: true })
        .send()
        .await
        .expect("attempt non-admin pin");
    assert_eq!(forbid_pin.status(), reqwest::StatusCode::FORBIDDEN);

    // 7. Edit root message and verify WS MessageUpdated
    let edit_resp = client
        .patch(srv.url(&format!("/api/hub/chat/messages/{}", root_msg.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&EditMessageRequest {
            body: "Season 2 finale was incredible!".to_string(),
        })
        .send()
        .await
        .expect("edit message");
    assert_eq!(edit_resp.status(), reqwest::StatusCode::OK);
    let edited_msg: ChatMessage = edit_resp.json().await.expect("parse edited msg");
    assert!(edited_msg.edited_at.is_some());

    wait_for_ws_event(&mut ws_stream, |e| {
        matches!(e, WsServerEvent::MessageUpdated { message } if message.id == root_msg.id && message.edited_at.is_some())
    })
    .await;

    // 8. Post transient message and delete it, verifying WS MessageDeleted
    let transient_resp = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Delete me".to_string(),
            parent_id: None,
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("post transient msg");
    assert_eq!(transient_resp.status(), reqwest::StatusCode::CREATED);
    let transient_msg: ChatMessage = transient_resp.json().await.expect("parse transient msg");

    let del_resp = client
        .delete(srv.url(&format!("/api/hub/chat/messages/{}", transient_msg.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("delete transient msg");
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);

    wait_for_ws_event(
        &mut ws_stream,
        |e| matches!(e, WsServerEvent::MessageDeleted { id, .. } if id == &transient_msg.id),
    )
    .await;

    // 9. Issue lifecycle: create with auto-derived summary, toggle vote, comment
    let issue_resp = client
        .post(srv.url("/api/hub/issues"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: Some("tvOS 18".to_string()),
            media_kind: MediaKind::Series,
            media_item_id: Some("demo-show-1".to_string()),
            media_title: "Severance".to_string(),
            media_detail: Some("S02E01".to_string()),
            symptom: Some("Won't play".to_string()),
            summary: None,
            description: "Spinning wheel forever on Apple TV 4K".to_string(),
            severity: IssueSeverity::High,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue");
    assert_eq!(issue_resp.status(), reqwest::StatusCode::CREATED);
    let created_issue: IssueSummary = issue_resp.json().await.expect("parse created issue");
    assert_eq!(
        created_issue.summary,
        derive_issue_summary("Severance", Some("Won't play"), Platform::AppleTv)
    );

    let vote_up_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", created_issue.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("vote up");
    assert_eq!(vote_up_resp.status(), reqwest::StatusCode::OK);
    let vote_up: VoteResponse = vote_up_resp.json().await.expect("parse vote up");
    assert!(vote_up.viewer_voted);
    assert_eq!(vote_up.vote_count, 1);

    let vote_down_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", created_issue.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("vote down");
    assert_eq!(vote_down_resp.status(), reqwest::StatusCode::OK);
    let vote_down: VoteResponse = vote_down_resp.json().await.expect("parse vote down");
    assert!(!vote_down.viewer_voted);
    assert_eq!(vote_down.vote_count, 0);

    let comment_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", created_issue.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Happens only with HDR10+ enabled.".to_string(),
        })
        .send()
        .await
        .expect("comment on issue");
    assert_eq!(comment_resp.status(), reqwest::StatusCode::CREATED);
    let comment: IssueComment = comment_resp.json().await.expect("parse comment");
    assert!(!comment.is_status_note);

    // 10. Login as admin to pin message & triage issue
    let admin_login = client
        .post(srv.url("/api/hub/auth/login"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: "admin".to_string(),
            password: "admin".to_string(),
        })
        .send()
        .await
        .expect("login as admin");
    assert_eq!(admin_login.status(), reqwest::StatusCode::OK);
    let admin_cookie = extract_mchub_cookie(admin_login.headers()).expect("extract admin cookie");

    let admin_pin = client
        .patch(srv.url(&format!("/api/hub/chat/messages/{}/pin", root_msg.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&PinMessageRequest { pinned: true })
        .send()
        .await
        .expect("admin pin");
    assert_eq!(admin_pin.status(), reqwest::StatusCode::OK);
    let pinned_msg: ChatMessage = admin_pin.json().await.expect("parse pinned msg");
    assert!(pinned_msg.pinned);

    let triage_resp = client
        .patch(srv.url(&format!("/api/hub/issues/{}", created_issue.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateIssueRequest {
            status: Some(IssueStatus::Investigating),
            severity: None,
            admin_note: Some("Checking transcoder logs".to_string()),
        })
        .send()
        .await
        .expect("admin triage issue");
    assert_eq!(triage_resp.status(), reqwest::StatusCode::OK);
    let triaged: IssueSummary = triage_resp.json().await.expect("parse triaged issue");
    assert_eq!(triaged.status, IssueStatus::Investigating);
    assert_eq!(
        triaged.admin_note.as_deref(),
        Some("Checking transcoder logs")
    );

    let detail_resp = client
        .get(srv.url(&format!("/api/hub/issues/{}", created_issue.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("fetch issue detail");
    assert_eq!(detail_resp.status(), reqwest::StatusCode::OK);
    let detail: IssueDetailResponse = detail_resp.json().await.expect("parse issue detail");
    assert!(detail.comments.iter().any(|c| c.is_status_note));

    // 11. Cross-origin CSRF mutation must be rejected with 403
    let csrf_resp = client
        .post(srv.url("/api/hub/issues"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, "https://evil.example")
        .json(&CreateIssueRequest {
            platform: Platform::Web,
            platform_details: None,
            media_kind: MediaKind::Movie,
            media_item_id: None,
            media_title: "Evil".to_string(),
            media_detail: None,
            symptom: None,
            summary: None,
            description: "Cross-origin test".to_string(),
            severity: IssueSeverity::Low,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("send cross-origin mutation");
    assert_eq!(csrf_resp.status(), reqwest::StatusCode::FORBIDDEN);
}

#[derive(Clone, Default)]
struct MockSeerrState {
    recorded_cookies: Arc<Mutex<Vec<(String, String)>>>,
    legacy_proxy_hits: Arc<std::sync::atomic::AtomicUsize>,
}

async fn spawn_mock_jellyfin() -> String {
    let app = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|| async {
                Json(serde_json::json!({
                    "User": {
                        "Id": "jf-user-1",
                        "Name": "Sam",
                        "Policy": { "IsAdministrator": false },
                        "PrimaryImageTag": "tag1"
                    },
                    "AccessToken": "jf-secret-token"
                }))
            }),
        )
        .route(
            "/System/Info/Public",
            get(|| async {
                Json(serde_json::json!({
                    "ServerName": "MockJF",
                    "Version": "10.9.11",
                    "Id": "srv-1"
                }))
            }),
        )
        .route(
            "/Users/{uid}/Items/Resume",
            get(|Path(_uid): Path<String>| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/Users/{uid}/Items",
            get(|Path(_uid): Path<String>| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/Items/Counts",
            get(|| async {
                Json(serde_json::json!({
                    "MovieCount": 12,
                    "SeriesCount": 4,
                    "EpisodeCount": 30
                }))
            }),
        )
        .route(
            "/LiveTv/Channels",
            get(|| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/Items/{id}/Images/Primary",
            get(|Path(_id): Path<String>| async {
                const PNG_1X1: &[u8] = &[
                    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49,
                    0x48, 0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06,
                    0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44,
                    0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D,
                    0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42,
                    0x60, 0x82,
                ];
                ([(header::CONTENT_TYPE, "image/png")], PNG_1X1)
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock jellyfin");
    let addr = listener.local_addr().expect("mock jf addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve mock jf");
    });
    format!("http://{addr}")
}

async fn spawn_mock_jellyseerr() -> (String, MockSeerrState) {
    use std::sync::atomic::Ordering;

    let state = MockSeerrState::default();
    let st_root = state.clone();
    let st_me = state.clone();
    let st_quota = state.clone();
    let st_count = state.clone();
    let st_trending = state.clone();

    let app = Router::new()
        .route(
            "/api/v1/auth/jellyfin",
            post(|| async {
                let mut resp = Json(serde_json::json!({
                    "id": 1,
                    "jellyfinUsername": "Sam",
                    "email": "sam@example.com",
                    "permissions": 32
                }))
                .into_response();
                resp.headers_mut().insert(
                    header::SET_COOKIE,
                    HeaderValue::from_static("connect.sid=initial_sid; Path=/; HttpOnly"),
                );
                resp
            }),
        )
        .route(
            "/api/v1/status",
            get(|| async { Json(serde_json::json!({ "version": "3.0.0" })) }),
        )
        .route(
            "/api/v1/settings/public",
            get(|| async {
                Json(serde_json::json!({
                    "initialized": true,
                    "movie4kEnabled": true,
                    "series4kEnabled": true,
                    "partialRequestsEnabled": true
                }))
            }),
        )
        .route(
            "/api/v1/auth/me",
            get(move |headers: HeaderMap| {
                let st = st_me.clone();
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    st.recorded_cookies
                        .lock()
                        .unwrap()
                        .push(("/api/v1/auth/me".to_string(), cookie.clone()));

                    if cookie.contains("mchub_session") {
                        return (StatusCode::BAD_REQUEST, "leaked mchub_session").into_response();
                    }
                    if !cookie.contains("connect.sid=initial_sid")
                        && !cookie.contains("connect.sid=rotated_sid")
                    {
                        return (StatusCode::UNAUTHORIZED, "missing connect.sid").into_response();
                    }

                    let mut resp = Json(serde_json::json!({
                        "id": 1,
                        "jellyfinUsername": "Sam",
                        "email": "sam@example.com",
                        "permissions": 32
                    }))
                    .into_response();
                    if cookie.contains("connect.sid=initial_sid") {
                        resp.headers_mut().insert(
                            header::SET_COOKIE,
                            HeaderValue::from_static("connect.sid=rotated_sid; Path=/; HttpOnly"),
                        );
                    }
                    resp
                }
            }),
        )
        .route(
            "/api/v1/user/1/quota",
            get(move |headers: HeaderMap| {
                let st = st_quota.clone();
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    st.recorded_cookies
                        .lock()
                        .unwrap()
                        .push(("/api/v1/user/1/quota".to_string(), cookie.clone()));
                    if cookie.contains("mchub_session") {
                        return (StatusCode::BAD_REQUEST, "leaked mchub_session").into_response();
                    }
                    Json(serde_json::json!({
                        "movie": { "days": 7, "limit": 5, "used": 0, "remaining": 5, "restricted": false },
                        "tv": { "days": 7, "limit": 5, "used": 0, "remaining": 5, "restricted": false }
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v1/request/count",
            get(move |headers: HeaderMap| {
                let st = st_count.clone();
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    st.recorded_cookies
                        .lock()
                        .unwrap()
                        .push(("/api/v1/request/count".to_string(), cookie.clone()));
                    if cookie.contains("mchub_session") {
                        return (StatusCode::BAD_REQUEST, "leaked mchub_session").into_response();
                    }
                    Json(serde_json::json!({
                        "total": 0,
                        "pending": 0,
                        "approved": 0,
                        "processing": 0,
                        "available": 0,
                        "declined": 0,
                        "failed": 0,
                        "completed": 0
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/api/v1/discover/trending",
            get(move |headers: HeaderMap| {
                let st = st_trending.clone();
                async move {
                    let cookie = headers
                        .get(header::COOKIE)
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    st.recorded_cookies
                        .lock()
                        .unwrap()
                        .push(("/api/v1/discover/trending".to_string(), cookie.clone()));
                    if cookie.contains("mchub_session") {
                        return (StatusCode::BAD_REQUEST, "leaked mchub_session").into_response();
                    }
                    if !cookie.contains("connect.sid=rotated_sid") {
                        return (StatusCode::UNAUTHORIZED, "missing rotated_sid").into_response();
                    }
                    Json(serde_json::json!({
                        "page": 1,
                        "totalPages": 1,
                        "totalResults": 1,
                        "results": [
                            {
                                "id": 693134,
                                "mediaType": "movie",
                                "title": "Dune: Part Two",
                                "overview": "Paul Atreides unites with the Fremen.",
                                "releaseDate": "2024-02-27",
                                "posterPath": "/dune2.jpg"
                            }
                        ]
                    }))
                    .into_response()
                }
            }),
        )
        .route(
            "/",
            get(move || {
                let st = st_root.clone();
                async move {
                    st.legacy_proxy_hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, "unexpected legacy proxy hit")
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock jellyseerr");
    let addr = listener.local_addr().expect("mock seerr addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve mock seerr");
    });
    (format!("http://{addr}"), state)
}

#[tokio::test]
async fn live_mock_jellyfin_and_jellyseerr_sso_native_requests() {
    use std::sync::atomic::Ordering;

    let jf_url = spawn_mock_jellyfin().await;
    let (seerr_url, seerr_state) = spawn_mock_jellyseerr().await;
    let srv = spawn_mchub(false, Some(jf_url), Some(seerr_url)).await;
    let client = test_http_client();

    // 1. Login to McHub -> triggers Jellyfin auth + automatic Seerr SSO
    let login_resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: "Sam".to_string(),
            password: "secret".to_string(),
        })
        .send()
        .await
        .expect("login Sam");

    assert_eq!(login_resp.status(), reqwest::StatusCode::OK);
    let mchub_cookie = extract_mchub_cookie(login_resp.headers()).expect("extract mchub cookie");
    let session: SessionResponse = login_resp.json().await.expect("parse Sam session");
    assert!(session.seerr.connected);
    assert_eq!(session.seerr.username.as_deref(), Some("Sam"));

    // 2. Native Requests bootstrap: verify strict CSP (frame-src 'none'), X-Frame-Options: DENY,
    //    no upstream Set-Cookie leakage, and cookie rotation capture on /api/v1/auth/me.
    let boot_resp = client
        .get(srv.url(requests_paths::bootstrap()))
        .header(reqwest::header::COOKIE, &mchub_cookie)
        .send()
        .await
        .expect("GET /api/hub/requests/bootstrap");

    assert_eq!(boot_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        boot_resp
            .headers()
            .get(reqwest::header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    let csp = boot_resp
        .headers()
        .get(reqwest::header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .expect("CSP header");
    assert!(
        csp.contains("frame-src 'none'"),
        "expected frame-src 'none' in CSP, got: {csp}"
    );
    assert!(
        csp.contains("frame-ancestors 'none'"),
        "expected frame-ancestors 'none' in CSP, got: {csp}"
    );

    // Upstream Set-Cookie (connect.sid) must NEVER leak to McHub origin
    let leaked_set_cookies: Vec<_> = boot_resp
        .headers()
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect();
    assert!(
        leaked_set_cookies
            .iter()
            .all(|c| !c.contains("connect.sid")),
        "upstream Set-Cookie leaked: {leaked_set_cookies:?}"
    );

    let boot: RequestBootstrapResponse = boot_resp.json().await.expect("parse bootstrap");
    assert!(boot.status.connected);
    assert_eq!(boot.seerr_user_id, Some(1));
    assert!(boot.features.movie_4k_enabled);
    assert!(boot.capabilities.can_request_movie);

    // 3. Subsequent native Requests discover call must send rotated_sid (and verify=true also works)
    let trend_resp = client
        .get(srv.url(&requests_paths::discover_section(
            DiscoverSection::Trending,
            1,
        )))
        .header(reqwest::header::COOKIE, &mchub_cookie)
        .send()
        .await
        .expect("GET discover trending");
    assert_eq!(trend_resp.status(), reqwest::StatusCode::OK);
    let trending: RequestsPagedTitles = trend_resp.json().await.expect("parse trending");
    assert_eq!(trending.results.len(), 1);
    assert_eq!(trending.results[0].title, "Dune: Part Two");
    let poster_url = trending.results[0]
        .poster_url
        .as_deref()
        .expect("poster_url mapped");
    assert!(
        poster_url.starts_with("/api/hub/requests/image/") && poster_url.ends_with("/dune2.jpg"),
        "expected same-origin TMDB image proxy URL for dune2.jpg, got: {poster_url}"
    );

    let status_verify_resp = client
        .get(srv.url("/api/hub/seerr/status?verify=true"))
        .header(reqwest::header::COOKIE, &mchub_cookie)
        .send()
        .await
        .expect("verify seerr status");
    assert_eq!(status_verify_resp.status(), reqwest::StatusCode::OK);

    let recorded = seerr_state.recorded_cookies.lock().unwrap().clone();
    assert!(recorded
        .iter()
        .any(|(path, c)| path == "/api/v1/auth/me" && c.contains("connect.sid=initial_sid")));
    assert!(recorded
        .iter()
        .any(|(path, c)| path == "/api/v1/discover/trending"
            && c.contains("connect.sid=rotated_sid")));
    assert!(recorded.iter().all(|(_, c)| !c.contains("mchub_session")));

    // 4. Legacy /seerr-proxy/ is removed (never proxies upstream) and raw traversal paths still 400.
    let legacy_resp = client
        .get(srv.url("/seerr-proxy/"))
        .header(reqwest::header::COOKIE, &mchub_cookie)
        .send()
        .await
        .expect("GET removed /seerr-proxy/");
    assert_eq!(
        legacy_resp
            .headers()
            .get(reqwest::header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("DENY")
    );
    assert_eq!(
        seerr_state.legacy_proxy_hits.load(Ordering::SeqCst),
        0,
        "/seerr-proxy/ must not proxy to Seerr"
    );

    for bad_path in ["/seerr-proxy/..%2fetc/passwd", "/seerr-proxy/%2e%2e/secret"] {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(srv.addr)
            .await
            .expect("connect raw socket");
        let raw_req = format!(
            "GET {bad_path} HTTP/1.1\r\nHost: {}\r\nCookie: {mchub_cookie}\r\nConnection: close\r\n\r\n",
            srv.addr
        );
        stream
            .write_all(raw_req.as_bytes())
            .await
            .expect("write raw req");
        let mut buf = vec![0u8; 512];
        let n = stream.read(&mut buf).await.expect("read raw resp");
        let head = String::from_utf8_lossy(&buf[..n]);
        assert!(
            head.starts_with("HTTP/1.1 400 "),
            "expected 400 for {bad_path}, got: {head}"
        );
    }
}

#[tokio::test]
async fn quick_connect_demo_and_upstream() {
    let client = test_http_client();

    // 1. Demo mode Quick Connect
    let demo_srv = spawn_mchub(true, None, None).await;
    let (alex_cookie, _) = login_user(&client, &demo_srv, "alex", "demo").await;

    let st_resp = client
        .get(demo_srv.url("/api/hub/jellyfin/quick-connect/status"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("demo quick connect status");
    assert_eq!(st_resp.status(), StatusCode::OK);
    let st: QuickConnectStatus = st_resp.json().await.expect("parse quick connect status");
    assert!(st.enabled);
    assert!(st.demo_mode);
    assert!(st.message.is_none());

    let ok_resp = client
        .post(demo_srv.url("/api/hub/jellyfin/quick-connect/authorize"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &demo_srv.origin)
        .json(&QuickConnectAuthorizeRequest {
            code: "123456".to_string(),
        })
        .send()
        .await
        .expect("authorize demo 123456");
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let ok_body: QuickConnectAuthorizeResponse = ok_resp.json().await.expect("parse qc auth resp");
    assert!(ok_body.authorized);

    let expired_resp = client
        .post(demo_srv.url("/api/hub/jellyfin/quick-connect/authorize"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &demo_srv.origin)
        .json(&QuickConnectAuthorizeRequest {
            code: "000000".to_string(),
        })
        .send()
        .await
        .expect("authorize demo 000000");
    assert_eq!(expired_resp.status(), StatusCode::NOT_FOUND);

    let bad_resp = client
        .post(demo_srv.url("/api/hub/jellyfin/quick-connect/authorize"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &demo_srv.origin)
        .json(&QuickConnectAuthorizeRequest {
            code: "abc".to_string(),
        })
        .send()
        .await
        .expect("authorize bad code");
    assert_eq!(bad_resp.status(), StatusCode::BAD_REQUEST);

    // 2. Mock upstream Jellyfin Quick Connect
    let recorded: Arc<Mutex<Vec<(String, String)>>> = Arc::new(Mutex::new(Vec::new()));
    let rec_clone = recorded.clone();
    let mock_jf = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|| async {
                Json(serde_json::json!({
                    "User": {
                        "Id": "jf-qc-user",
                        "Name": "Sam",
                        "Policy": { "IsAdministrator": false }
                    },
                    "AccessToken": "jf-qc-token"
                }))
            }),
        )
        .route("/QuickConnect/Enabled", get(|| async { Json(true) }))
        .route(
            "/QuickConnect/Authorize",
            post(
                move |headers: HeaderMap, Query(params): Query<HashMap<String, String>>| {
                    let rec = rec_clone.clone();
                    async move {
                        let code = params.get("code").cloned().unwrap_or_default();
                        let emby_auth = headers
                            .get("x-emby-authorization")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        rec.lock().unwrap().push((code.clone(), emby_auth.clone()));
                        if !emby_auth.contains("Token=\"jf-qc-token\"") {
                            return StatusCode::UNAUTHORIZED;
                        }
                        if code == "654321" {
                            StatusCode::NO_CONTENT
                        } else {
                            StatusCode::NOT_FOUND
                        }
                    }
                },
            ),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock qc jf");
    let jf_addr = listener.local_addr().expect("mock qc addr");
    tokio::spawn(async move {
        axum::serve(listener, mock_jf).await.expect("serve mock qc");
    });

    let up_srv = spawn_mchub(false, Some(format!("http://{jf_addr}")), None).await;
    let (sam_cookie, _) = login_user(&client, &up_srv, "Sam", "pw").await;

    let up_st: QuickConnectStatus = client
        .get(up_srv.url("/api/hub/jellyfin/quick-connect/status"))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("upstream qc status")
        .json()
        .await
        .expect("parse upstream qc status");
    assert!(up_st.enabled);
    assert!(!up_st.demo_mode);

    let up_ok = client
        .post(up_srv.url("/api/hub/jellyfin/quick-connect/authorize"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &up_srv.origin)
        .json(&QuickConnectAuthorizeRequest {
            code: "654321".to_string(),
        })
        .send()
        .await
        .expect("upstream authorize 654321");
    assert_eq!(up_ok.status(), StatusCode::OK);
    let up_ok_body: QuickConnectAuthorizeResponse =
        up_ok.json().await.expect("parse upstream ok body");
    assert!(up_ok_body.authorized);

    let up_404 = client
        .post(up_srv.url("/api/hub/jellyfin/quick-connect/authorize"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &up_srv.origin)
        .json(&QuickConnectAuthorizeRequest {
            code: "999999".to_string(),
        })
        .send()
        .await
        .expect("upstream authorize 999999");
    assert_eq!(up_404.status(), StatusCode::NOT_FOUND);

    let calls = recorded.lock().unwrap().clone();
    assert!(calls
        .iter()
        .any(|(code, h)| code == "654321" && h.contains("Token=\"jf-qc-token\"")));
}

#[tokio::test]
async fn announcements_lifecycle_permissions_ws_and_dismissal() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;
    let mut alex_ws = connect_ws(&srv, &alex_cookie).await;

    // Non-admin cannot create announcement
    let forbid_create = client
        .post(srv.url("/api/hub/announcements"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateAnnouncementRequest {
            title: "Unauthorized banner".to_string(),
            body: None,
            tone: AnnouncementTone::Info,
            expires_in_hours: None,
        })
        .send()
        .await
        .expect("non-admin post announcement");
    assert_eq!(forbid_create.status(), StatusCode::FORBIDDEN);

    // Admin posts announcement -> 201 + live WS broadcast
    let create_resp = client
        .post(srv.url("/api/hub/announcements"))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateAnnouncementRequest {
            title: "Server reboot tonight 2:00 AM".to_string(),
            body: Some("Expected downtime: 15 minutes.".to_string()),
            tone: AnnouncementTone::Warn,
            expires_in_hours: Some(6),
        })
        .send()
        .await
        .expect("admin post announcement");
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: Announcement = create_resp.json().await.expect("parse announcement");
    assert_eq!(created.tone, AnnouncementTone::Warn);
    assert!(created.expires_at.is_some());

    let ev = wait_for_ws_event(
        &mut alex_ws,
        |e| matches!(e, WsServerEvent::AnnouncementCreated { announcement } if announcement.id == created.id),
    )
    .await;
    assert!(matches!(ev, WsServerEvent::AnnouncementCreated { .. }));

    // Dismissing hides per user without affecting admin
    let dismiss_resp = client
        .post(srv.url(&format!("/api/hub/announcements/{}/dismiss", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("dismiss announcement");
    assert_eq!(dismiss_resp.status(), StatusCode::OK);

    let alex_list: AnnouncementsResponse = client
        .get(srv.url("/api/hub/announcements"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("alex list announcements")
        .json()
        .await
        .expect("parse alex announcements");
    let alex_row = alex_list
        .announcements
        .iter()
        .find(|a| a.id == created.id)
        .expect("created banner present for alex");
    assert!(alex_row.dismissed);

    let admin_list: AnnouncementsResponse = client
        .get(srv.url("/api/hub/announcements"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin list announcements")
        .json()
        .await
        .expect("parse admin announcements");
    let admin_row = admin_list
        .announcements
        .iter()
        .find(|a| a.id == created.id)
        .expect("created banner present for admin");
    assert!(!admin_row.dismissed);

    // Non-admin cannot delete; admin deletes -> WS AnnouncementRemoved
    let forbid_del = client
        .delete(srv.url(&format!("/api/hub/announcements/{}", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("non-admin delete announcement");
    assert_eq!(forbid_del.status(), StatusCode::FORBIDDEN);

    let del_resp = client
        .delete(srv.url(&format!("/api/hub/announcements/{}", created.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("admin delete announcement");
    assert_eq!(del_resp.status(), StatusCode::OK);

    wait_for_ws_event(
        &mut alex_ws,
        |e| matches!(e, WsServerEvent::AnnouncementRemoved { id } if id == &created.id),
    )
    .await;

    let after_del: AnnouncementsResponse = client
        .get(srv.url("/api/hub/announcements"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("list announcements after delete")
        .json()
        .await
        .expect("parse after delete");
    assert!(after_del.announcements.iter().all(|a| a.id != created.id));
}

#[tokio::test]
async fn notifications_mentions_thread_replies_issue_watchers_and_seerr_webhook() {
    let client = test_http_client();

    // Verify fail-closed 503 when MCHUB_SEERR_WEBHOOK_SECRET is unset
    let unconfigured_srv = spawn_mchub(true, None, None).await;
    let webhook_503 = client
        .post(unconfigured_srv.url("/api/hub/webhooks/seerr"))
        .json(&serde_json::json!({ "subject": "Test" }))
        .send()
        .await
        .expect("unconfigured webhook request");
    assert_eq!(webhook_503.status(), StatusCode::SERVICE_UNAVAILABLE);

    // Configured server
    let srv = spawn_mchub_with_config(true, |cfg, _| {
        cfg.seerr_webhook_secret = Some("hook-secret-123".to_string());
    })
    .await;

    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &srv, "sam", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    let mut alex_ws = connect_ws(&srv, &alex_cookie).await;
    let mut sam_ws = connect_ws(&srv, &sam_cookie).await;

    // 1. @mention by admin targets alex privately
    let root_resp = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Hey @alex check out the new encode!".to_string(),
            parent_id: None,
            thread_title: Some("Audio Upgrade".to_string()),
            media_ref: None,
        })
        .send()
        .await
        .expect("post mention msg");
    assert_eq!(root_resp.status(), StatusCode::CREATED);
    let root_msg: ChatMessage = root_resp.json().await.expect("parse mention root");

    let mention_ev = wait_for_ws_event(
        &mut alex_ws,
        |e| matches!(e, WsServerEvent::NotificationCreated { notification } if notification.kind == NotificationKind::Mention),
    )
    .await;
    let mention_notif_id = match mention_ev {
        WsServerEvent::NotificationCreated { notification } => {
            assert!(notification.link_path.contains("/discuss?channel=tv"));
            notification.id
        }
        other => unreachable!("{other:?}"),
    };

    // Sam must NOT receive alex's targeted NotificationCreated over WS
    let sam_drain = tokio::time::timeout(Duration::from_millis(250), async {
        while let Some(Ok(WsMsg::Text(txt))) = sam_ws.next().await {
            let parsed: WsServerEvent = serde_json::from_str(&txt).expect("parse sam ws");
            assert!(
                !matches!(parsed, WsServerEvent::NotificationCreated { .. }),
                "targeted notification leaked to non-recipient sam: {parsed:?}"
            );
        }
    })
    .await;
    assert!(
        sam_drain.is_err(),
        "sam WS closed unexpectedly while draining"
    );

    // 2. Sam replies in thread -> admin receives ThreadReply notification
    let reply_resp = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Sounds awesome on Atmos!".to_string(),
            parent_id: Some(root_msg.id.clone()),
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("sam reply");
    assert_eq!(reply_resp.status(), StatusCode::CREATED);

    let admin_notifs: NotificationsResponse = client
        .get(srv.url("/api/hub/notifications"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin notifications")
        .json()
        .await
        .expect("parse admin notifications");
    assert!(admin_notifs.notifications.iter().any(|n| {
        n.kind == NotificationKind::ThreadReply
            && n.link_path == format!("/discuss?channel=tv&thread={}", root_msg.id)
    }));

    // 3. Issue watchers: alex creates, sam votes "Me too", admin triages & comments
    let issue_resp = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: None,
            media_title: "Andor".to_string(),
            media_detail: None,
            symptom: None,
            summary: Some("Audio desync on episode 4".to_string()),
            description: "Drifts after 10 minutes".to_string(),
            severity: IssueSeverity::High,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("alex create issue");
    assert_eq!(issue_resp.status(), StatusCode::CREATED);
    let issue: IssueSummary = issue_resp.json().await.expect("parse issue");

    let vote_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", issue.id)))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("sam vote issue");
    assert_eq!(vote_resp.status(), StatusCode::OK);
    let _vote_body: VoteResponse = vote_resp.json().await.expect("parse vote");

    let triage = client
        .patch(srv.url(&format!("/api/hub/issues/{}", issue.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateIssueRequest {
            status: Some(IssueStatus::Investigating),
            severity: None,
            admin_note: Some("Re-muxing track".to_string()),
        })
        .send()
        .await
        .expect("admin triage issue");
    assert_eq!(triage.status(), StatusCode::OK);

    let comment_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", issue.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Fixed audio offset, please re-test.".to_string(),
        })
        .send()
        .await
        .expect("admin comment issue");
    assert_eq!(comment_resp.status(), StatusCode::CREATED);
    let _comment: IssueComment = comment_resp.json().await.expect("parse comment");

    let expected_issue_link = format!("/issues?id={}", issue.id);
    for cookie in [&alex_cookie, &sam_cookie] {
        let res: NotificationsResponse = client
            .get(srv.url("/api/hub/notifications"))
            .header(header::COOKIE, cookie)
            .send()
            .await
            .expect("watcher notifications")
            .json()
            .await
            .expect("parse watcher notifications");
        assert!(res.notifications.iter().any(|n| {
            n.kind == NotificationKind::IssueStatus && n.link_path == expected_issue_link
        }));
        assert!(res.notifications.iter().any(|n| {
            n.kind == NotificationKind::IssueComment && n.link_path == expected_issue_link
        }));
    }

    // 4. Seerr webhook: auth failures (401), Bearer secret -> alex "/", X-McHub-Webhook-Secret -> sam "/requests"
    let no_auth = client
        .post(srv.url("/api/hub/webhooks/seerr"))
        .json(&serde_json::json!({ "subject": "No Secret" }))
        .send()
        .await
        .expect("webhook missing auth");
    assert_eq!(no_auth.status(), StatusCode::UNAUTHORIZED);

    let bad_auth = client
        .post(srv.url("/api/hub/webhooks/seerr"))
        .header(header::AUTHORIZATION, "Bearer wrong-secret")
        .json(&serde_json::json!({ "subject": "Wrong Secret" }))
        .send()
        .await
        .expect("webhook wrong auth");
    assert_eq!(bad_auth.status(), StatusCode::UNAUTHORIZED);

    let seerr_avail = client
        .post(srv.url("/api/hub/webhooks/seerr"))
        .header(header::AUTHORIZATION, "Bearer hook-secret-123")
        .json(&serde_json::json!({
            "notification_type": "MEDIA_AVAILABLE",
            "subject": "Dune: Part Two is now available",
            "message": "Added to 4K Movies",
            "request": { "requestedBy_username": "alex" }
        }))
        .send()
        .await
        .expect("valid bearer seerr webhook");
    assert_eq!(seerr_avail.status(), StatusCode::OK);

    wait_for_ws_event(
        &mut alex_ws,
        |e| matches!(e, WsServerEvent::NotificationCreated { notification } if notification.kind == NotificationKind::SeerrAvailable && notification.link_path == "/"),
    )
    .await;

    let seerr_approved = client
        .post(srv.url("/api/hub/webhooks/seerr"))
        .header("X-McHub-Webhook-Secret", "hook-secret-123")
        .json(&serde_json::json!({
            "notification_type": "MEDIA_APPROVED",
            "subject": "Severance approved",
            "request": { "requestedBy_username": "sam" }
        }))
        .send()
        .await
        .expect("valid header seerr webhook");
    assert_eq!(seerr_approved.status(), StatusCode::OK);

    let sam_notifs: NotificationsResponse = client
        .get(srv.url("/api/hub/notifications"))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("sam notifications")
        .json()
        .await
        .expect("parse sam notifications");
    assert!(sam_notifs
        .notifications
        .iter()
        .any(|n| { n.kind == NotificationKind::SeerrAvailable && n.link_path == "/requests" }));

    // 5. Mark single read and read-all
    let before_read: NotificationsResponse = client
        .get(srv.url("/api/hub/notifications"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("alex notifications before read")
        .json()
        .await
        .expect("parse before read");
    assert!(before_read.unread_count >= 2);

    let one_read: NotificationReadResponse = client
        .post(srv.url(&format!("/api/hub/notifications/{mention_notif_id}/read")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("mark one notification read")
        .json()
        .await
        .expect("parse one read");
    assert!(one_read.ok);
    assert_eq!(one_read.unread_count, before_read.unread_count - 1);

    wait_for_ws_event(
        &mut alex_ws,
        |e| matches!(e, WsServerEvent::NotificationsRead { id: Some(nid), unread_count } if nid == &mention_notif_id && *unread_count == one_read.unread_count),
    )
    .await;

    let all_read: NotificationReadResponse = client
        .post(srv.url("/api/hub/notifications/read-all"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("mark all read")
        .json()
        .await
        .expect("parse read all");
    assert!(all_read.ok);
    assert_eq!(all_read.unread_count, 0);

    wait_for_ws_event(&mut alex_ws, |e| {
        matches!(
            e,
            WsServerEvent::NotificationsRead {
                id: None,
                unread_count: 0
            }
        )
    })
    .await;
}

#[tokio::test]
async fn chat_reactions_and_persistent_unread_state() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &srv, "sam", "demo").await;
    let mut alex_ws = connect_ws(&srv, &alex_cookie).await;

    // /api/hub/chat/users returns members for @mention autocomplete
    let users: Vec<UserSummary> = client
        .get(srv.url("/api/hub/chat/users"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("get chat users")
        .json()
        .await
        .expect("parse chat users");
    assert!(users.iter().any(|u| u.username == "alex"));
    assert!(users.iter().any(|u| u.username == "sam"));

    // Baseline: mark #movies read for alex
    let baseline: MarkChannelReadResponse = client
        .post(srv.url("/api/hub/chat/channels/movies/read"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&MarkChannelReadRequest {
            last_read_message_id: None,
        })
        .send()
        .await
        .expect("mark movies read baseline")
        .json()
        .await
        .expect("parse baseline read");
    assert_eq!(baseline.unread_count, 0);

    wait_for_ws_event(
        &mut alex_ws,
        |e| matches!(e, WsServerEvent::ChannelReadUpdated { channel_slug, unread_count: 0, .. } if channel_slug == "movies"),
    )
    .await;

    // Sam posts m1 -> alex has 1 unread in #movies
    let m1: ChatMessage = client
        .post(srv.url("/api/hub/chat/channels/movies/messages"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Anyone watching the new sci-fi premiere tonight?".to_string(),
            parent_id: None,
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("sam post m1")
        .json()
        .await
        .expect("parse m1");

    let ch_after_m1: ChannelsResponse = client
        .get(srv.url("/api/hub/chat/channels"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("get channels after m1")
        .json()
        .await
        .expect("parse channels");
    let movies_ch = ch_after_m1
        .channels
        .iter()
        .find(|c| c.slug == "movies")
        .expect("movies channel");
    assert_eq!(movies_ch.unread_count, 1);

    // Alex marks m1 read -> persists across subsequent GET /channels
    let read_m1: MarkChannelReadResponse = client
        .post(srv.url("/api/hub/chat/channels/movies/read"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&MarkChannelReadRequest {
            last_read_message_id: Some(m1.id.clone()),
        })
        .send()
        .await
        .expect("mark m1 read")
        .json()
        .await
        .expect("parse read m1");
    assert_eq!(read_m1.unread_count, 0);
    assert_eq!(
        read_m1.last_read_message_id.as_deref(),
        Some(m1.id.as_str())
    );

    let ch_persisted: ChannelsResponse = client
        .get(srv.url("/api/hub/chat/channels"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("get channels persisted")
        .json()
        .await
        .expect("parse channels persisted");
    let movies_persisted = ch_persisted
        .channels
        .iter()
        .find(|c| c.slug == "movies")
        .expect("movies channel");
    assert_eq!(movies_persisted.unread_count, 0);
    assert_eq!(
        movies_persisted.last_read_message_id.as_deref(),
        Some(m1.id.as_str())
    );

    // Sam posts m2 -> unread returns to 1
    let m2: ChatMessage = client
        .post(srv.url("/api/hub/chat/channels/movies/messages"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "||Turns out the captain was an android|| wild twist!".to_string(),
            parent_id: None,
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("sam post m2")
        .json()
        .await
        .expect("parse m2");

    let ch_after_m2: ChannelsResponse = client
        .get(srv.url("/api/hub/chat/channels"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("get channels after m2")
        .json()
        .await
        .expect("parse channels after m2");
    assert_eq!(
        ch_after_m2
            .channels
            .iter()
            .find(|c| c.slug == "movies")
            .expect("movies")
            .unread_count,
        1
    );

    // Reactions toggle & invalid rejection
    let rx_add: MessageReactionsResponse = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", m2.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "fire".to_string(),
        })
        .send()
        .await
        .expect("alex add fire")
        .json()
        .await
        .expect("parse add fire");
    assert_eq!(rx_add.reactions.len(), 1);
    assert_eq!(rx_add.reactions[0].reaction, "fire");
    assert_eq!(rx_add.reactions[0].count, 1);
    assert!(rx_add.reactions[0].viewer_reacted);

    wait_for_ws_event(
        &mut alex_ws,
        |e| matches!(e, WsServerEvent::MessageReactionUpdated { message_id, reaction, count: 1, added: true, .. } if message_id == &m2.id && reaction == "fire"),
    )
    .await;

    let rx_sam: MessageReactionsResponse = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", m2.id)))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "fire".to_string(),
        })
        .send()
        .await
        .expect("sam add fire")
        .json()
        .await
        .expect("parse sam fire");
    assert_eq!(rx_sam.reactions[0].count, 2);
    assert!(rx_sam.reactions[0].viewer_reacted);

    let rx_remove: MessageReactionsResponse = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", m2.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "fire".to_string(),
        })
        .send()
        .await
        .expect("alex remove fire")
        .json()
        .await
        .expect("parse remove fire");
    assert_eq!(rx_remove.reactions[0].count, 1);
    assert!(!rx_remove.reactions[0].viewer_reacted);

    wait_for_ws_event(
        &mut alex_ws,
        |e| matches!(e, WsServerEvent::MessageReactionUpdated { message_id, reaction, count: 1, added: false, .. } if message_id == &m2.id && reaction == "fire"),
    )
    .await;

    let bad_rx = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", m2.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "unsupported".to_string(),
        })
        .send()
        .await
        .expect("invalid reaction");
    assert_eq!(bad_rx.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn upcoming_drops_live_tv_now_next_and_pwa_assets() {
    let client = test_http_client();

    // 1. Demo mode home + upcoming + PWA asset serving & CSP
    let demo_srv = spawn_mchub_with_config(true, |_cfg, dist_dir| {
        std::fs::write(
            dist_dir.join("manifest.webmanifest"),
            r#"{"name":"McHub","display":"standalone"}"#,
        )
        .expect("write test manifest");
        std::fs::write(
            dist_dir.join("sw.js"),
            "self.addEventListener('fetch', () => {});",
        )
        .expect("write test sw.js");
    })
    .await;
    let (alex_cookie, _) = login_user(&client, &demo_srv, "alex", "demo").await;

    let demo_home: MediaHomeResponse = client
        .get(demo_srv.url("/api/hub/media/home"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("demo media home")
        .json()
        .await
        .expect("parse demo home");
    assert!(!demo_home.upcoming_drops.is_empty());
    let demo_up_next: Vec<&str> = demo_home.up_next.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(
        demo_up_next,
        ["demo-ep-slowhorses-s4e2", "demo-ep-fallout-s1e2"]
    );
    assert!(demo_home
        .up_next
        .iter()
        .all(|ep| ep.kind == MediaKind::Episode
            && ep.played_percentage.is_none()
            && demo_home.continue_watching.iter().all(|cw| cw.id != ep.id)));
    assert!(demo_home.live_channels.iter().any(|c| {
        c.current_program_start.is_some()
            && c.current_program_end.is_some()
            && c.next_program.is_some()
            && c.next_program_start.is_some()
    }));

    let demo_upcoming: Vec<UpcomingDrop> = client
        .get(demo_srv.url("/api/hub/media/upcoming"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("demo upcoming")
        .json()
        .await
        .expect("parse demo upcoming");
    assert!(!demo_upcoming.is_empty());

    let manifest_resp = client
        .get(demo_srv.url("/manifest.webmanifest"))
        .send()
        .await
        .expect("get manifest.webmanifest");
    assert_eq!(manifest_resp.status(), StatusCode::OK);
    assert_eq!(
        manifest_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/manifest+json; charset=utf-8")
    );

    let sw_resp = client
        .get(demo_srv.url("/sw.js"))
        .send()
        .await
        .expect("get sw.js");
    assert_eq!(sw_resp.status(), StatusCode::OK);
    assert_eq!(
        sw_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/javascript; charset=utf-8")
    );
    assert_eq!(
        sw_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-cache")
    );
    assert_eq!(
        sw_resp
            .headers()
            .get("service-worker-allowed")
            .and_then(|v| v.to_str().ok()),
        Some("/")
    );

    let root_resp = client
        .get(demo_srv.url("/"))
        .send()
        .await
        .expect("get index");
    assert_eq!(root_resp.status(), StatusCode::OK);
    let csp = root_resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .expect("CSP header on /");
    assert!(csp.contains("manifest-src 'self'"));
    assert!(csp.contains("worker-src 'self'"));

    // 2. Mock upstream Jellyfin (/LiveTv/Channels + /LiveTv/Programs), Sonarr, and Radarr
    let now = Utc::now();
    let cur_start = (now - ChronoDuration::minutes(20)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let cur_end = (now + ChronoDuration::minutes(40)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let next_start = (now + ChronoDuration::minutes(40)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let next_end = (now + ChronoDuration::minutes(100)).to_rfc3339_opts(SecondsFormat::Secs, true);

    let cur_s_ch = cur_start.clone();
    let cur_e_ch = cur_end.clone();
    let cur_s_p = cur_start.clone();
    let cur_e_p = cur_end.clone();
    let next_s_p = next_start.clone();
    let next_e_p = next_end.clone();

    let mock_jf = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|| async {
                Json(serde_json::json!({
                    "User": {
                        "Id": "jf-live-user",
                        "Name": "Sam",
                        "Policy": { "IsAdministrator": false }
                    },
                    "AccessToken": "jf-live-token"
                }))
            }),
        )
        .route(
            "/System/Info/Public",
            get(|| async {
                Json(serde_json::json!({ "ServerName": "MockLive", "Version": "10.10.0" }))
            }),
        )
        .route(
            "/Items/Counts",
            get(|| async {
                Json(serde_json::json!({ "MovieCount": 1, "SeriesCount": 1, "EpisodeCount": 1 }))
            }),
        )
        .route(
            "/Users/{uid}/Items/Resume",
            get(|| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/Users/{uid}/Items",
            get(|| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/LiveTv/Channels",
            get(move || {
                let s = cur_s_ch.clone();
                let e = cur_e_ch.clone();
                async move {
                    Json(serde_json::json!({
                        "Items": [{
                            "Id": "ch-1",
                            "Name": "Sports HD",
                            "Type": "TvChannel",
                            "ChannelNumber": "204",
                            "CurrentProgram": {
                                "Name": "Live Match",
                                "StartDate": s,
                                "EndDate": e
                            }
                        }]
                    }))
                }
            }),
        )
        .route(
            "/LiveTv/Programs",
            get(move || {
                let cs = cur_s_p.clone();
                let ce = cur_e_p.clone();
                let ns = next_s_p.clone();
                let ne = next_e_p.clone();
                async move {
                    Json(serde_json::json!({
                        "Items": [
                            {
                                "ChannelId": "ch-1",
                                "Name": "Live Match",
                                "StartDate": cs,
                                "EndDate": ce
                            },
                            {
                                "ChannelId": "ch-1",
                                "Name": "Postgame Show",
                                "StartDate": ns,
                                "EndDate": ne
                            }
                        ]
                    }))
                }
            }),
        );

    let jf_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock jf live");
    let jf_addr = jf_listener.local_addr().expect("mock jf live addr");
    tokio::spawn(async move {
        axum::serve(jf_listener, mock_jf)
            .await
            .expect("serve mock jf live");
    });

    let radarr_release = (now + ChronoDuration::days(1)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let sonarr_air_pending =
        (now + ChronoDuration::days(2)).to_rfc3339_opts(SecondsFormat::Secs, true);
    let sonarr_air_done =
        (now + ChronoDuration::hours(12)).to_rfc3339_opts(SecondsFormat::Secs, true);

    let mock_sonarr = Router::new().route(
        "/api/v3/calendar",
        get(move |headers: HeaderMap| {
            let p_air = sonarr_air_pending.clone();
            let d_air = sonarr_air_done.clone();
            async move {
                if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some("sonarr-secret") {
                    return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([])));
                }
                (
                    StatusCode::OK,
                    Json(serde_json::json!([
                        {
                            "id": 101,
                            "title": "Cold Harbor",
                            "seasonNumber": 2,
                            "episodeNumber": 10,
                            "airDateUtc": p_air,
                            "hasFile": false,
                            "monitored": true,
                            "series": { "title": "Severance" }
                        },
                        {
                            "id": 102,
                            "title": "Already Grabbed",
                            "seasonNumber": 2,
                            "episodeNumber": 9,
                            "airDateUtc": d_air,
                            "hasFile": true,
                            "monitored": true,
                            "series": { "title": "Severance" }
                        }
                    ])),
                )
            }
        }),
    );
    let sonarr_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock sonarr");
    let sonarr_addr = sonarr_listener.local_addr().expect("sonarr addr");
    tokio::spawn(async move {
        axum::serve(sonarr_listener, mock_sonarr)
            .await
            .expect("serve mock sonarr");
    });

    let mock_radarr = Router::new().route(
        "/api/v3/calendar",
        get(move |headers: HeaderMap| {
            let r_date = radarr_release.clone();
            async move {
                if headers.get("x-api-key").and_then(|v| v.to_str().ok()) != Some("radarr-secret") {
                    return (StatusCode::UNAUTHORIZED, Json(serde_json::json!([])));
                }
                (
                    StatusCode::OK,
                    Json(serde_json::json!([{
                        "id": 201,
                        "title": "Dune: Messiah",
                        "year": 2026,
                        "digitalRelease": r_date,
                        "hasFile": false,
                        "monitored": true
                    }])),
                )
            }
        }),
    );
    let radarr_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock radarr");
    let radarr_addr = radarr_listener.local_addr().expect("radarr addr");
    tokio::spawn(async move {
        axum::serve(radarr_listener, mock_radarr)
            .await
            .expect("serve mock radarr");
    });

    let arr_srv = spawn_mchub_with_config(false, |cfg, _| {
        cfg.jellyfin_url = Some(format!("http://{jf_addr}"));
        cfg.sonarr_url = Some(format!("http://{sonarr_addr}"));
        cfg.sonarr_api_key = Some("sonarr-secret".to_string());
        cfg.radarr_url = Some(format!("http://{radarr_addr}"));
        cfg.radarr_api_key = Some("radarr-secret".to_string());
    })
    .await;
    let (sam_cookie, _) = login_user(&client, &arr_srv, "Sam", "pw").await;

    let home: MediaHomeResponse = client
        .get(arr_srv.url("/api/hub/media/home"))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("upstream home")
        .json()
        .await
        .expect("parse upstream home");
    // This mock has no /Shows/NextUp: the shelf stays empty without flagging the library.
    assert_eq!(home.jellyfin_error, None);
    assert!(home.up_next.is_empty());

    let live_ch = home
        .live_channels
        .iter()
        .find(|c| c.id == "ch-1")
        .expect("Sports HD channel present");
    assert_eq!(live_ch.current_program.as_deref(), Some("Live Match"));
    assert_eq!(live_ch.next_program.as_deref(), Some("Postgame Show"));
    assert!(live_ch.next_program_start.is_some());
    assert!(live_ch.current_program_progress.is_some());

    let upcoming: Vec<UpcomingDrop> = client
        .get(arr_srv.url("/api/hub/media/upcoming"))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("upstream upcoming")
        .json()
        .await
        .expect("parse upstream upcoming");
    assert_eq!(upcoming.len(), 2);
    assert_eq!(upcoming[0].title, "Dune: Messiah");
    assert_eq!(upcoming[0].source, "Radarr");
    assert_eq!(upcoming[1].title, "Severance");
    assert_eq!(upcoming[1].detail.as_deref(), Some("S02E10 · Cold Harbor"));
    assert_eq!(upcoming[1].source, "Sonarr");
}

fn build_valid_rgba_png(width: u32, height: u32) -> Vec<u8> {
    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = 0xFFFF_FFFFu32;
        for &b in bytes {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    fn adler32(bytes: &[u8]) -> u32 {
        const MOD_ADLER: u32 = 65521;
        let mut a: u32 = 1;
        let mut b: u32 = 0;
        for &byte in bytes {
            a = (a + byte as u32) % MOD_ADLER;
            b = (b + a) % MOD_ADLER;
        }
        (b << 16) | a
    }
    fn push_chunk(out: &mut Vec<u8>, chunk_type: &[u8; 4], data: &[u8]) {
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        let start = out.len();
        out.extend_from_slice(chunk_type);
        out.extend_from_slice(data);
        let crc = crc32(&out[start..]);
        out.extend_from_slice(&crc.to_be_bytes());
    }

    let row_bytes = 1 + (width as usize) * 4;
    let mut raw = vec![0u8; (height as usize) * row_bytes];
    for y in 0..height as usize {
        let base = y * row_bytes + 1;
        for x in 0..width as usize {
            let p = base + x * 4;
            raw[p] = ((x + y) & 0xFF) as u8;
            raw[p + 1] = ((x * 3) & 0xFF) as u8;
            raw[p + 2] = 0x44;
            raw[p + 3] = 0xFF;
        }
    }

    let mut out = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&width.to_be_bytes());
    ihdr.extend_from_slice(&height.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]);
    push_chunk(&mut out, b"IHDR", &ihdr);

    let mut zlib = vec![0x78, 0x01];
    let chunks: Vec<&[u8]> = raw.chunks(65535).collect();
    for (idx, chunk) in chunks.iter().enumerate() {
        let last = idx + 1 == chunks.len();
        zlib.push(if last { 0x01 } else { 0x00 });
        let len = chunk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(chunk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());
    push_chunk(&mut out, b"IDAT", &zlib);
    push_chunk(&mut out, b"IEND", &[]);
    out
}

fn build_jpeg_with_exif(secret: &[u8]) -> Vec<u8> {
    let mut jpg = vec![0xFF, 0xD8];
    jpg.extend_from_slice(&[0xFF, 0xE0, 0x00, 0x07, b'J', b'F', b'I', b'F', 0x00]);
    let app1_len = (secret.len() + 2) as u16;
    jpg.push(0xFF);
    jpg.push(0xE1);
    jpg.extend_from_slice(&app1_len.to_be_bytes());
    jpg.extend_from_slice(secret);
    jpg.extend_from_slice(&[
        0xFF, 0xC0, 0x00, 0x0B, 0x08, 0x00, 0x10, 0x00, 0x10, 0x01, 0x01, 0x11, 0x00,
    ]);
    jpg.extend_from_slice(&[
        0xFF, 0xDA, 0x00, 0x06, 0x01, 0x01, 0x00, 0x3F, 0xAA, 0xBB, 0xFF, 0xD9,
    ]);
    jpg
}

#[tokio::test]
async fn ops_playback_snapshot_privacy_and_duplicate_intercept() {
    let srv = spawn_mchub(true, None, None).await;
    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    // 1. Background playback suggestion on demo mode returns jargon-free suggestion + snapshot token.
    let ctx_resp: PlaybackContextResponse = client
        .get(srv.url("/api/hub/issues/playback-context"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("playback-context request")
        .json()
        .await
        .expect("parse playback-context");
    let suggestion = ctx_resp.suggestion.expect("demo playback suggestion");
    assert_eq!(suggestion.media_title, "Severance");
    assert!(!suggestion.snapshot_token.is_empty());

    // 2. Duplicate intercept matches existing open/investigating ticket for Severance.
    let dup_resp: DuplicateCheckResponse = client
        .get(srv.url("/api/hub/issues/duplicates?title=Severance&kind=series"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("duplicates request")
        .json()
        .await
        .expect("parse duplicates");
    assert!(
        dup_resp
            .matches
            .iter()
            .any(|m| m.media_title.eq_ignore_ascii_case("Severance")),
        "expected Severance duplicate match"
    );

    // Resolved issues must NOT appear in duplicate intercept.
    let resolved_dup: DuplicateCheckResponse = client
        .get(srv.url("/api/hub/issues/duplicates?title=The%20Bear&kind=series"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("resolved duplicates check")
        .json()
        .await
        .expect("parse resolved duplicates");
    assert!(resolved_dup.matches.is_empty());

    // 3. Submit issue with snapshot_token, verify non-admin cannot see playback_snapshot while admin can.
    let created: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: suggestion.platform,
            platform_details: Some(suggestion.device_label),
            media_kind: suggestion.media_kind,
            media_item_id: suggestion.media_item_id,
            media_title: suggestion.media_title,
            media_detail: suggestion.media_detail,
            symptom: Some("Buffering or stuttering".to_string()),
            summary: None,
            description: "Paused every 30s".to_string(),
            severity: IssueSeverity::High,
            snapshot_token: Some(suggestion.snapshot_token),
        })
        .send()
        .await
        .expect("create issue with snapshot")
        .json()
        .await
        .expect("parse created issue");
    assert!(created.has_playback_snapshot);

    let viewer_detail: IssueDetailResponse = client
        .get(srv.url(&format!("/api/hub/issues/{}", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("non-admin get_issue")
        .json()
        .await
        .expect("parse non-admin detail");
    assert!(viewer_detail.playback_snapshot.is_none());
    assert!(viewer_detail.jellyfin_admin_url.is_none());
    assert!(!viewer_detail.can_refresh_metadata);

    let admin_detail: IssueDetailResponse = client
        .get(srv.url(&format!("/api/hub/issues/{}", created.id)))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin get_issue")
        .json()
        .await
        .expect("parse admin detail");
    let snap = admin_detail
        .playback_snapshot
        .expect("admin sees attached playback snapshot");
    assert!(snap.subtitle_burn_in);
    assert!(admin_detail.can_refresh_metadata);

    // Admin can trigger demo metadata refresh on that ticket.
    let refresh: RefreshMetadataResponse = client
        .post(srv.url(&format!("/api/hub/issues/{}/refresh-metadata", created.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("refresh metadata")
        .json()
        .await
        .expect("parse refresh metadata");
    assert!(refresh.ok);
}

#[tokio::test]
async fn ops_screenshot_upload_exif_strip_csp_and_cleanup() {
    let srv = spawn_mchub(true, None, None).await;
    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;

    let created: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::FireTv,
            platform_details: None,
            media_kind: MediaKind::LiveTv,
            media_item_id: None,
            media_title: "ESPN HD".to_string(),
            media_detail: Some("Ch 206".to_string()),
            symptom: Some("Playback error".to_string()),
            summary: None,
            description: "Error dialog on screen".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue")
        .json()
        .await
        .expect("parse issue");

    // 1. SVG payload must be rejected cleanly.
    let svg_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/screenshot", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .header(header::CONTENT_TYPE, "image/svg+xml")
        .body(b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>".to_vec())
        .send()
        .await
        .expect("upload svg");
    assert_eq!(svg_resp.status(), StatusCode::BAD_REQUEST);

    // 2. > 2 MiB valid PNG upload must succeed (verifying dedicated 4 MiB body-limit route).
    let big_png = build_valid_rgba_png(1024, 620);
    assert!(
        big_png.len() > 2 * 1024 * 1024 && big_png.len() < MAX_SCREENSHOT_BYTES,
        "test PNG size = {}",
        big_png.len()
    );
    let big_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/screenshot", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .header(header::CONTENT_TYPE, "image/png")
        .body(big_png)
        .send()
        .await
        .expect("upload >2MiB png");
    assert_eq!(big_resp.status(), StatusCode::OK);
    let up_png: ScreenshotUploadResponse = big_resp.json().await.expect("parse png upload");
    assert!(up_png.issue.has_screenshot);

    // 3. Replace with JPEG containing EXIF GPS secret -> secret stripped + nosniff + sandbox CSP preserved.
    let exif_jpg = build_jpeg_with_exif(b"EXIF_GPS_LAT_SECRET_42");
    let jpg_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/screenshot", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .header(header::CONTENT_TYPE, "image/jpeg")
        .body(exif_jpg)
        .send()
        .await
        .expect("upload exif jpeg");
    assert_eq!(jpg_resp.status(), StatusCode::OK);

    let fetch_shot = client
        .get(srv.url(&format!("/api/hub/issues/{}/screenshot", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("fetch screenshot");
    assert_eq!(fetch_shot.status(), StatusCode::OK);
    assert_eq!(
        fetch_shot
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        fetch_shot
            .headers()
            .get(header::CONTENT_SECURITY_POLICY)
            .and_then(|v| v.to_str().ok()),
        Some("default-src 'none'; sandbox")
    );
    let served_bytes = fetch_shot.bytes().await.expect("screenshot bytes");
    assert!(
        !served_bytes
            .windows(22)
            .any(|w| w == b"EXIF_GPS_LAT_SECRET_42"),
        "EXIF secret should be stripped from served JPEG"
    );

    // 4. Delete screenshot clears metadata and returns 404 thereafter.
    let del_resp = client
        .delete(srv.url(&format!("/api/hub/issues/{}/screenshot", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("delete screenshot");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let after_del = client
        .get(srv.url(&format!("/api/hub/issues/{}/screenshot", created.id)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("fetch deleted screenshot");
    assert_eq!(after_del.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn ops_merge_rollup_webhooks_and_alert_channels() {
    #[derive(Default)]
    struct WebhookHits {
        discord: usize,
        ntfy: usize,
        pushover: usize,
        gotify: usize,
        telegram: usize,
        outage_mentions: usize,
        vote_mentions: usize,
    }

    let hits = Arc::new(Mutex::new(WebhookHits::default()));
    let h_d = Arc::clone(&hits);
    let h_n = Arc::clone(&hits);
    let h_p = Arc::clone(&hits);
    let h_g = Arc::clone(&hits);
    let h_t = Arc::clone(&hits);

    let mock_alerts = Router::new()
        .route(
            "/discord",
            post(move |Json(val): Json<serde_json::Value>| {
                let st = Arc::clone(&h_d);
                async move {
                    let s = val.to_string();
                    let mut g = st.lock().unwrap();
                    g.discord += 1;
                    if s.contains("OUTAGE:") {
                        g.outage_mentions += 1;
                    }
                    if s.contains("Trending issue") {
                        g.vote_mentions += 1;
                    }
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .route(
            "/ntfy",
            post(move |headers: HeaderMap, body: String| {
                let st = Arc::clone(&h_n);
                async move {
                    assert!(
                        headers
                            .get(header::AUTHORIZATION)
                            .and_then(|v| v.to_str().ok())
                            == Some("Bearer ntfy-tok")
                    );
                    let _ = body;
                    st.lock().unwrap().ntfy += 1;
                    StatusCode::OK
                }
            }),
        )
        .route(
            "/pushover",
            post(move |Json(_val): Json<serde_json::Value>| {
                let st = Arc::clone(&h_p);
                async move {
                    st.lock().unwrap().pushover += 1;
                    StatusCode::OK
                }
            }),
        )
        .route(
            "/gotify/message",
            post(
                move |headers: HeaderMap, Json(_val): Json<serde_json::Value>| {
                    let st = Arc::clone(&h_g);
                    async move {
                        assert_eq!(
                            headers.get("X-Gotify-Key").and_then(|v| v.to_str().ok()),
                            Some("gotify-key")
                        );
                        st.lock().unwrap().gotify += 1;
                        StatusCode::OK
                    }
                },
            ),
        )
        .route(
            "/tg/botbot-tok/sendMessage",
            post(move |Json(_val): Json<serde_json::Value>| {
                let st = Arc::clone(&h_t);
                async move {
                    st.lock().unwrap().telegram += 1;
                    StatusCode::OK
                }
            }),
        );

    let hook_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind alert mock");
    let hook_addr = hook_listener.local_addr().expect("hook addr");
    tokio::spawn(async move {
        axum::serve(hook_listener, mock_alerts)
            .await
            .expect("serve mock alerts");
    });

    let srv = spawn_mchub_with_config(true, |cfg, _| {
        let base = format!("http://{hook_addr}");
        cfg.alert_discord_webhook_url = Some(format!("{base}/discord"));
        cfg.alert_ntfy_url = Some(format!("{base}/ntfy"));
        cfg.alert_ntfy_token = Some("ntfy-tok".to_string());
        cfg.alert_pushover_token = Some("po-app".to_string());
        cfg.alert_pushover_user = Some("po-user".to_string());
        cfg.alert_pushover_api_url = Some(format!("{base}/pushover"));
        cfg.alert_gotify_url = Some(format!("{base}/gotify"));
        cfg.alert_gotify_token = Some("gotify-key".to_string());
        cfg.alert_telegram_bot_token = Some("bot-tok".to_string());
        cfg.alert_telegram_chat_id = Some("-100123".to_string());
        cfg.alert_telegram_api_base = Some(format!("{base}/tg"));
        cfg.alert_vote_threshold = 2;
    })
    .await;

    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &srv, "sam", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    // Non-admin rejected from admin alerts test.
    let forbidden_test = client
        .post(srv.url("/api/hub/admin/alerts/test"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("non-admin alert test");
    assert_eq!(forbidden_test.status(), StatusCode::FORBIDDEN);

    // Admin triggers 5-channel test alert.
    let test_res: AlertTestResponse = client
        .post(srv.url("/api/hub/admin/alerts/test"))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("admin alert test")
        .json()
        .await
        .expect("parse alert test");
    assert_eq!(test_res.attempted, 5);
    assert_eq!(test_res.succeeded, 5);
    assert!(test_res.errors.is_empty());

    // Create canonical ticket (`target`) by alex and duplicate (`source`) by sam.
    let target: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: None,
            media_title: "Fallout".to_string(),
            media_detail: None,
            symptom: Some("Buffering or stuttering".to_string()),
            summary: Some("Fallout Apple TV buffering".to_string()),
            description: "Stalls at intro".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create target")
        .json()
        .await
        .expect("parse target");

    let source: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: None,
            media_title: "Fallout".to_string(),
            media_detail: None,
            symptom: Some("Buffering or stuttering".to_string()),
            summary: Some("Fallout also buffering for me".to_string()),
            description: "Same issue".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create source")
        .json()
        .await
        .expect("parse source");

    // Merge duplicate -> rolls up both alex (reporter of target? let's let alex vote first too) and sam -> hits threshold 2!
    let _ = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", target.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("alex votes target");

    let merge_res: MergeIssueResponse = client
        .post(srv.url(&format!("/api/hub/issues/{}/merge", source.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&MergeIssueRequest {
            target_issue_id: target.id.clone(),
            note: Some("Combined duplicate reports".to_string()),
        })
        .send()
        .await
        .expect("merge duplicate")
        .json()
        .await
        .expect("parse merge");
    assert_eq!(merge_res.source.status, IssueStatus::WontFix);
    assert_eq!(
        merge_res.source.merged_into_id.as_deref(),
        Some(target.id.as_str())
    );
    assert_eq!(merge_res.votes_added, 1);
    assert_eq!(merge_res.target.vote_count, 2);

    // Extra vote by admin must NOT re-trigger vote threshold webhook!
    let _ = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", target.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("admin votes target");

    // Escalate severity to Outage -> dispatches OutageIssue webhook.
    let esc_resp = client
        .patch(srv.url(&format!("/api/hub/issues/{}", target.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateIssueRequest {
            status: None,
            severity: Some(IssueSeverity::Outage),
            admin_note: Some("Confirmed server outage".to_string()),
        })
        .send()
        .await
        .expect("escalate outage");
    assert_eq!(esc_resp.status(), StatusCode::OK);

    // Sam should have a merged notification pointing to `/issues?id={target.id}`.
    let sam_notifs: NotificationsResponse = client
        .get(srv.url("/api/hub/notifications"))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("sam notifications")
        .json()
        .await
        .expect("parse sam notifs");
    assert!(sam_notifs
        .notifications
        .iter()
        .any(|n| n.link_path == format!("/issues?id={}", target.id)));

    wait_for_alerts(&srv.state).await;
    let recorded = hits.lock().unwrap();
    assert!(recorded.discord >= 4);
    assert!(recorded.ntfy >= 4);
    assert!(recorded.pushover >= 4);
    assert!(recorded.gotify >= 4);
    assert!(recorded.telegram >= 4);
    assert_eq!(
        recorded.vote_mentions, 1,
        "vote-threshold webhook must fire only once per issue"
    );
    assert!(recorded.outage_mentions >= 1);
}

#[tokio::test]
async fn ops_admin_pulse_insights_audit_and_backups() {
    let srv = spawn_mchub_with_config(true, |cfg, _| {
        cfg.backup_retain_count = 2;
    })
    .await;
    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    for path in [
        "/api/hub/admin/pulse",
        "/api/hub/admin/insights",
        "/api/hub/admin/audit",
        "/api/hub/admin/backups",
        "/api/hub/admin/ops-status",
    ] {
        let resp = client
            .get(srv.url(path))
            .header(header::COOKIE, &alex_cookie)
            .send()
            .await
            .expect("non-admin admin route");
        assert_eq!(resp.status(), StatusCode::FORBIDDEN, "for {path}");
    }

    let pulse: AdminLivePulseResponse = client
        .get(srv.url("/api/hub/admin/pulse"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin pulse")
        .json()
        .await
        .expect("parse pulse");
    assert!(pulse.demo_mode);
    assert_eq!(pulse.active_streams, 3);
    assert_eq!(pulse.active_tuners, Some(1));
    assert_eq!(pulse.total_tuners, Some(4));

    let insights: UsageInsightsResponse = client
        .get(srv.url("/api/hub/admin/insights?days=30"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin insights")
        .json()
        .await
        .expect("parse insights");
    assert!(insights.total_tickets >= 4);
    assert!(!insights.by_platform.is_empty());

    let ops: OpsStatusResponse = client
        .get(srv.url("/api/hub/admin/ops-status"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin ops-status")
        .json()
        .await
        .expect("parse ops-status");
    assert_eq!(ops.alert_vote_threshold, 3);

    for _ in 0..3 {
        let b: BackupFileInfo = client
            .post(srv.url("/api/hub/admin/backups/run"))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &srv.origin)
            .send()
            .await
            .expect("run backup")
            .json()
            .await
            .expect("parse backup info");
        assert!(b.bytes > 0);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let backups: BackupStatusResponse = client
        .get(srv.url("/api/hub/admin/backups"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("list backups")
        .json()
        .await
        .expect("parse backups");
    assert_eq!(backups.backups.len(), 2);

    let audit: Vec<AdminAuditEntry> = client
        .get(srv.url("/api/hub/admin/audit?limit=20"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("audit log")
        .json()
        .await
        .expect("parse audit");
    assert!(audit.iter().any(|a| a.action == "backup_created"));
}

#[tokio::test]
async fn ops_chat_rate_limit_and_admin_mutes() {
    let srv = spawn_mchub_with_config(true, |cfg, _| {
        cfg.chat_rate_limit_max = 2;
        cfg.chat_rate_limit_window_secs = 60;
    })
    .await;
    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, sam_session) = login_user(&client, &srv, "sam", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    // 1. Alex hits per-user chat rate limit on 3rd rapid message.
    for i in 1..=2 {
        let ok = client
            .post(srv.url("/api/hub/chat/channels/tv/messages"))
            .header(header::COOKIE, &alex_cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&SendMessageRequest {
                body: format!("msg {i}"),
                parent_id: None,
                thread_title: None,
                media_ref: None,
            })
            .send()
            .await
            .expect("send within limit");
        assert_eq!(ok.status(), StatusCode::CREATED);
    }
    let limited = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "msg 3".to_string(),
            parent_id: None,
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("rate limited msg");
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);

    // Admins bypass the chat rate limit.
    for i in 1..=3 {
        let admin_ok = client
            .post(srv.url("/api/hub/chat/channels/tv/messages"))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&SendMessageRequest {
                body: format!("admin msg {i}"),
                parent_id: None,
                thread_title: None,
                media_ref: None,
            })
            .send()
            .await
            .expect("admin chat msg");
        assert_eq!(admin_ok.status(), StatusCode::CREATED);
    }

    // 2. Admin mutes Sam -> Sam gets 403 Forbidden -> Unmute restores 201 Created.
    let mute: UserMute = client
        .post(srv.url("/api/hub/admin/mutes"))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMuteRequest {
            user_id: sam_session.user.id.clone(),
            duration_minutes: 15,
            reason: Some("Spoiler warning".to_string()),
        })
        .send()
        .await
        .expect("mute sam")
        .json()
        .await
        .expect("parse mute");
    assert_eq!(mute.user.id, sam_session.user.id);

    let blocked = client
        .post(srv.url("/api/hub/chat/channels/movies/messages"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Can I post?".to_string(),
            parent_id: None,
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("muted send");
    assert_eq!(blocked.status(), StatusCode::FORBIDDEN);

    let unmute_resp = client
        .delete(srv.url(&format!("/api/hub/admin/mutes/{}", sam_session.user.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("unmute sam");
    assert_eq!(unmute_resp.status(), StatusCode::OK);

    let unblocked = client
        .post(srv.url("/api/hub/chat/channels/movies/messages"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Back in chat!".to_string(),
            parent_id: None,
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("unmuted send");
    assert_eq!(unblocked.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn ops_just_added_batched_webhook_and_ws() {
    let client = reqwest::Client::new();

    // 1. Fail-closed 503 when ingest secret is unconfigured.
    let unconfigured = spawn_mchub(true, None, None).await;
    let res_503 = client
        .post(unconfigured.url("/api/hub/webhooks/just-added"))
        .json(&serde_json::json!({ "kind": "movie", "title": "Dune: Part Two" }))
        .send()
        .await
        .expect("unconfigured ingest");
    assert_eq!(res_503.status(), StatusCode::SERVICE_UNAVAILABLE);

    // 2. With secret & 1s debounce: bursts coalesce into one post + live WS event.
    let srv = spawn_mchub_with_config(true, |cfg, _| {
        cfg.ingest_webhook_secret = Some("ingest-secret".to_string());
        cfg.ingest_debounce_secs = 1;
    })
    .await;
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let mut ws = connect_ws(&srv, &alex_cookie).await;

    // Invalid secret -> 401
    let bad_auth = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header("x-mchub-webhook-secret", "wrong")
        .json(&serde_json::json!({ "kind": "movie", "title": "Nope" }))
        .send()
        .await
        .expect("bad secret");
    assert_eq!(bad_auth.status(), StatusCode::UNAUTHORIZED);

    // Rapid Sonarr burst across two requests for same series & season -> 1 batched post.
    let batch1 = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header("x-mchub-secret", "ingest-secret")
        .json(&serde_json::json!({
            "eventType": "Download",
            "series": { "title": "Andor", "year": 2022 },
            "episodes": [
                { "seasonNumber": 2, "episodeNumber": 1, "title": "One" },
                { "seasonNumber": 2, "episodeNumber": 2, "title": "Two" },
                { "seasonNumber": 2, "episodeNumber": 3, "title": "Three" }
            ]
        }))
        .send()
        .await
        .expect("sonarr burst 1");
    assert_eq!(batch1.status(), StatusCode::ACCEPTED);

    let batch2 = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header("x-mchub-webhook-secret", "ingest-secret")
        .json(&serde_json::json!({
            "eventType": "Download",
            "series": { "title": "Andor", "year": 2022 },
            "episodes": [
                { "seasonNumber": 2, "episodeNumber": 4, "title": "Four" }
            ]
        }))
        .send()
        .await
        .expect("sonarr burst 2");
    assert_eq!(batch2.status(), StatusCode::ACCEPTED);

    let radarr = client
        .post(srv.url("/api/hub/webhooks/just-added"))
        .header("x-mchub-webhook-secret", "ingest-secret")
        .json(&serde_json::json!({
            "eventType": "Download",
            "movie": { "title": "The Brutalist", "year": 2024 }
        }))
        .send()
        .await
        .expect("radarr ingest");
    assert_eq!(radarr.status(), StatusCode::ACCEPTED);

    let mut got_tv = false;
    let mut got_movies = false;
    let deadline = tokio::time::sleep(Duration::from_secs(6));
    tokio::pin!(deadline);
    while !(got_tv && got_movies) {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for batched Just Added WS events (got_tv={got_tv}, got_movies={got_movies})"),
            msg = ws.next() => {
                if let Some(Ok(WsMsg::Text(txt))) = msg {
                    if let Ok(WsServerEvent::MessageCreated { message }) = serde_json::from_str::<WsServerEvent>(&txt) {
                        if message.channel_slug == "tv" && message.body.contains("Andor Season 2") {
                            assert_eq!(message.author.display_name, "Library Bot");
                            assert!(message.body.contains("4 episodes added (E01–E04)"));
                            got_tv = true;
                        } else if message.channel_slug == "movies" && message.body.contains("The Brutalist") {
                            assert_eq!(message.author.display_name, "Library Bot");
                            got_movies = true;
                        }
                    }
                }
            }
        }
    }
}

#[tokio::test]
async fn multi_device_realtime_sync_continuity_and_issue_ws_broadcasts() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();

    let (alex_cookie, alex_session) = login_user(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    // 1. Connect Device A (phone-1) and Device B (fold-1) via WebSocket for user alex.
    let mut ws_a = connect_ws(&srv, &alex_cookie).await;
    let mut ws_b = connect_ws(&srv, &alex_cookie).await;

    let hello_a = serde_json::to_string(&WsClientEvent::DeviceHello {
        device_id: "phone-1".to_string(),
        device_label: "iPhone".to_string(),
        form_factor: DeviceFormFactor::Phone,
        active_path: "/".to_string(),
        active_summary: "Home".to_string(),
    })
    .expect("serialize DeviceHello A");
    ws_a.send(WsMsg::Text(hello_a.into()))
        .await
        .expect("send DeviceHello A");

    wait_for_ws_event(
        &mut ws_a,
        |e| matches!(e, WsServerEvent::SyncSnapshot { snapshot } if snapshot.devices.iter().any(|d| d.device_id == "phone-1" && d.online)),
    )
    .await;

    let hello_b = serde_json::to_string(&WsClientEvent::DeviceHello {
        device_id: "fold-1".to_string(),
        device_label: "Z Fold 8 Ultra".to_string(),
        form_factor: DeviceFormFactor::Foldable,
        active_path: "/".to_string(),
        active_summary: "Home".to_string(),
    })
    .expect("serialize DeviceHello B");
    ws_b.send(WsMsg::Text(hello_b.into()))
        .await
        .expect("send DeviceHello B");

    // Both devices must show up online: true in DevicesUpdated.
    let devices_ev = wait_for_ws_event(&mut ws_a, |e| {
        matches!(e, WsServerEvent::DevicesUpdated { devices }
            if devices.iter().any(|d| d.device_id == "phone-1" && d.online)
            && devices.iter().any(|d| d.device_id == "fold-1" && d.online))
    })
    .await;
    assert!(matches!(devices_ev, WsServerEvent::DevicesUpdated { .. }));

    wait_for_ws_event(&mut ws_b, |e| {
        matches!(e, WsServerEvent::DevicesUpdated { devices }
            if devices.iter().any(|d| d.device_id == "phone-1" && d.online)
            && devices.iter().any(|d| d.device_id == "fold-1" && d.online))
    })
    .await;

    // 2. Device A sends SyncWorkspace + SyncDraft ("chat:movies") -> Device B receives both live.
    let sync_ws_msg = serde_json::to_string(&WsClientEvent::SyncWorkspace {
        patch: UpdateWorkspaceStateRequest {
            device_id: "phone-1".to_string(),
            device_label: "iPhone".to_string(),
            form_factor: DeviceFormFactor::Phone,
            last_path: Some("/discuss?channel=movies".to_string()),
            last_activity_summary: Some("Movies chat".to_string()),
            discuss_channel: Some("movies".to_string()),
            theme: Some("light".to_string()),
            ..UpdateWorkspaceStateRequest::default()
        },
    })
    .expect("serialize SyncWorkspace");
    ws_a.send(WsMsg::Text(sync_ws_msg.into()))
        .await
        .expect("send SyncWorkspace");

    let ws_state_ev = wait_for_ws_event(&mut ws_b, |e| {
        matches!(
            e,
            WsServerEvent::WorkspaceStateSynced {
                state,
                origin_device_id,
                ..
            } if origin_device_id == "phone-1"
                && state.last_path == "/discuss?channel=movies"
                && state.discuss_channel == "movies"
                && state.theme == "light"
                && state.revision >= 1
        )
    })
    .await;
    assert!(matches!(
        ws_state_ev,
        WsServerEvent::WorkspaceStateSynced { .. }
    ));

    let draft_payload = r#"{"body":"Dune Part Two in IMAX was unreal"}"#.to_string();
    let sync_draft_msg = serde_json::to_string(&WsClientEvent::SyncDraft {
        scope: "chat:movies".to_string(),
        payload_json: draft_payload.clone(),
        device_id: "phone-1".to_string(),
        device_label: "iPhone".to_string(),
    })
    .expect("serialize SyncDraft");
    ws_a.send(WsMsg::Text(sync_draft_msg.into()))
        .await
        .expect("send SyncDraft");

    let draft_ev = wait_for_ws_event(&mut ws_b, |e| {
        matches!(
            e,
            WsServerEvent::DraftSynced { draft }
                if draft.scope == "chat:movies"
                && draft.payload_json == draft_payload
                && draft.updated_by_device_id == "phone-1"
        )
    })
    .await;
    assert!(matches!(draft_ev, WsServerEvent::DraftSynced { .. }));

    // 3. Fresh HTTP session ("Device C") fetches GET /api/hub/sync and picks up right where Device A left off.
    let (device_c_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let snap_resp = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &device_c_cookie)
        .send()
        .await
        .expect("GET /api/hub/sync");
    assert_eq!(snap_resp.status(), StatusCode::OK);
    let snap: SyncSnapshotResponse = snap_resp.json().await.expect("parse SyncSnapshotResponse");
    assert_eq!(snap.state.last_path, "/discuss?channel=movies");
    assert_eq!(snap.state.discuss_channel, "movies");
    assert_eq!(snap.state.theme, "light");
    assert!(snap
        .drafts
        .iter()
        .any(|d| d.scope == "chat:movies" && d.payload_json == draft_payload));
    assert!(snap
        .devices
        .iter()
        .any(|d| d.device_id == "phone-1" && d.online));
    assert!(snap
        .devices
        .iter()
        .any(|d| d.device_id == "fold-1" && d.online));

    // Also exercise REST PUT /state, PUT /drafts, DELETE /drafts/:scope -> live WS delivery.
    let rest_state_resp = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &device_c_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "desktop-c".to_string(),
            device_label: "MacBook Pro".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            last_path: Some("/issues".to_string()),
            last_activity_summary: Some("Issues".to_string()),
            issues_sort: Some("votes".to_string()),
            ..UpdateWorkspaceStateRequest::default()
        })
        .send()
        .await
        .expect("PUT /api/hub/sync/state");
    assert_eq!(rest_state_resp.status(), StatusCode::OK);
    let rest_state: UserWorkspaceState = rest_state_resp.json().await.expect("parse rest state");
    assert_eq!(rest_state.last_path, "/issues");
    assert_eq!(rest_state.issues_sort, "votes");

    // Legacy `all` from chat media tags folds into Home's canonical "" (All chip).
    let all_kind_resp = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &device_c_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "desktop-c".to_string(),
            device_label: "MacBook Pro".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            home_search_kind: Some("all".to_string()),
            ..UpdateWorkspaceStateRequest::default()
        })
        .send()
        .await
        .expect("PUT /api/hub/sync/state kind=all");
    assert_eq!(all_kind_resp.status(), StatusCode::OK);
    let all_kind_state: UserWorkspaceState =
        all_kind_resp.json().await.expect("parse all-kind state");
    assert_eq!(all_kind_state.home_search_kind, "");

    wait_for_ws_event(&mut ws_b, |e| {
        matches!(
            e,
            WsServerEvent::WorkspaceStateSynced {
                state,
                origin_device_id,
                ..
            } if origin_device_id == "desktop-c" && state.last_path == "/issues"
        )
    })
    .await;

    let rest_draft_resp = client
        .put(srv.url("/api/hub/sync/drafts"))
        .header(header::COOKIE, &device_c_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpsertDraftRequest {
            scope: "issue:new".to_string(),
            payload_json: r#"{"title":"Arrival"}"#.to_string(),
            device_id: "desktop-c".to_string(),
            device_label: "MacBook Pro".to_string(),
        })
        .send()
        .await
        .expect("PUT /api/hub/sync/drafts");
    assert_eq!(rest_draft_resp.status(), StatusCode::OK);
    let rest_draft: SyncedDraft = rest_draft_resp.json().await.expect("parse rest draft");
    assert_eq!(rest_draft.scope, "issue:new");

    let del_draft_resp =
        client
            .delete(srv.url(
                "/api/hub/sync/drafts/issue:new?device_id=desktop-c&device_label=MacBook%20Pro",
            ))
            .header(header::COOKIE, &device_c_cookie)
            .header(header::ORIGIN, &srv.origin)
            .send()
            .await
            .expect("DELETE /api/hub/sync/drafts/issue:new");
    assert_eq!(del_draft_resp.status(), StatusCode::OK);

    wait_for_ws_event(&mut ws_b, |e| {
        matches!(
            e,
            WsServerEvent::DraftCleared {
                scope,
                origin_device_id,
                ..
            } if scope == "issue:new" && origin_device_id == "desktop-c"
        )
    })
    .await;

    // 4. Closing Device A disconnects phone-1 and notifies Device B via DevicesUpdated.
    let _ = ws_a.close(None).await;
    drop(ws_a);
    wait_for_ws_event(&mut ws_b, |e| {
        matches!(e, WsServerEvent::DevicesUpdated { devices }
            if devices.iter().any(|d| d.device_id == "phone-1" && !d.online)
            && devices.iter().any(|d| d.device_id == "fold-1" && d.online))
    })
    .await;

    // 5. Issue mutations via HTTP -> IssueCreated, IssueVoted, IssueCommentCreated, IssueUpdated live over WS.
    let created_issue: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Android,
            platform_details: Some("Z Fold 8 Ultra".to_string()),
            media_kind: MediaKind::Movie,
            media_item_id: Some("demo-movie-arrival".to_string()),
            media_title: "Arrival".to_string(),
            media_detail: Some("2016 · 1h 56m".to_string()),
            symptom: Some("Missing subtitles".to_string()),
            summary: None,
            description: "Subtitle track drops out after chapter 4.".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue")
        .json()
        .await
        .expect("parse created issue");

    wait_for_ws_event(&mut ws_b, |e| {
        matches!(e, WsServerEvent::IssueCreated { issue, counts }
            if issue.id == created_issue.id && counts.total >= 5)
    })
    .await;

    let vote_resp: VoteResponse = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", created_issue.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("vote issue")
        .json()
        .await
        .expect("parse vote");
    assert!(vote_resp.viewer_voted);

    wait_for_ws_event(&mut ws_b, |e| {
        matches!(e, WsServerEvent::IssueVoted { issue_id, vote_count, actor_id, actor_voted, .. }
            if issue_id == &created_issue.id
            && *vote_count == 1
            && actor_id == &alex_session.user.id
            && *actor_voted)
    })
    .await;

    let comment: IssueComment = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", created_issue.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Reproduced on both Wi-Fi and 5G.".to_string(),
        })
        .send()
        .await
        .expect("comment issue")
        .json()
        .await
        .expect("parse comment");

    wait_for_ws_event(&mut ws_b, |e| {
        matches!(e, WsServerEvent::IssueCommentCreated { issue_id, comment: ev_c, comment_count }
            if issue_id == &created_issue.id && ev_c.id == comment.id && *comment_count == 1)
    })
    .await;

    // Admin updates issue with status note -> emits IssueUpdated AND IssueCommentCreated.
    let updated_resp = client
        .patch(srv.url(&format!("/api/hub/issues/{}", created_issue.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateIssueRequest {
            status: Some(IssueStatus::Investigating),
            severity: None,
            admin_note: Some("Checking subtitle mux".to_string()),
        })
        .send()
        .await
        .expect("admin update issue");
    assert_eq!(updated_resp.status(), StatusCode::OK);

    wait_for_ws_event(&mut ws_b, |e| {
        matches!(e, WsServerEvent::IssueUpdated { issue, .. }
            if issue.id == created_issue.id && issue.status == IssueStatus::Investigating)
    })
    .await;
    wait_for_ws_event(&mut ws_b, |e| {
        matches!(e, WsServerEvent::IssueCommentCreated { issue_id, comment: ev_c, comment_count }
            if issue_id == &created_issue.id && ev_c.is_status_note && *comment_count == 2)
    })
    .await;

    // 6. Announcement dismiss + Seerr connect/disconnect emit user-scoped WS events.
    let dismiss_resp = client
        .post(srv.url("/api/hub/announcements/demo-ann-1/dismiss"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("dismiss announcement");
    assert_eq!(dismiss_resp.status(), StatusCode::OK);
    wait_for_ws_event(
        &mut ws_b,
        |e| matches!(e, WsServerEvent::AnnouncementDismissed { id } if id == "demo-ann-1"),
    )
    .await;

    let seerr_conn = client
        .post(srv.url("/api/hub/seerr/connect"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SeerrConnectRequest {
            username: "alex".to_string(),
            password: "demo".to_string(),
            auth_type: SeerrAuthType::Jellyfin,
        })
        .send()
        .await
        .expect("connect seerr");
    assert_eq!(seerr_conn.status(), StatusCode::OK);
    wait_for_ws_event(
        &mut ws_b,
        |e| matches!(e, WsServerEvent::SeerrStatusUpdated { seerr } if seerr.connected),
    )
    .await;

    let seerr_disc = client
        .post(srv.url("/api/hub/seerr/disconnect"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("disconnect seerr");
    assert_eq!(seerr_disc.status(), StatusCode::OK);
    wait_for_ws_event(
        &mut ws_b,
        |e| matches!(e, WsServerEvent::SeerrStatusUpdated { seerr } if !seerr.connected),
    )
    .await;
}

#[tokio::test]
async fn deleting_issue_clears_workspace_and_device_refs_for_all_users() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &srv, "sam", "demo").await;

    let created_issue: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: Some("Apple TV 4K".to_string()),
            media_kind: MediaKind::Movie,
            media_item_id: Some("demo-movie-dune".to_string()),
            media_title: "Dune".to_string(),
            media_detail: Some("2021 · 2h 35m".to_string()),
            symptom: Some("Audio out of sync".to_string()),
            summary: None,
            description: "Audio drifts after 10 minutes.".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue")
        .json()
        .await
        .expect("parse created issue");

    let alex_path = format!("/issues?platform=apple_tv&id={}", created_issue.id);
    let sam_path = format!("/issues?id={}", created_issue.id);

    let alex_saved: UserWorkspaceState = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "alex-tv".to_string(),
            device_label: "Living Room TV".to_string(),
            form_factor: DeviceFormFactor::Tv,
            last_path: Some(alex_path.clone()),
            last_activity_summary: Some("Help & Fixes · Viewing report".to_string()),
            issues_detail_id: Some(Some(created_issue.id.clone())),
            ..Default::default()
        })
        .send()
        .await
        .expect("PUT alex sync state")
        .json()
        .await
        .expect("parse alex saved state");
    assert_eq!(
        alex_saved.issues_detail_id.as_deref(),
        Some(created_issue.id.as_str())
    );
    assert_eq!(alex_saved.last_path, alex_path);

    let sam_saved: UserWorkspaceState = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "sam-phone".to_string(),
            device_label: "Sam Phone".to_string(),
            form_factor: DeviceFormFactor::Phone,
            last_path: Some(sam_path.clone()),
            last_activity_summary: Some("Help & Fixes · Viewing report".to_string()),
            issues_detail_id: Some(Some(created_issue.id.clone())),
            ..Default::default()
        })
        .send()
        .await
        .expect("PUT sam sync state")
        .json()
        .await
        .expect("parse sam saved state");
    assert_eq!(
        sam_saved.issues_detail_id.as_deref(),
        Some(created_issue.id.as_str())
    );
    assert_eq!(sam_saved.last_path, sam_path);

    let del_resp = client
        .delete(srv.url(&format!("/api/hub/issues/{}", created_issue.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("DELETE issue");
    assert_eq!(del_resp.status(), StatusCode::OK);

    let alex_snap: SyncSnapshotResponse = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET alex sync")
        .json()
        .await
        .expect("parse alex sync");
    assert_eq!(alex_snap.state.issues_detail_id, None);
    assert_eq!(alex_snap.state.last_path, "/issues?platform=apple_tv");
    assert_eq!(alex_snap.state.last_activity_summary, "Help & Fixes");
    assert!(alex_snap.state.revision > alex_saved.revision);
    let alex_dev = alex_snap
        .devices
        .iter()
        .find(|d| d.device_id == "alex-tv")
        .expect("alex-tv device");
    assert_eq!(alex_dev.active_path, "/issues?platform=apple_tv");
    assert_eq!(alex_dev.active_summary, "Help & Fixes");

    let sam_snap: SyncSnapshotResponse = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("GET sam sync")
        .json()
        .await
        .expect("parse sam sync");
    assert_eq!(sam_snap.state.issues_detail_id, None);
    assert_eq!(sam_snap.state.last_path, "/issues");
    assert_eq!(sam_snap.state.last_activity_summary, "Help & Fixes");
    assert!(sam_snap.state.revision > sam_saved.revision);
    let sam_dev = sam_snap
        .devices
        .iter()
        .find(|d| d.device_id == "sam-phone")
        .expect("sam-phone device");
    assert_eq!(sam_dev.active_path, "/issues");
    assert_eq!(sam_dev.active_summary, "Help & Fixes");

    // A stale client trying to re-write the deleted issue ID cannot resurrect it.
    let stale_write: UserWorkspaceState = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &sam_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "sam-phone".to_string(),
            device_label: "Sam Phone".to_string(),
            form_factor: DeviceFormFactor::Phone,
            last_path: Some(sam_path),
            last_activity_summary: Some("Help & Fixes · Viewing report".to_string()),
            issues_detail_id: Some(Some(created_issue.id)),
            ..Default::default()
        })
        .send()
        .await
        .expect("PUT stale issue id")
        .json()
        .await
        .expect("parse stale write");
    assert_eq!(stale_write.issues_detail_id, None);
    assert_eq!(stale_write.last_path, "/issues");
    assert_eq!(stale_write.last_activity_summary, "Help & Fixes");
}

#[tokio::test]
async fn sync_state_put_explicit_null_clears_issues_detail_id() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;

    let created_issue: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Web,
            platform_details: None,
            media_kind: MediaKind::General,
            media_item_id: None,
            media_title: "Web player".to_string(),
            media_detail: None,
            symptom: Some("Won't play".to_string()),
            summary: None,
            description: "Fails to start playback.".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue")
        .json()
        .await
        .expect("parse created issue");

    let set_resp: UserWorkspaceState = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&serde_json::json!({
            "device_id": "alex-web",
            "device_label": "Chrome",
            "form_factor": "desktop",
            "last_path": format!("/issues?id={}", created_issue.id),
            "last_activity_summary": "Help & Fixes · Viewing report",
            "issues_detail_id": created_issue.id,
        }))
        .send()
        .await
        .expect("PUT set issues_detail_id")
        .json()
        .await
        .expect("parse set state");
    assert_eq!(
        set_resp.issues_detail_id.as_deref(),
        Some(created_issue.id.as_str())
    );

    let clear_resp = client
        .put(srv.url("/api/hub/sync/state"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&serde_json::json!({
            "device_id": "alex-web",
            "device_label": "Chrome",
            "form_factor": "desktop",
            "last_path": "/issues",
            "last_activity_summary": "Help & Fixes",
            "issues_detail_id": null,
        }))
        .send()
        .await
        .expect("PUT clear issues_detail_id");
    assert_eq!(clear_resp.status(), StatusCode::OK);
    let cleared: UserWorkspaceState = clear_resp.json().await.expect("parse cleared state");
    assert_eq!(cleared.issues_detail_id, None);
    assert_eq!(cleared.last_path, "/issues");

    let snap: SyncSnapshotResponse = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET sync after clear")
        .json()
        .await
        .expect("parse sync after clear");
    assert_eq!(snap.state.issues_detail_id, None);
    assert_eq!(snap.state.last_path, "/issues");
}

#[tokio::test]
async fn stale_workspace_row_heals_on_read_and_missing_issue_returns_404() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();
    let (alex_cookie, alex_session) = login_user(&client, &srv, "alex", "demo").await;

    // Seed a pre-existing stale row directly in SQLite (simulating data from an older binary).
    {
        let conn = rusqlite::Connection::open(srv.db_path()).expect("open sqlite db");
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        conn.execute(
            "INSERT INTO user_workspace_state (
                user_id, revision, last_path, last_activity_summary, last_device_id,
                last_device_label, issues_detail_id, updated_at
             ) VALUES (?1, 5, '/issues?id=gone-id', 'Help & Fixes · Viewing report', 'legacy-dev', 'Legacy', 'gone-id', ?2)
             ON CONFLICT(user_id) DO UPDATE SET
                last_path = excluded.last_path,
                last_activity_summary = excluded.last_activity_summary,
                issues_detail_id = excluded.issues_detail_id,
                updated_at = excluded.updated_at",
            rusqlite::params![alex_session.user.id, now],
        )
        .expect("seed stale workspace row");
        conn.execute(
            "INSERT INTO user_devices (
                user_id, device_id, device_label, form_factor, active_path, active_summary, last_seen_at
             ) VALUES (?1, 'legacy-dev', 'Legacy', 'desktop', '/issues?id=gone-id', 'Help & Fixes · Viewing report', ?2)
             ON CONFLICT(user_id, device_id) DO UPDATE SET
                active_path = excluded.active_path,
                active_summary = excluded.active_summary",
            rusqlite::params![alex_session.user.id, now],
        )
        .expect("seed stale device row");
    }

    let snap: SyncSnapshotResponse = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET sync for stale row")
        .json()
        .await
        .expect("parse healed sync snapshot");
    assert_eq!(snap.state.issues_detail_id, None);
    assert_eq!(snap.state.last_path, "/issues");
    assert_eq!(snap.state.last_activity_summary, "Help & Fixes");
    let legacy_dev = snap
        .devices
        .iter()
        .find(|d| d.device_id == "legacy-dev")
        .expect("legacy-dev present");
    assert_eq!(legacy_dev.active_path, "/issues");
    assert_eq!(legacy_dev.active_summary, "Help & Fixes");

    let missing_resp = client
        .get(srv.url("/api/hub/issues/does-not-exist"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET missing issue");
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    let body = missing_resp.text().await.expect("read 404 body");
    assert!(
        body.contains("Issue not found."),
        "expected 404 body to contain 'Issue not found.', got: {body}"
    );
}

#[tokio::test]
async fn deleting_chat_root_message_clears_discuss_thread_workspace_refs() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &srv, "sam", "demo").await;

    let root_msg: ChatMessage = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Thread about episode 1".to_string(),
            parent_id: None,
            thread_title: Some("Ep 1".to_string()),
            media_ref: None,
        })
        .send()
        .await
        .expect("create root chat message")
        .json()
        .await
        .expect("parse root chat message");

    let thread_path = format!("/discuss?channel=tv&thread={}", root_msg.id);

    for (cookie, dev_id, label) in [
        (&alex_cookie, "alex-desk", "Alex Desktop"),
        (&sam_cookie, "sam-desk", "Sam Desktop"),
    ] {
        let saved: UserWorkspaceState = client
            .put(srv.url("/api/hub/sync/state"))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&UpdateWorkspaceStateRequest {
                device_id: dev_id.to_string(),
                device_label: label.to_string(),
                form_factor: DeviceFormFactor::Desktop,
                last_path: Some(thread_path.clone()),
                last_activity_summary: Some("Chat · TV".to_string()),
                discuss_channel: Some("tv".to_string()),
                discuss_thread_id: Some(Some(root_msg.id.clone())),
                ..Default::default()
            })
            .send()
            .await
            .expect("PUT discuss thread state")
            .json()
            .await
            .expect("parse discuss thread state");
        assert_eq!(
            saved.discuss_thread_id.as_deref(),
            Some(root_msg.id.as_str())
        );
        assert_eq!(saved.last_path, thread_path);
    }

    let del_resp = client
        .delete(srv.url(&format!("/api/hub/chat/messages/{}", root_msg.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("DELETE root chat message");
    assert_eq!(del_resp.status(), StatusCode::OK);

    for (cookie, dev_id) in [(&alex_cookie, "alex-desk"), (&sam_cookie, "sam-desk")] {
        let snap: SyncSnapshotResponse = client
            .get(srv.url("/api/hub/sync"))
            .header(header::COOKIE, cookie)
            .send()
            .await
            .expect("GET sync after message delete")
            .json()
            .await
            .expect("parse sync after message delete");
        assert_eq!(snap.state.discuss_thread_id, None);
        assert_eq!(snap.state.last_path, "/discuss?channel=tv");
        let dev = snap
            .devices
            .iter()
            .find(|d| d.device_id == dev_id)
            .expect("device present");
        assert_eq!(dev.active_path, "/discuss?channel=tv");
    }
}

#[tokio::test]
async fn deleting_issue_heals_online_ws_device_active_path_in_sync_snapshot() {
    let srv = spawn_mchub(true, None, None).await;
    let client = test_http_client();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;

    let created_issue: IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: Some("Apple TV 4K".to_string()),
            media_kind: MediaKind::Movie,
            media_item_id: Some("demo-movie-dune".to_string()),
            media_title: "Dune".to_string(),
            media_detail: Some("2021 · 2h 35m".to_string()),
            symptom: Some("Buffering".to_string()),
            summary: None,
            description: "Stalls at 5 minutes.".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue")
        .json()
        .await
        .expect("parse created issue");

    let issue_path = format!("/issues?id={}", created_issue.id);
    let mut ws = connect_ws(&srv, &alex_cookie).await;

    let hello = serde_json::to_string(&WsClientEvent::DeviceHello {
        device_id: "alex-ws-live".to_string(),
        device_label: "Live Browser".to_string(),
        form_factor: DeviceFormFactor::Desktop,
        active_path: issue_path.clone(),
        active_summary: "Help & Fixes · Viewing report".to_string(),
    })
    .expect("serialize DeviceHello");
    ws.send(WsMsg::Text(hello.into()))
        .await
        .expect("send DeviceHello");

    wait_for_ws_event(&mut ws, |e| {
        matches!(
            e,
            WsServerEvent::SyncSnapshot { snapshot }
                if snapshot.devices.iter().any(|d| d.device_id == "alex-ws-live"
                    && d.online
                    && d.active_path == issue_path)
        )
    })
    .await;

    let del_resp = client
        .delete(srv.url(&format!("/api/hub/issues/{}", created_issue.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("DELETE issue");
    assert_eq!(del_resp.status(), StatusCode::OK);

    // Even while the WebSocket device stays online without re-sending DeviceHello,
    // GET /api/hub/sync must return the healed DB active_path/active_summary.
    let snap: SyncSnapshotResponse = client
        .get(srv.url("/api/hub/sync"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET sync while WS online")
        .json()
        .await
        .expect("parse sync snapshot");
    let dev = snap
        .devices
        .iter()
        .find(|d| d.device_id == "alex-ws-live")
        .expect("online ws device present");
    assert!(dev.online);
    assert_eq!(dev.active_path, "/issues");
    assert_eq!(dev.active_summary, "Help & Fixes");

    let _ = ws.close(None).await;
}

#[tokio::test]
async fn media_home_up_next_comes_from_jellyfin_next_up() {
    let next_up_queries = Arc::new(Mutex::new(Vec::<HashMap<String, String>>::new()));
    let recorded = Arc::clone(&next_up_queries);

    let mock_jf = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|| async {
                Json(serde_json::json!({
                    "User": {
                        "Id": "jf-next-user",
                        "Name": "Sam",
                        "Policy": { "IsAdministrator": false }
                    },
                    "AccessToken": "jf-next-token"
                }))
            }),
        )
        .route(
            "/System/Info/Public",
            get(|| async {
                Json(serde_json::json!({ "ServerName": "MockNextUp", "Version": "12.4.0" }))
            }),
        )
        .route(
            "/Items/Counts",
            get(|| async {
                Json(serde_json::json!({ "MovieCount": 0, "SeriesCount": 3, "EpisodeCount": 40 }))
            }),
        )
        .route(
            "/Users/{uid}/Items/Resume",
            get(|| async {
                Json(serde_json::json!({ "Items": [{
                    "Id": "ep-office-s1e3",
                    "Name": "Health Care",
                    "Type": "Episode",
                    "SeriesName": "The Office",
                    "SeriesId": "series-office",
                    "ParentIndexNumber": 1,
                    "IndexNumber": 3,
                    "ImageTags": { "Primary": "p1" },
                    "UserData": { "PlayedPercentage": 52.0 }
                }]}))
            }),
        )
        .route(
            "/Users/{uid}/Items",
            get(|| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/LiveTv/Channels",
            get(|| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/LiveTv/Programs",
            get(|| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/Shows/NextUp",
            get(move |Query(query): Query<HashMap<String, String>>| {
                let recorded = Arc::clone(&recorded);
                async move {
                    recorded.lock().unwrap().push(query);
                    Json(serde_json::json!({ "Items": [
                        {
                            // Started, so it belongs to Continue watching only.
                            "Id": "ep-office-s1e3",
                            "Name": "Health Care",
                            "Type": "Episode",
                            "SeriesName": "The Office",
                            "ParentIndexNumber": 1,
                            "IndexNumber": 3,
                            "UserData": { "PlayedPercentage": 52.0 }
                        },
                        {
                            // No still of its own: the card borrows the series thumb.
                            "Id": "ep-mobland-s2e10",
                            "Name": "Endgame",
                            "Type": "Episode",
                            "SeriesName": "MobLand",
                            "SeriesId": "series-mobland",
                            "ParentIndexNumber": 2,
                            "IndexNumber": 10,
                            "ImageTags": {},
                            "ParentThumbItemId": "series-mobland",
                            "ParentBackdropItemId": "series-mobland",
                            "UserData": { "Played": false }
                        },
                        {
                            "Id": "ep-tulsa-s4e9",
                            "Name": "Next Move",
                            "Type": "Episode",
                            "SeriesName": "Tulsa King",
                            "SeriesId": "series-tulsa",
                            "ParentIndexNumber": 4,
                            "IndexNumber": 9,
                            "RunTimeTicks": 27_000_000_000u64,
                            "ImageTags": { "Primary": "p2" }
                        }
                    ]}))
                }
            }),
        );
    let jf_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock jf next up");
    let jf_addr = jf_listener.local_addr().expect("mock jf next up addr");
    tokio::spawn(async move {
        axum::serve(jf_listener, mock_jf)
            .await
            .expect("serve mock jf next up");
    });

    let srv = spawn_mchub(false, Some(format!("http://{jf_addr}")), None).await;
    let client = reqwest::Client::new();
    let (cookie, _) = login_user(&client, &srv, "Sam", "pw").await;

    let home: MediaHomeResponse = client
        .get(srv.url("/api/hub/media/home"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("home with next up")
        .json()
        .await
        .expect("parse home with next up");
    assert!(home.jellyfin_online);
    assert_eq!(home.jellyfin_error, None);

    let cw_ids: Vec<&str> = home
        .continue_watching
        .iter()
        .map(|i| i.id.as_str())
        .collect();
    assert_eq!(cw_ids, ["ep-office-s1e3"]);
    let up_next_ids: Vec<&str> = home.up_next.iter().map(|i| i.id.as_str()).collect();
    assert_eq!(up_next_ids, ["ep-mobland-s2e10", "ep-tulsa-s4e9"]);

    let mobland = &home.up_next[0];
    assert_eq!(mobland.kind, MediaKind::Episode);
    assert_eq!(mobland.subtitle.as_deref(), Some("MobLand · S02E10"));
    assert_eq!(mobland.played_percentage, None);
    assert_eq!(
        mobland.image_url.as_deref(),
        Some("/api/hub/media/image/series-mobland?kind=thumb")
    );
    let tulsa = &home.up_next[1];
    assert_eq!(
        tulsa.image_url.as_deref(),
        Some("/api/hub/media/image/ep-tulsa-s4e9")
    );
    assert_eq!(tulsa.runtime_minutes, Some(45));

    let queries = next_up_queries.lock().unwrap().clone();
    assert_eq!(queries.len(), 1, "one Next Up lookup per home fetch");
    let q = &queries[0];
    assert_eq!(q.get("UserId").map(String::as_str), Some("jf-next-user"));
    assert_eq!(q.get("EnableResumable").map(String::as_str), Some("false"));
    assert_eq!(
        q.get("DisableFirstEpisode").map(String::as_str),
        Some("true")
    );
    assert_eq!(q.get("EnableUserData").map(String::as_str), Some("true"));
    assert_eq!(q.get("Limit").map(String::as_str), Some("12"));
    let cutoff = chrono::DateTime::parse_from_rfc3339(&q["NextUpDateCutoff"])
        .expect("NextUpDateCutoff is RFC 3339")
        .with_timezone(&Utc);
    let expected = Utc::now() - ChronoDuration::days(365);
    assert!(
        (cutoff - expected).num_minutes().abs() <= 5,
        "cutoff {cutoff} should be about a year ago"
    );
}
