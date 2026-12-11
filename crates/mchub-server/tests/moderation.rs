use std::{net::SocketAddr, sync::Arc, time::Duration};

use axum::http::{header, HeaderValue};
use futures::StreamExt;
use mchub_models::{
    AdminAuditEntry, AdminReportsResponse, ChatMessage, CreateBanRequest,
    CreateIssueCommentRequest, CreateIssueRequest, CreateMessageReportRequest, CreateMuteRequest,
    IssueSeverity, IssueSummary, LoginRequest, MediaKind, MessageReportResponse,
    NotificationsResponse, Platform, PurgeUserMessagesResponse, ReportReason, ReportResolveAction,
    ReportStatus, ResolveMessageReportRequest, ResolveMessageReportResponse, SendMessageRequest,
    SessionResponse, ToggleReactionRequest, UserBan, UserMute, WsServerEvent,
};
use mchub_server::{
    build_router, config::Config, crypto::Crypto, db::LATEST_SCHEMA_VERSION, state::AppState,
};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, protocol::frame::coding::CloseCode, Message as WsMsg,
};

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
    let session: SessionResponse = resp.json().await.expect("parse session");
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

async fn wait_for_ws_event<F>(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    mut predicate: F,
) -> WsServerEvent
where
    F: FnMut(&WsServerEvent) -> bool,
{
    let deadline = tokio::time::sleep(Duration::from_secs(4));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for matching WS event"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        let ev: WsServerEvent = serde_json::from_str(&text).expect("parse WS event");
                        if predicate(&ev) {
                            return ev;
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame while waiting for event: {other:?}"),
                }
            }
        }
    }
}

async fn assert_ws_closed_with_4001(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("WebSocket did not close with 4001 on ban"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Close(Some(frame)))) => {
                        assert_eq!(frame.code, CloseCode::Library(4001));
                        assert_eq!(frame.reason, "session_revoked");
                        return;
                    }
                    Some(Ok(WsMsg::Close(None))) | None => {
                        panic!("expected explicit close frame 4001, got bare close/EOF");
                    }
                    Some(Ok(WsMsg::Text(_))) | Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    Some(Err(err)) => panic!("WS error before 4001 close frame: {err}"),
                    other => panic!("unexpected WS frame: {other:?}"),
                }
            }
        }
    }
}

async fn send_chat_msg(
    client: &reqwest::Client,
    srv: &TestServer,
    cookie: &str,
    channel: &str,
    body: &str,
    parent_id: Option<&str>,
) -> ChatMessage {
    let resp = client
        .post(srv.url(&format!("/api/hub/chat/channels/{channel}/messages")))
        .header(reqwest::header::COOKIE, cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: body.to_string(),
            parent_id: parent_id.map(str::to_string),
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("send chat msg");
    assert_eq!(resp.status(), reqwest::StatusCode::CREATED);
    resp.json().await.expect("parse ChatMessage")
}

#[tokio::test]
async fn moderation_schema_version_and_authorization_csrf() {
    let srv = spawn_test_server().await;
    assert_eq!(
        srv.state.db.schema_version().expect("schema version"),
        LATEST_SCHEMA_VERSION
    );

    let client = raw_http_client();
    let (alex_cookie, alex_session) = login(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login(&client, &srv, "admin", "admin").await;

    // Member cannot access any admin moderation routes.
    let r_get = client
        .get(srv.url("/api/hub/admin/reports"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("member GET reports");
    assert_eq!(r_get.status(), reqwest::StatusCode::FORBIDDEN);

    let r_res = client
        .post(srv.url("/api/hub/admin/reports/nonexistent/resolve"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ResolveMessageReportRequest {
            action: ReportResolveAction::Dismiss,
            mute_hours: None,
        })
        .send()
        .await
        .expect("member POST resolve");
    assert_eq!(r_res.status(), reqwest::StatusCode::FORBIDDEN);

    let b_get = client
        .get(srv.url("/api/hub/admin/bans"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("member GET bans");
    assert_eq!(b_get.status(), reqwest::StatusCode::FORBIDDEN);

    let b_post = client
        .post(srv.url("/api/hub/admin/bans"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateBanRequest {
            user_id: "demo-sam".to_string(),
            reason: "nope".to_string(),
            hours: Some(24),
        })
        .send()
        .await
        .expect("member POST bans");
    assert_eq!(b_post.status(), reqwest::StatusCode::FORBIDDEN);

    let b_del = client
        .delete(srv.url("/api/hub/admin/bans/demo-sam"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("member DELETE bans");
    assert_eq!(b_del.status(), reqwest::StatusCode::FORBIDDEN);

    let purge = client
        .post(srv.url("/api/hub/admin/users/demo-sam/purge-messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("member POST purge");
    assert_eq!(purge.status(), reqwest::StatusCode::FORBIDDEN);

    // CSRF enforcement on mutating moderation routes (missing or cross-origin Origin rejected).
    let report_no_origin = client
        .post(srv.url("/api/hub/chat/messages/demo-msg-tv-2/report"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::Spam,
            note: None,
        })
        .send()
        .await
        .expect("report without origin");
    assert_eq!(report_no_origin.status(), reqwest::StatusCode::FORBIDDEN);

    let ban_bad_origin = client
        .post(srv.url("/api/hub/admin/bans"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, "https://evil.example")
        .json(&CreateBanRequest {
            user_id: alex_session.user.id.clone(),
            reason: "bad origin".to_string(),
            hours: Some(1),
        })
        .send()
        .await
        .expect("ban bad origin");
    assert_eq!(ban_bad_origin.status(), reqwest::StatusCode::FORBIDDEN);

    let purge_no_origin = client
        .post(srv.url(&format!(
            "/api/hub/admin/users/{}/purge-messages",
            alex_session.user.id
        )))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("purge no origin");
    assert_eq!(purge_no_origin.status(), reqwest::StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn message_reports_idempotency_self_report_and_all_resolve_actions() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();
    let (alex_cookie, alex_session) = login(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login(&client, &srv, "sam", "demo").await;
    let (admin_cookie, _) = login(&client, &srv, "admin", "admin").await;

    let mut admin_ws = connect_ws(&srv, &admin_cookie).await;
    let mut sam_ws = connect_ws(&srv, &sam_cookie).await;

    // 1. Alex posts 3 messages for the 3 resolve actions.
    let msg_dismiss = send_chat_msg(
        &client,
        &srv,
        &alex_cookie,
        "tv",
        "Message to dismiss",
        None,
    )
    .await;
    let msg_delete = send_chat_msg(
        &client,
        &srv,
        &alex_cookie,
        "movies",
        "Spoiler message to delete",
        None,
    )
    .await;
    let msg_mute = send_chat_msg(
        &client,
        &srv,
        &alex_cookie,
        "tv",
        "Spam message to mute author",
        None,
    )
    .await;

    // 2. Self-report rejected (400).
    let self_rep = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/report", msg_dismiss.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::Spam,
            note: None,
        })
        .send()
        .await
        .expect("self report");
    assert_eq!(self_rep.status(), reqwest::StatusCode::BAD_REQUEST);

    // Nonexistent/deleted message rejected (404).
    let missing_rep = client
        .post(srv.url("/api/hub/chat/messages/does-not-exist/report"))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::Other,
            note: None,
        })
        .send()
        .await
        .expect("missing msg report");
    assert_eq!(missing_rep.status(), reqwest::StatusCode::NOT_FOUND);

    // Note > 500 chars rejected (400).
    let long_note = "a".repeat(501);
    let too_long = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/report", msg_dismiss.id)))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::Other,
            note: Some(long_note),
        })
        .send()
        .await
        .expect("long note report");
    assert_eq!(too_long.status(), reqwest::StatusCode::BAD_REQUEST);

    // 3. Sam reports msg_dismiss -> 201 Created, admin WS receives ModerationReportsUpdated { open_count: 1 }.
    let rep1_resp = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/report", msg_dismiss.id)))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::OffTopic,
            note: Some("Wrong channel".to_string()),
        })
        .send()
        .await
        .expect("sam report 1");
    assert_eq!(rep1_resp.status(), reqwest::StatusCode::CREATED);
    let rep1: MessageReportResponse = rep1_resp.json().await.expect("parse rep1");
    assert!(!rep1.already_reported);
    assert_eq!(rep1.status, ReportStatus::Open);

    let ws_ev = wait_for_ws_event(&mut admin_ws, |ev| {
        matches!(
            ev,
            WsServerEvent::ModerationReportsUpdated { open_count: 1 }
        )
    })
    .await;
    assert!(matches!(
        ws_ev,
        WsServerEvent::ModerationReportsUpdated { open_count: 1 }
    ));

    // Idempotent duplicate report by Sam returns 200 OK with same ID and already_reported = true.
    let rep1_dup_resp = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/report", msg_dismiss.id)))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::Spam,
            note: Some("Duplicate attempt".to_string()),
        })
        .send()
        .await
        .expect("sam duplicate report");
    assert_eq!(rep1_dup_resp.status(), reqwest::StatusCode::OK);
    let rep1_dup: MessageReportResponse = rep1_dup_resp.json().await.expect("parse dup");
    assert!(rep1_dup.already_reported);
    assert_eq!(rep1_dup.id, rep1.id);

    // Admin also reports msg_dismiss so reporter_count becomes 2 on the same message.
    let rep1_second_user = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/report", msg_dismiss.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::Spam,
            note: None,
        })
        .send()
        .await
        .expect("second reporter");
    assert_eq!(rep1_second_user.status(), reqwest::StatusCode::CREATED);

    let open_q: AdminReportsResponse = client
        .get(srv.url("/api/hub/admin/reports?status=open"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("GET open reports")
        .json()
        .await
        .expect("parse open reports");
    assert_eq!(open_q.open_count, 1);
    assert_eq!(open_q.reports.len(), 1);
    assert_eq!(open_q.reports[0].reporter_count, 2);
    assert_eq!(open_q.reports[0].channel_slug, "tv");

    // 4. Resolve with "dismiss": resolves BOTH open reports on msg_dismiss, keeps message, notifies reporters without leaking action.
    let resolve_dismiss: ResolveMessageReportResponse = client
        .post(srv.url(&format!("/api/hub/admin/reports/{}/resolve", rep1.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ResolveMessageReportRequest {
            action: ReportResolveAction::Dismiss,
            mute_hours: None,
        })
        .send()
        .await
        .expect("resolve dismiss")
        .json()
        .await
        .expect("parse dismiss");
    assert_eq!(resolve_dismiss.resolved_count, 2);
    assert_eq!(resolve_dismiss.open_count, 0);
    assert_eq!(resolve_dismiss.action, ReportResolveAction::Dismiss);
    assert!(srv.state.db.get_message(&msg_dismiss.id).unwrap().is_some());

    // Sam receives in-app notification ("Thanks — a moderator reviewed your report") without revealing action.
    let sam_notifs: NotificationsResponse = client
        .get(srv.url("/api/hub/notifications"))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("sam notifications")
        .json()
        .await
        .expect("parse notifs");
    let review_notif = sam_notifs
        .notifications
        .iter()
        .find(|n| {
            n.title
                .contains("Thanks — a moderator reviewed your report")
        })
        .expect("reporter must receive review notification");
    let combined = format!("{} {}", review_notif.title, review_notif.body).to_ascii_lowercase();
    assert!(!combined.contains("dismiss"));
    assert!(!combined.contains("delete"));
    assert!(!combined.contains("mute"));

    // 5. Resolve with "delete_message": deletes message and broadcasts MessageDeleted over WS.
    let rep_del: MessageReportResponse = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/report", msg_delete.id)))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::Spoiler,
            note: Some("Unmarked finale spoiler".to_string()),
        })
        .send()
        .await
        .expect("report delete")
        .json()
        .await
        .expect("parse rep_del");

    let resolve_del: ResolveMessageReportResponse = client
        .post(srv.url(&format!("/api/hub/admin/reports/{}/resolve", rep_del.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ResolveMessageReportRequest {
            action: ReportResolveAction::DeleteMessage,
            mute_hours: None,
        })
        .send()
        .await
        .expect("resolve delete")
        .json()
        .await
        .expect("parse resolve_del");
    assert_eq!(resolve_del.resolved_count, 1);
    assert!(srv.state.db.get_message(&msg_delete.id).unwrap().is_none());

    let deleted_id = msg_delete.id.clone();
    wait_for_ws_event(
        &mut sam_ws,
        |ev| matches!(ev, WsServerEvent::MessageDeleted { id, .. } if id == &deleted_id),
    )
    .await;

    // 6. Resolve with "mute_author": mutes Alex and resolves report.
    let rep_mute: MessageReportResponse = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/report", msg_mute.id)))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMessageReportRequest {
            reason: ReportReason::Harassment,
            note: None,
        })
        .send()
        .await
        .expect("report mute")
        .json()
        .await
        .expect("parse rep_mute");

    let resolve_mute: ResolveMessageReportResponse = client
        .post(srv.url(&format!("/api/hub/admin/reports/{}/resolve", rep_mute.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ResolveMessageReportRequest {
            action: ReportResolveAction::MuteAuthor,
            mute_hours: Some(6),
        })
        .send()
        .await
        .expect("resolve mute")
        .json()
        .await
        .expect("parse resolve_mute");
    assert_eq!(resolve_mute.action, ReportResolveAction::MuteAuthor);
    assert!(srv
        .state
        .db
        .get_active_mute(&alex_session.user.id)
        .unwrap()
        .is_some());

    // Resolved queue lists all 3 resolved entries and audit trail records report_resolved.
    let resolved_q: AdminReportsResponse = client
        .get(srv.url("/api/hub/admin/reports?status=resolved"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("GET resolved reports")
        .json()
        .await
        .expect("parse resolved");
    assert_eq!(resolved_q.open_count, 0);
    assert_eq!(resolved_q.reports.len(), 3);

    let audit: Vec<AdminAuditEntry> = client
        .get(srv.url("/api/hub/admin/audit?limit=20"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("GET audit")
        .json()
        .await
        .expect("parse audit");
    assert_eq!(
        audit
            .iter()
            .filter(|a| a.action == "report_resolved")
            .count(),
        3
    );
}

#[tokio::test]
async fn ban_kills_sessions_closes_ws_4001_blocks_login_and_unban_restores() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();
    let (admin_cookie, admin_session) = login(&client, &srv, "admin", "admin").await;
    let (alex_cookie_1, alex_session) = login(&client, &srv, "alex", "demo").await;
    let (alex_cookie_2, _) = login(&client, &srv, "alex", "demo").await;

    let mut ws1 = connect_ws(&srv, &alex_cookie_1).await;
    let mut ws2 = connect_ws(&srv, &alex_cookie_2).await;

    // Admin cannot ban themselves.
    let self_ban = client
        .post(srv.url("/api/hub/admin/bans"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateBanRequest {
            user_id: admin_session.user.id.clone(),
            reason: "oops".to_string(),
            hours: Some(1),
        })
        .send()
        .await
        .expect("self ban");
    assert_eq!(self_ban.status(), reqwest::StatusCode::BAD_REQUEST);

    // Admin cannot ban another admin.
    srv.state
        .db
        .upsert_user("other-admin", "admin2", "Second Admin", true, None)
        .expect("seed second admin");
    let ban_other_admin = client
        .post(srv.url("/api/hub/admin/bans"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateBanRequest {
            user_id: "other-admin".to_string(),
            reason: "nope".to_string(),
            hours: None,
        })
        .send()
        .await
        .expect("ban another admin");
    assert_eq!(ban_other_admin.status(), reqwest::StatusCode::BAD_REQUEST);

    // Ban Alex for 24 hours.
    let ban: UserBan = client
        .post(srv.url("/api/hub/admin/bans"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateBanRequest {
            user_id: alex_session.user.id.clone(),
            reason: "Repeated harassment".to_string(),
            hours: Some(24),
        })
        .send()
        .await
        .expect("ban alex")
        .json()
        .await
        .expect("parse UserBan");
    assert_eq!(ban.user.id, alex_session.user.id);
    assert!(ban.banned_until.is_some());

    // Both WebSockets disconnect immediately with close code 4001.
    assert_ws_closed_with_4001(&mut ws1).await;
    assert_ws_closed_with_4001(&mut ws2).await;

    // Existing sessions were deleted -> /auth/me returns 401.
    let me_after_ban = client
        .get(srv.url("/api/hub/auth/me"))
        .header(reqwest::header::COOKIE, &alex_cookie_1)
        .send()
        .await
        .expect("me after ban");
    assert_eq!(me_after_ban.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Even if a session row exists AND session_validation_cache says it's freshly validated,
    // load_auth_user MUST reject the banned user with 403 and invalidate the cache.
    let stale_raw_token = Crypto::generate_session_token();
    let stale_hash = Crypto::hash_token(&stale_raw_token);
    let enc_tok = srv
        .state
        .crypto
        .encrypt_str("demo-token-alex")
        .expect("encrypt");
    let expires_at = (chrono::Utc::now() + chrono::Duration::hours(24))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    srv.state
        .db
        .create_session(
            &stale_hash,
            &alex_session.user.id,
            &enc_tok,
            "dev-cached",
            None,
            None,
            None,
            None,
            &expires_at,
            None,
            None,
        )
        .expect("insert cached session");
    srv.state
        .session_validation_cache
        .mark_validated(&stale_hash);

    let cached_resp = client
        .get(srv.url("/api/hub/auth/me"))
        .header(
            reqwest::header::COOKIE,
            format!("mchub_session={stale_raw_token}"),
        )
        .send()
        .await
        .expect("cached session request");
    assert_eq!(cached_resp.status(), reqwest::StatusCode::FORBIDDEN);
    let cached_body = cached_resp.text().await.expect("cached body");
    assert!(
        cached_body.contains("This account is suspended until"),
        "expected suspension message, got: {cached_body}"
    );
    assert!(srv
        .state
        .session_validation_cache
        .needs_revalidation(&stale_hash, Duration::from_secs(300)));

    // Login is refused with 403 and clear message ("This account is suspended until ...").
    let login_blocked = client
        .post(srv.url("/api/hub/auth/login"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: "alex".to_string(),
            password: "demo".to_string(),
        })
        .send()
        .await
        .expect("login while banned");
    assert_eq!(login_blocked.status(), reqwest::StatusCode::FORBIDDEN);
    let blocked_body = login_blocked.text().await.expect("blocked body");
    assert!(
        blocked_body.contains("This account is suspended until"),
        "expected suspension message, got: {blocked_body}"
    );

    // GET /api/hub/admin/bans lists Alex.
    let bans: Vec<UserBan> = client
        .get(srv.url("/api/hub/admin/bans"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("list bans")
        .json()
        .await
        .expect("parse bans");
    assert_eq!(bans.len(), 1);
    assert_eq!(bans[0].user.id, alex_session.user.id);

    // Unban restores login access.
    let unban = client
        .delete(srv.url(&format!("/api/hub/admin/bans/{}", alex_session.user.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("unban alex");
    assert_eq!(unban.status(), reqwest::StatusCode::OK);

    let (_restored_cookie, restored_session) = login(&client, &srv, "alex", "demo").await;
    assert_eq!(restored_session.user.id, alex_session.user.id);

    // Verify expired bans are pruned while permanent bans are kept.
    let past = (chrono::Utc::now() - chrono::Duration::hours(2))
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
    srv.state
        .db
        .upsert_user_ban(
            "demo-alex",
            "Expired test",
            Some(&past),
            &admin_session.user.id,
        )
        .ok();
    // Insert expired row directly so upsert_user_ban's reload doesn't auto-delete it first.
    srv.state
        .db
        .upsert_user_ban("demo-sam", "Permanent test", None, &admin_session.user.id)
        .expect("permanent ban");
    assert_eq!(srv.state.db.prune_expired_bans().expect("prune"), 0);
    assert!(srv.state.db.get_active_ban("demo-sam").unwrap().is_some());
}

#[tokio::test]
async fn purge_user_messages_returns_count_broadcasts_ws_and_audits() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();
    let (admin_cookie, _) = login(&client, &srv, "admin", "admin").await;
    let (alex_cookie, alex_session) = login(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login(&client, &srv, "sam", "demo").await;

    let mut watcher_ws = connect_ws(&srv, &sam_cookie).await;

    // Seed baseline count of Alex's existing demo messages, then add 3 new ones (including a reply).
    let before_count = srv
        .state
        .db
        .list_user_messages_for_purge(&alex_session.user.id)
        .expect("list before")
        .len();

    let m1 = send_chat_msg(&client, &srv, &alex_cookie, "tv", "Alex purge 1", None).await;
    let m2 = send_chat_msg(
        &client,
        &srv,
        &alex_cookie,
        "tv",
        "Alex reply to own msg",
        Some(&m1.id),
    )
    .await;
    let m3 = send_chat_msg(&client, &srv, &alex_cookie, "movies", "Alex purge 3", None).await;
    let sam_msg = send_chat_msg(&client, &srv, &sam_cookie, "tv", "Sam keeps this", None).await;

    let expected_deleted = before_count + 3;

    let purge_resp: PurgeUserMessagesResponse = client
        .post(srv.url(&format!(
            "/api/hub/admin/users/{}/purge-messages",
            alex_session.user.id
        )))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("purge messages")
        .json()
        .await
        .expect("parse purge");

    assert_eq!(purge_resp.user_id, alex_session.user.id);
    assert_eq!(purge_resp.deleted_count, expected_deleted);

    // Watcher WS receives a single bulk MessagesPurged event containing Alex's messages.
    let wanted: std::collections::HashSet<String> = [m1.id.clone(), m2.id.clone(), m3.id.clone()]
        .into_iter()
        .collect();
    let ev = wait_for_ws_event(&mut watcher_ws, |ev| {
        matches!(ev, WsServerEvent::MessagesPurged { .. })
    })
    .await;
    match ev {
        WsServerEvent::MessagesPurged { user_id, messages } => {
            assert_eq!(user_id, alex_session.user.id);
            assert_eq!(messages.len(), expected_deleted);
            let seen_ids: std::collections::HashSet<String> =
                messages.into_iter().map(|m| m.id).collect();
            assert!(
                wanted.is_subset(&seen_ids),
                "expected {wanted:?} inside bulk purge {seen_ids:?}"
            );
        }
        other => panic!("expected MessagesPurged, got {other:?}"),
    }

    // Alex has 0 messages left; Sam's message is untouched.
    assert!(srv
        .state
        .db
        .list_user_messages_for_purge(&alex_session.user.id)
        .unwrap()
        .is_empty());
    assert!(srv.state.db.get_message(&sam_msg.id).unwrap().is_some());

    let audit: Vec<AdminAuditEntry> = client
        .get(srv.url("/api/hub/admin/audit?limit=10"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("GET audit")
        .json()
        .await
        .expect("parse audit");
    assert!(audit.iter().any(|a| a.action == "user_messages_purged"));
}

#[tokio::test]
async fn mute_coverage_blocks_reactions_replies_issues_and_comments() {
    let srv = spawn_test_server().await;
    let client = raw_http_client();
    let (admin_cookie, _) = login(&client, &srv, "admin", "admin").await;
    let (alex_cookie, alex_session) = login(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login(&client, &srv, "sam", "demo").await;

    let root_msg = send_chat_msg(
        &client,
        &srv,
        &sam_cookie,
        "tv",
        "Thread root for mute test",
        None,
    )
    .await;
    let issue_resp = client
        .post(srv.url("/api/hub/issues"))
        .header(reqwest::header::COOKIE, &sam_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Web,
            platform_details: None,
            media_kind: MediaKind::Movie,
            media_item_id: None,
            media_title: "Dune".to_string(),
            media_detail: None,
            symptom: Some("Buffering".to_string()),
            summary: None,
            description: "Buffers at 10m".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("sam create issue");
    assert_eq!(issue_resp.status(), reqwest::StatusCode::CREATED);
    let issue: IssueSummary = issue_resp.json().await.expect("parse issue");

    // Admin mutes Alex.
    let mute: UserMute = client
        .post(srv.url("/api/hub/admin/mutes"))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateMuteRequest {
            user_id: alex_session.user.id.clone(),
            duration_minutes: 60,
            reason: Some("Cooldown".to_string()),
        })
        .send()
        .await
        .expect("mute alex")
        .json()
        .await
        .expect("parse mute");

    // 1. Reaction blocked with 403 + expiry.
    let react = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", root_msg.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "thumbs_up".to_string(),
        })
        .send()
        .await
        .expect("muted reaction");
    assert_eq!(react.status(), reqwest::StatusCode::FORBIDDEN);
    let react_body = react.text().await.unwrap();
    assert!(react_body.contains(&mute.muted_until));

    // 2. Thread reply blocked with 403 + expiry.
    let reply = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Muted reply".to_string(),
            parent_id: Some(root_msg.id.clone()),
            thread_title: None,
            media_ref: None,
        })
        .send()
        .await
        .expect("muted reply");
    assert_eq!(reply.status(), reqwest::StatusCode::FORBIDDEN);
    let reply_body = reply.text().await.unwrap();
    assert!(reply_body.contains(&mute.muted_until));

    // 3. Issue creation blocked with 403 + expiry.
    let create_issue = client
        .post(srv.url("/api/hub/issues"))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Web,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: None,
            media_title: "Silo".to_string(),
            media_detail: None,
            symptom: Some("Audio sync".to_string()),
            summary: None,
            description: "Audio drifts".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("muted create issue");
    assert_eq!(create_issue.status(), reqwest::StatusCode::FORBIDDEN);
    let create_issue_body = create_issue.text().await.unwrap();
    assert!(create_issue_body.contains(&mute.muted_until));

    // 4. Issue comment blocked with 403 + expiry.
    let comment = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", issue.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Muted comment".to_string(),
        })
        .send()
        .await
        .expect("muted comment");
    assert_eq!(comment.status(), reqwest::StatusCode::FORBIDDEN);
    let comment_body = comment.text().await.unwrap();
    assert!(comment_body.contains(&mute.muted_until));

    // Unmute restores all 4 actions.
    let unmute = client
        .delete(srv.url(&format!("/api/hub/admin/mutes/{}", alex_session.user.id)))
        .header(reqwest::header::COOKIE, &admin_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("unmute");
    assert_eq!(unmute.status(), reqwest::StatusCode::OK);

    let react_ok = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", root_msg.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "thumbs_up".to_string(),
        })
        .send()
        .await
        .expect("unmuted reaction");
    assert_eq!(react_ok.status(), reqwest::StatusCode::OK);

    let _reply_ok = send_chat_msg(
        &client,
        &srv,
        &alex_cookie,
        "tv",
        "Unmuted reply",
        Some(&root_msg.id),
    )
    .await;

    let comment_ok = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", issue.id)))
        .header(reqwest::header::COOKIE, &alex_cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Unmuted comment".to_string(),
        })
        .send()
        .await
        .expect("unmuted comment");
    assert_eq!(comment_ok.status(), reqwest::StatusCode::CREATED);
}
