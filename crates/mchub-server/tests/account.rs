use std::{net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};

use axum::http::{header, HeaderValue};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use futures::StreamExt;
use mchub_models::{
    AccountExport, AdminAuditEntry, ChannelMessagesResponse, ChatMessage,
    CreateIssueCommentRequest, CreateIssueRequest, DeleteAccountDataRequest,
    DeleteAccountDataResponse, DeviceFormFactor, IssueDetailResponse, IssueSeverity, LoginRequest,
    MediaKind, MediaRef, NotificationKind, NotificationPrefs, NotificationPrefsResponse,
    NotificationsResponse, Platform, SendMessageRequest, SessionResponse, ToggleReactionRequest,
    UpdateNotificationPrefsRequest, UpdateWorkspaceStateRequest, UpsertDraftRequest, WsServerEvent,
};
use mchub_server::{
    build_router,
    config::Config,
    crypto::Crypto,
    db::{
        Db, RetentionPolicy, FORMER_MEMBER_DISPLAY_NAME, FORMER_MEMBER_USER_ID,
        LATEST_SCHEMA_VERSION, MESSAGE_REMOVED_BODY,
    },
    notifications::notify_user,
    state::AppState,
};
use rusqlite::{params, Connection};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{
    client::IntoClientRequest, protocol::frame::coding::CloseCode, Message as WsMsg,
};

struct TestServer {
    addr: SocketAddr,
    origin: String,
    data_dir: PathBuf,
    state: Arc<AppState>,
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
        .header(
            reqwest::header::USER_AGENT,
            "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Firefox/132.0",
        )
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

async fn wait_for_ws_event<F>(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    timeout: Duration,
    mut pred: F,
) -> Option<WsServerEvent>
where
    F: FnMut(&WsServerEvent) -> bool,
{
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => return None,
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(text))) => {
                        if let Ok(ev) = serde_json::from_str::<WsServerEvent>(&text) {
                            if pred(&ev) {
                                return Some(ev);
                            }
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    _ => return None,
                }
            }
        }
    }
}

async fn assert_ws_closed_4001(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("WebSocket did not close with 4001"),
            msg = ws.next() => {
                match msg {
                    Some(Ok(WsMsg::Close(Some(frame)))) => {
                        assert_eq!(frame.code, CloseCode::Library(4001));
                        assert_eq!(frame.reason, "session_revoked");
                        return;
                    }
                    Some(Ok(WsMsg::Close(None))) | None => panic!("WebSocket closed without 4001 frame"),
                    Some(Ok(WsMsg::Text(_))) | Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WS frame waiting for 4001 close: {other:?}"),
                }
            }
        }
    }
}

#[tokio::test]
async fn notification_prefs_persist_push_and_suppress_per_kind() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = raw_http_client();

    let (cookie_alex, sess_alex) = login(&client, &srv, "alex", "demo").await;
    let mut ws_alex = connect_ws(&srv, &cookie_alex).await;

    // 1. Defaults are all enabled with Cache-Control: no-store.
    let get_resp = client
        .get(srv.url("/api/hub/notifications/prefs"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("get prefs");
    assert_eq!(get_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        get_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let initial: NotificationPrefsResponse = get_resp.json().await.expect("parse initial prefs");
    assert_eq!(initial.prefs, NotificationPrefs::default());

    // 2. PUT enforces CSRF.
    let csrf_fail = client
        .put(srv.url("/api/hub/notifications/prefs"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .json(&UpdateNotificationPrefsRequest {
            mention: Some(false),
            ..Default::default()
        })
        .send()
        .await
        .expect("put prefs without origin");
    assert_eq!(csrf_fail.status(), reqwest::StatusCode::FORBIDDEN);

    // 3. Disable mention + seerr_available; persists and broadcasts NotificationPrefsUpdated to user's devices.
    let put_resp = client
        .put(srv.url("/api/hub/notifications/prefs"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateNotificationPrefsRequest {
            mention: Some(false),
            seerr_available: Some(false),
            ..Default::default()
        })
        .send()
        .await
        .expect("put prefs");
    assert_eq!(put_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        put_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let updated: NotificationPrefsResponse = put_resp.json().await.expect("parse updated prefs");
    assert!(!updated.prefs.mention);
    assert!(!updated.prefs.seerr_available);
    assert!(updated.prefs.thread_reply);
    assert!(updated.prefs.issue_status);
    assert!(updated.prefs.issue_comment);
    assert!(updated.updated_at.is_some());

    let ws_ev = wait_for_ws_event(&mut ws_alex, Duration::from_secs(2), |ev| {
        matches!(ev, WsServerEvent::NotificationPrefsUpdated { .. })
    })
    .await
    .expect("expected NotificationPrefsUpdated WS event");
    assert_eq!(
        ws_ev,
        WsServerEvent::NotificationPrefsUpdated {
            prefs: updated.prefs
        }
    );

    // Re-read confirms persistence.
    let reloaded: NotificationPrefsResponse = client
        .get(srv.url("/api/hub/notifications/prefs"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("reload prefs")
        .json()
        .await
        .expect("parse reloaded prefs");
    assert_eq!(reloaded.prefs, updated.prefs);

    // 4. Suppressed kinds are NEVER inserted or pushed; enabled kinds still are.
    notify_user(
        &srv.state,
        &sess_alex.user.id,
        NotificationKind::Mention,
        "Suppressed mention",
        "Should not arrive",
        "/discuss",
        Some("demo-sam"),
    );
    notify_user(
        &srv.state,
        &sess_alex.user.id,
        NotificationKind::SeerrAvailable,
        "Suppressed seerr",
        "Should not arrive",
        "/",
        None,
    );
    notify_user(
        &srv.state,
        &sess_alex.user.id,
        NotificationKind::ThreadReply,
        "Allowed reply",
        "Should arrive",
        "/discuss",
        Some("demo-sam"),
    );
    notify_user(
        &srv.state,
        &sess_alex.user.id,
        NotificationKind::IssueStatus,
        "Allowed issue status",
        "Should arrive",
        "/issues",
        Some("demo-admin"),
    );
    notify_user(
        &srv.state,
        &sess_alex.user.id,
        NotificationKind::IssueComment,
        "Allowed issue comment",
        "Should arrive",
        "/issues",
        Some("demo-admin"),
    );

    // Collect notifications from WS: we must get ThreadReply, IssueStatus, IssueComment and NEVER Mention or SeerrAvailable.
    let mut got_kinds = Vec::new();
    while got_kinds.len() < 3 {
        let ev = wait_for_ws_event(&mut ws_alex, Duration::from_secs(2), |e| {
            matches!(e, WsServerEvent::NotificationCreated { .. })
        })
        .await
        .expect("expected enabled NotificationCreated event");
        if let WsServerEvent::NotificationCreated { notification } = ev {
            assert_ne!(notification.kind, NotificationKind::Mention);
            assert_ne!(notification.kind, NotificationKind::SeerrAvailable);
            got_kinds.push(notification.kind);
        }
    }
    assert!(got_kinds.contains(&NotificationKind::ThreadReply));
    assert!(got_kinds.contains(&NotificationKind::IssueStatus));
    assert!(got_kinds.contains(&NotificationKind::IssueComment));

    // Verify DB notifications list contains none of the suppressed titles.
    let list_resp: NotificationsResponse = client
        .get(srv.url("/api/hub/notifications?limit=50"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("list notifications")
        .json()
        .await
        .expect("parse notifications");
    assert!(!list_resp
        .notifications
        .iter()
        .any(|n| n.title == "Suppressed mention" || n.title == "Suppressed seerr"));
    assert!(list_resp
        .notifications
        .iter()
        .any(|n| n.title == "Allowed reply"));
    assert!(list_resp
        .notifications
        .iter()
        .any(|n| n.title == "Allowed issue status"));
    assert!(list_resp
        .notifications
        .iter()
        .any(|n| n.title == "Allowed issue comment"));
}

#[tokio::test]
async fn account_export_contains_expected_sections_and_no_secrets() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = raw_http_client();

    let (cookie_alex, sess_alex) = login(&client, &srv, "alex", "demo").await;
    let (cookie_sam, sess_sam) = login(&client, &srv, "sam", "demo").await;

    let raw_token_alex = cookie_alex.strip_prefix("mchub_session=").unwrap();
    let hash_alex = Crypto::hash_token(raw_token_alex);

    // Seed alex's workspace state, device, draft, message, reaction, issue, comment, vote, notification, and prefs.
    srv.state
        .db
        .upsert_device_presence(
            &sess_alex.user.id,
            "dev_alex-laptop",
            "Alex MacBook",
            DeviceFormFactor::Desktop,
            "/discuss",
            "Chat",
        )
        .expect("upsert alex device");
    srv.state
        .db
        .upsert_device_presence(
            &sess_sam.user.id,
            "dev_sam-phone",
            "Sam Secret Phone",
            DeviceFormFactor::Phone,
            "/",
            "Home",
        )
        .expect("upsert sam device");

    let _ = client
        .put(srv.url("/api/hub/sync/state"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "dev_alex-laptop".to_string(),
            device_label: "Alex MacBook".to_string(),
            form_factor: DeviceFormFactor::Desktop,
            theme: Some("light".to_string()),
            ..Default::default()
        })
        .send()
        .await
        .expect("update workspace state");

    let _ = client
        .put(srv.url("/api/hub/sync/drafts"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpsertDraftRequest {
            scope: "discuss:channel:tv".to_string(),
            payload_json: "{\"body\":\"Alex unsent note\"}".to_string(),
            device_id: "dev_alex-laptop".to_string(),
            device_label: "Alex MacBook".to_string(),
        })
        .send()
        .await
        .expect("upsert alex draft");

    let _ = client
        .put(srv.url("/api/hub/sync/drafts"))
        .header(reqwest::header::COOKIE, &cookie_sam)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpsertDraftRequest {
            scope: "discuss:channel:movies".to_string(),
            payload_json: "{\"body\":\"SAM_PRIVATE_DRAFT_DO_NOT_LEAK\"}".to_string(),
            device_id: "dev_sam-phone".to_string(),
            device_label: "Sam Secret Phone".to_string(),
        })
        .send()
        .await
        .expect("upsert sam draft");

    let msg: ChatMessage = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Alex export test message".to_string(),
            parent_id: None,
            thread_title: Some("Export topic".to_string()),
            media_ref: Some(MediaRef {
                item_id: Some("demo-show-severance".to_string()),
                title: "Severance".to_string(),
                kind: MediaKind::Series,
                subtitle: None,
                year: Some(2022),
                tmdb_id: None,
            }),
        })
        .send()
        .await
        .expect("create chat message")
        .json()
        .await
        .expect("parse chat message");

    let react_resp = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", msg.id)))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "thumbs_up".to_string(),
        })
        .send()
        .await
        .expect("toggle reaction");
    assert_eq!(react_resp.status(), reqwest::StatusCode::OK);

    let issue_resp = client
        .post(srv.url("/api/hub/issues"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: Some("Living Room Apple TV".to_string()),
            media_kind: MediaKind::Movie,
            media_item_id: Some("demo-movie-dune2".to_string()),
            media_title: "Dune: Part Two".to_string(),
            media_detail: None,
            symptom: Some("Audio out of sync".to_string()),
            summary: Some("Alex export issue summary".to_string()),
            description: "Audio drifts after 20 minutes.".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue");
    assert_eq!(issue_resp.status(), reqwest::StatusCode::CREATED);
    let created_issue: mchub_models::IssueSummary = issue_resp.json().await.expect("parse issue");

    let _ = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", created_issue.id)))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Alex export comment".to_string(),
        })
        .send()
        .await
        .expect("create issue comment");

    let _ = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", created_issue.id)))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("vote on issue");

    let _ = client
        .put(srv.url("/api/hub/notifications/prefs"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateNotificationPrefsRequest {
            issue_comment: Some(false),
            ..Default::default()
        })
        .send()
        .await
        .expect("update prefs");

    notify_user(
        &srv.state,
        &sess_alex.user.id,
        NotificationKind::Mention,
        "Alex export notification",
        "Visible in alex export",
        "/discuss",
        Some(&sess_sam.user.id),
    );
    notify_user(
        &srv.state,
        &sess_sam.user.id,
        NotificationKind::Mention,
        "SAM_PRIVATE_NOTIFICATION_DO_NOT_LEAK",
        "Private to sam",
        "/discuss",
        Some(&sess_alex.user.id),
    );

    // Download export.
    let export_resp = client
        .get(srv.url("/api/hub/account/export"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("export request");
    assert_eq!(export_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        export_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let expected_date = Utc::now().format("%Y-%m-%d").to_string();
    let expected_disp = format!("attachment; filename=\"mchub-export-alex-{expected_date}.json\"");
    assert_eq!(
        export_resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some(expected_disp.as_str())
    );

    let raw_text = export_resp.text().await.expect("read export body");

    // Secret & cross-user isolation assertions on raw payload.
    for forbidden in [
        "jf_token",
        "jf_token_enc",
        "jf_access_token",
        "demo-token-alex",
        "seerr_cookies",
        "seerr_cookies_enc",
        "mchub_demo_seerr",
        "token_hash",
        raw_token_alex,
        hash_alex.as_str(),
        "SAM_PRIVATE_DRAFT_DO_NOT_LEAK",
        "SAM_PRIVATE_NOTIFICATION_DO_NOT_LEAK",
        "Sam Secret Phone",
    ] {
        assert!(
            !raw_text.contains(forbidden),
            "export must never contain `{forbidden}`"
        );
    }

    // Parse and verify every expected section.
    let parsed: AccountExport = serde_json::from_str(&raw_text).expect("parse AccountExport JSON");
    assert_eq!(parsed.profile.id, sess_alex.user.id);
    assert_eq!(parsed.profile.username, "alex");
    assert_eq!(parsed.sessions.len(), 1);
    assert!(parsed.sessions[0].is_current);
    assert_ne!(parsed.sessions[0].id, hash_alex);
    assert_ne!(parsed.sessions[0].id, raw_token_alex);
    assert!(parsed
        .devices
        .iter()
        .any(|d| d.device_id == "dev_alex-laptop"));
    assert_eq!(parsed.workspace_state.theme, "light");
    assert!(parsed
        .drafts
        .iter()
        .any(|d| d.scope == "discuss:channel:tv" && d.payload_json.contains("Alex unsent note")));
    assert!(parsed
        .chat_messages
        .iter()
        .any(|m| m.id == msg.id && m.body == "Alex export test message"));
    assert!(parsed
        .chat_reactions
        .iter()
        .any(|r| r.message_id == msg.id && r.reaction == "thumbs_up"));
    assert!(parsed
        .reported_issues
        .iter()
        .any(|i| i.id == created_issue.id && i.summary == "Alex export issue summary"));
    assert!(parsed
        .issue_comments
        .iter()
        .any(|c| c.issue_id == created_issue.id && c.body == "Alex export comment"));
    assert!(parsed
        .issue_votes
        .iter()
        .any(|v| v.issue_id == created_issue.id));
    assert!(parsed
        .notifications
        .iter()
        .any(|n| n.title == "Alex export notification"));
    assert!(!parsed.notification_prefs.issue_comment);
    assert!(parsed.notification_prefs.mention);
}

#[tokio::test]
async fn account_export_rate_limited_to_three_per_hour() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = raw_http_client();

    let (cookie_alex, _) = login(&client, &srv, "alex", "demo").await;
    let (cookie_sam, _) = login(&client, &srv, "sam", "demo").await;

    for i in 1..=3 {
        let resp = client
            .get(srv.url("/api/hub/account/export"))
            .header(reqwest::header::COOKIE, &cookie_alex)
            .send()
            .await
            .expect("export attempt");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::OK,
            "export #{i} should succeed"
        );
    }

    let blocked = client
        .get(srv.url("/api/hub/account/export"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("4th export attempt");
    assert_eq!(blocked.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    // Rate limit is per user: sam is unaffected.
    let sam_resp = client
        .get(srv.url("/api/hub/account/export"))
        .header(reqwest::header::COOKIE, &cookie_sam)
        .send()
        .await
        .expect("sam export");
    assert_eq!(sam_resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn account_delete_rejects_wrong_password_wrong_username_and_enforces_csrf() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = raw_http_client();

    let (cookie_alex, _) = login(&client, &srv, "alex", "demo").await;

    // 1. Missing Origin -> 403.
    let no_origin = client
        .post(srv.url("/api/hub/account/delete"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .json(&DeleteAccountDataRequest {
            confirm_username: "alex".to_string(),
            password: "demo".to_string(),
        })
        .send()
        .await
        .expect("delete without origin");
    assert_eq!(no_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // 2. Evil Origin -> 403.
    let evil_origin = client
        .post(srv.url("/api/hub/account/delete"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, "https://evil.example.com")
        .json(&DeleteAccountDataRequest {
            confirm_username: "alex".to_string(),
            password: "demo".to_string(),
        })
        .send()
        .await
        .expect("delete with evil origin");
    assert_eq!(evil_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // 3. Wrong confirm_username -> 400.
    let wrong_user = client
        .post(srv.url("/api/hub/account/delete"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&DeleteAccountDataRequest {
            confirm_username: "sam".to_string(),
            password: "demo".to_string(),
        })
        .send()
        .await
        .expect("delete with wrong username");
    assert_eq!(wrong_user.status(), reqwest::StatusCode::BAD_REQUEST);

    // 4. Wrong password -> 401.
    let wrong_pw = client
        .post(srv.url("/api/hub/account/delete"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&DeleteAccountDataRequest {
            confirm_username: "alex".to_string(),
            password: "wrong-password".to_string(),
        })
        .send()
        .await
        .expect("delete with wrong password");
    assert_eq!(wrong_pw.status(), reqwest::StatusCode::UNAUTHORIZED);

    // Session and account remain completely intact after rejected attempts.
    let me = client
        .get(srv.url("/api/hub/auth/me"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("me after failed delete attempts");
    assert_eq!(me.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn account_delete_removes_data_anonymizes_content_closes_sockets_and_allows_fresh_relogin() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = raw_http_client();

    let (cookie_alex_1, sess_alex) = login(&client, &srv, "alex", "demo").await;
    let (cookie_alex_2, _) = login(&client, &srv, "alex", "demo").await;
    let (cookie_sam, _) = login(&client, &srv, "sam", "demo").await;
    let (cookie_admin, _) = login(&client, &srv, "admin", "admin").await;

    let mut ws_1 = connect_ws(&srv, &cookie_alex_1).await;
    let mut ws_2 = connect_ws(&srv, &cookie_alex_2).await;

    // Seed alex personal & shared content.
    srv.state
        .db
        .upsert_device_presence(
            &sess_alex.user.id,
            "dev_alex-delete-test",
            "Alex Tablet",
            DeviceFormFactor::Tablet,
            "/",
            "Home",
        )
        .expect("seed device");
    let _ = client
        .put(srv.url("/api/hub/sync/state"))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateWorkspaceStateRequest {
            device_id: "dev_alex-delete-test".to_string(),
            device_label: "Alex Tablet".to_string(),
            form_factor: DeviceFormFactor::Tablet,
            theme: Some("light".to_string()),
            ..Default::default()
        })
        .send()
        .await
        .expect("seed workspace");
    let _ = client
        .put(srv.url("/api/hub/sync/drafts"))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpsertDraftRequest {
            scope: "discuss:channel:tv".to_string(),
            payload_json: "{\"body\":\"draft to delete\"}".to_string(),
            device_id: "dev_alex-delete-test".to_string(),
            device_label: "Alex Tablet".to_string(),
        })
        .send()
        .await
        .expect("seed draft");
    let _ = client
        .put(srv.url("/api/hub/notifications/prefs"))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&UpdateNotificationPrefsRequest {
            mention: Some(false),
            ..Default::default()
        })
        .send()
        .await
        .expect("seed prefs");
    notify_user(
        &srv.state,
        &sess_alex.user.id,
        NotificationKind::ThreadReply,
        "Notification to delete",
        "Bye",
        "/discuss",
        None,
    );

    let chat_msg: ChatMessage = client
        .post(srv.url("/api/hub/chat/channels/tv/messages"))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&SendMessageRequest {
            body: "Sensitive chat message from Alex".to_string(),
            parent_id: None,
            thread_title: Some("Alex personal thread title".to_string()),
            media_ref: Some(MediaRef {
                item_id: Some("demo-show-severance".to_string()),
                title: "Severance".to_string(),
                kind: MediaKind::Series,
                subtitle: None,
                year: Some(2022),
                tmdb_id: None,
            }),
        })
        .send()
        .await
        .expect("create message")
        .json()
        .await
        .expect("parse message");

    let react_resp = client
        .post(srv.url(&format!("/api/hub/chat/messages/{}/reactions", chat_msg.id)))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&ToggleReactionRequest {
            reaction: "fire".to_string(),
        })
        .send()
        .await
        .expect("react");
    assert_eq!(react_resp.status(), reqwest::StatusCode::OK);

    let _ = client
        .post(srv.url("/api/hub/chat/channels/tv/read"))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&serde_json::json!({ "last_read_message_id": chat_msg.id }))
        .send()
        .await
        .expect("mark channel read");

    let issue: mchub_models::IssueSummary = client
        .post(srv.url("/api/hub/issues"))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::Roku,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: Some("demo-show-silo".to_string()),
            media_title: "Silo".to_string(),
            media_detail: None,
            symptom: Some("Missing subtitles".to_string()),
            summary: Some("Silo subtitles missing on Roku".to_string()),
            description: "Household issue that should stay.".to_string(),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue")
        .json()
        .await
        .expect("parse issue");

    let _ = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", issue.id)))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Personal comment by Alex".to_string(),
        })
        .send()
        .await
        .expect("create comment");

    let _ = client
        .post(srv.url(&format!("/api/hub/issues/{}/vote", issue.id)))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("vote");

    {
        let conn = Connection::open(srv.sqlite_path()).expect("open sqlite for snapshot seed");
        conn.execute(
            "UPDATE issues SET playback_snapshot_json = ?1 WHERE id = ?2",
            params![
                r#"{"session_id":"s-secret","device_name":"Alex Phone"}"#,
                &issue.id
            ],
        )
        .expect("seed playback snapshot");
    }
    let mut ws_watcher = connect_ws(&srv, &cookie_sam).await;

    // Delete Alex's McHub data!
    let del_resp = client
        .post(srv.url("/api/hub/account/delete"))
        .header(reqwest::header::COOKIE, &cookie_alex_1)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .json(&DeleteAccountDataRequest {
            confirm_username: "alex".to_string(),
            password: "demo".to_string(),
        })
        .send()
        .await
        .expect("delete account data");
    assert_eq!(del_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        del_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let set_cookie = del_resp
        .headers()
        .get(reqwest::header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(set_cookie.contains("Max-Age=0"));
    let del_body: DeleteAccountDataResponse = del_resp.json().await.expect("parse delete resp");
    assert!(del_body.ok);

    // Both sockets close immediately with 4001.
    assert_ws_closed_4001(&mut ws_1).await;
    assert_ws_closed_4001(&mut ws_2).await;

    // Connected bystanders receive a UserContentAnonymized tombstone broadcast.
    let anon_ev = wait_for_ws_event(&mut ws_watcher, Duration::from_secs(3), |ev| {
        matches!(ev, WsServerEvent::UserContentAnonymized { .. })
    })
    .await
    .expect("expected UserContentAnonymized WS broadcast");
    match anon_ev {
        WsServerEvent::UserContentAnonymized {
            user_id,
            former_member,
            removed_body,
            ..
        } => {
            assert_eq!(user_id, sess_alex.user.id);
            assert_eq!(former_member.username, "former-member");
            assert_eq!(removed_body, mchub_server::db::MESSAGE_REMOVED_BODY);
        }
        other => panic!("unexpected WS event: {other:?}"),
    }

    // Both old sessions are dead.
    for cookie in [&cookie_alex_1, &cookie_alex_2] {
        let me = client
            .get(srv.url("/api/hub/auth/me"))
            .header(reqwest::header::COOKIE, cookie)
            .send()
            .await
            .expect("me after delete");
        assert_eq!(me.status(), reqwest::StatusCode::UNAUTHORIZED);
    }

    // Verify all personal rows are gone in SQLite.
    {
        let conn = Connection::open(srv.sqlite_path()).expect("open sqlite");
        for (table, col) in [
            ("users", "id"),
            ("sessions", "user_id"),
            ("user_drafts", "user_id"),
            ("user_draft_revisions", "user_id"),
            ("user_workspace_state", "user_id"),
            ("user_devices", "user_id"),
            ("notifications", "user_id"),
            ("user_notification_prefs", "user_id"),
            ("chat_reactions", "user_id"),
            ("channel_read_state", "user_id"),
            ("issue_votes", "user_id"),
        ] {
            let count: i64 = conn
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE {col} = ?1"),
                    params![&sess_alex.user.id],
                    |r| r.get(0),
                )
                .unwrap_or_else(|e| panic!("count {table}: {e}"));
            assert_eq!(count, 0, "expected 0 rows in {table} for deleted user");
        }
        let scrubbed_snapshot: Option<String> = conn
            .query_row(
                "SELECT playback_snapshot_json FROM issues WHERE id = ?1",
                params![&issue.id],
                |r| r.get(0),
            )
            .expect("query issue playback snapshot");
        assert!(
            scrubbed_snapshot.is_none(),
            "expected playback_snapshot_json to be scrubbed on account deletion"
        );
    }

    // Verify anonymization as another household member (sam).
    let msgs_resp: ChannelMessagesResponse = client
        .get(srv.url("/api/hub/chat/channels/tv/messages?limit=50"))
        .header(reqwest::header::COOKIE, &cookie_sam)
        .send()
        .await
        .expect("sam list messages")
        .json()
        .await
        .expect("parse messages");
    let anon_msg = msgs_resp
        .messages
        .iter()
        .find(|m| m.id == chat_msg.id)
        .expect("anonymized message still present");
    assert_eq!(anon_msg.author.id, FORMER_MEMBER_USER_ID);
    assert_eq!(anon_msg.author.display_name, FORMER_MEMBER_DISPLAY_NAME);
    assert_eq!(anon_msg.body, MESSAGE_REMOVED_BODY);
    assert_eq!(anon_msg.media_ref, None);
    assert_eq!(anon_msg.thread_title, None);

    let issue_detail: IssueDetailResponse = client
        .get(srv.url(&format!("/api/hub/issues/{}", issue.id)))
        .header(reqwest::header::COOKIE, &cookie_sam)
        .send()
        .await
        .expect("sam get issue")
        .json()
        .await
        .expect("parse issue detail");
    assert_eq!(issue_detail.issue.summary, "Silo subtitles missing on Roku");
    assert_eq!(issue_detail.issue.reporter.id, FORMER_MEMBER_USER_ID);
    assert_eq!(
        issue_detail.issue.reporter.display_name,
        FORMER_MEMBER_DISPLAY_NAME
    );
    assert_eq!(issue_detail.issue.vote_count, 0);
    assert_eq!(issue_detail.comments.len(), 1);
    assert_eq!(issue_detail.comments[0].author.id, FORMER_MEMBER_USER_ID);
    assert_eq!(
        issue_detail.comments[0].author.display_name,
        FORMER_MEMBER_DISPLAY_NAME
    );
    assert_eq!(issue_detail.comments[0].body, MESSAGE_REMOVED_BODY);

    // Verify privacy-preserving audit log entry contains no personal info.
    let audit_entries: Vec<AdminAuditEntry> = client
        .get(srv.url("/api/hub/admin/audit?limit=20"))
        .header(reqwest::header::COOKIE, &cookie_admin)
        .send()
        .await
        .expect("list audit")
        .json()
        .await
        .expect("parse audit");
    let del_audit = audit_entries
        .iter()
        .find(|a| a.action == "account_data_deleted")
        .expect("account_data_deleted audit entry");
    let audit_blob = serde_json::to_string(del_audit).expect("serialize audit entry");
    for pii in ["alex", "Alex Rivera", "demo-alex"] {
        assert!(
            !audit_blob.contains(pii),
            "audit entry must not contain PII `{pii}`: {audit_blob}"
        );
    }

    // Verify Jellyfin account is untouched and signing in again starts a fresh McHub profile!
    let (fresh_cookie, fresh_sess) = login(&client, &srv, "alex", "demo").await;
    assert_eq!(fresh_sess.user.id, sess_alex.user.id);
    assert_eq!(fresh_sess.user.username, "alex");

    let fresh_prefs: NotificationPrefsResponse = client
        .get(srv.url("/api/hub/notifications/prefs"))
        .header(reqwest::header::COOKIE, &fresh_cookie)
        .send()
        .await
        .expect("fresh prefs")
        .json()
        .await
        .expect("parse fresh prefs");
    assert_eq!(fresh_prefs.prefs, NotificationPrefs::default());

    let fresh_export: AccountExport = client
        .get(srv.url("/api/hub/account/export"))
        .header(reqwest::header::COOKIE, &fresh_cookie)
        .send()
        .await
        .expect("fresh export")
        .json()
        .await
        .expect("parse fresh export");
    assert!(fresh_export.drafts.is_empty());
    assert!(fresh_export.notifications.is_empty());
    assert!(fresh_export.chat_messages.is_empty());
    assert!(fresh_export.reported_issues.is_empty());
    assert!(fresh_export.issue_comments.is_empty());
    assert!(fresh_export.issue_votes.is_empty());
    assert!(fresh_export.chat_reactions.is_empty());
}

#[test]
fn retention_pruning_deletes_backdated_rows_and_preserves_recent_rows() {
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("data").join("mchub.sqlite");
    let db = Db::open(&db_path).expect("open fresh db");
    assert_eq!(
        db.schema_version().expect("schema version"),
        LATEST_SCHEMA_VERSION
    );

    let user = db
        .upsert_user("u-ret", "retuser", "Retention User", false, None)
        .expect("upsert user");

    let ts_days_ago = |days: i64| -> String {
        (Utc::now() - ChronoDuration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true)
    };

    {
        let conn = Connection::open(&db_path).expect("open sqlite for backdating");

        // Notifications:
        // - read 95d old -> PRUNE
        // - read 30d old -> KEEP
        // - unread 185d old -> PRUNE
        // - unread 120d old -> KEEP (older than 90d read window, newer than 180d unread window)
        conn.execute(
            "INSERT INTO notifications (id, user_id, kind, title, body, link_path, actor_id, read_at, created_at)
             VALUES (?1, ?2, 'mention', 'old read', 'body', '/discuss', NULL, ?3, ?3)",
            params!["n-read-old", &user.id, ts_days_ago(95)],
        )
        .expect("insert old read notif");
        conn.execute(
            "INSERT INTO notifications (id, user_id, kind, title, body, link_path, actor_id, read_at, created_at)
             VALUES (?1, ?2, 'mention', 'new read', 'body', '/discuss', NULL, ?3, ?3)",
            params!["n-read-new", &user.id, ts_days_ago(30)],
        )
        .expect("insert new read notif");
        conn.execute(
            "INSERT INTO notifications (id, user_id, kind, title, body, link_path, actor_id, read_at, created_at)
             VALUES (?1, ?2, 'mention', 'old unread', 'body', '/discuss', NULL, NULL, ?3)",
            params!["n-unread-old", &user.id, ts_days_ago(185)],
        )
        .expect("insert old unread notif");
        conn.execute(
            "INSERT INTO notifications (id, user_id, kind, title, body, link_path, actor_id, read_at, created_at)
             VALUES (?1, ?2, 'mention', 'mid unread', 'body', '/discuss', NULL, NULL, ?3)",
            params!["n-unread-mid", &user.id, ts_days_ago(120)],
        )
        .expect("insert mid unread notif");

        // Audit entries:
        // - 370d old -> PRUNE
        // - 100d old -> KEEP
        conn.execute(
            "INSERT INTO admin_audit_log (id, actor_id, actor_name, action, target_type, target_id, summary, metadata_json, created_at)
             VALUES (?1, NULL, 'System', 'backup_created', 'backup', 'old', 'old audit', NULL, ?2)",
            params!["a-old", ts_days_ago(370)],
        )
        .expect("insert old audit");
        conn.execute(
            "INSERT INTO admin_audit_log (id, actor_id, actor_name, action, target_type, target_id, summary, metadata_json, created_at)
             VALUES (?1, NULL, 'System', 'backup_created', 'backup', 'new', 'new audit', NULL, ?2)",
            params!["a-new", ts_days_ago(100)],
        )
        .expect("insert new audit");

        // Drafts:
        // - 35d old -> PRUNE
        // - 10d old -> KEEP
        conn.execute(
            "INSERT INTO user_drafts (user_id, scope, payload_json, updated_by_device_id, updated_by_device_label, revision, updated_at)
             VALUES (?1, 'discuss:channel:tv', '{}', 'dev-1', 'Laptop', 1, ?2)",
            params![&user.id, ts_days_ago(35)],
        )
        .expect("insert old draft");
        conn.execute(
            "INSERT INTO user_drafts (user_id, scope, payload_json, updated_by_device_id, updated_by_device_label, revision, updated_at)
             VALUES (?1, 'discuss:channel:movies', '{}', 'dev-1', 'Laptop', 1, ?2)",
            params![&user.id, ts_days_ago(10)],
        )
        .expect("insert new draft");

        // Devices:
        // - 95d old -> PRUNE
        // - 20d old -> KEEP
        conn.execute(
            "INSERT INTO user_devices (user_id, device_id, device_label, form_factor, active_path, active_summary, last_seen_at)
             VALUES (?1, 'dev-old', 'Old Phone', 'mobile', '/', 'Home', ?2)",
            params![&user.id, ts_days_ago(95)],
        )
        .expect("insert old device");
        conn.execute(
            "INSERT INTO user_devices (user_id, device_id, device_label, form_factor, active_path, active_summary, last_seen_at)
             VALUES (?1, 'dev-new', 'New Phone', 'mobile', '/', 'Home', ?2)",
            params![&user.id, ts_days_ago(20)],
        )
        .expect("insert new device");
    }

    let policy = RetentionPolicy {
        notif_read_days: 90,
        notif_unread_days: 180,
        audit_days: 365,
        draft_days: 30,
        device_days: 90,
    };

    let summary = db.prune_retention(&policy).expect("run retention prune");
    assert_eq!(summary.read_notifications, 1);
    assert_eq!(summary.unread_notifications, 1);
    assert_eq!(summary.audit_entries, 1);
    assert_eq!(summary.drafts, 1);
    assert_eq!(summary.devices, 1);
    assert_eq!(summary.total(), 5);

    // Running again is a no-op.
    let second = db.prune_retention(&policy).expect("second retention prune");
    assert_eq!(second.total(), 0);

    // Verify exact surviving rows.
    let conn = Connection::open(&db_path).expect("reopen sqlite");
    let remaining_notifs: Vec<String> = conn
        .prepare("SELECT id FROM notifications ORDER BY id ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(remaining_notifs, vec!["n-read-new", "n-unread-mid"]);

    let remaining_audits: Vec<String> = conn
        .prepare("SELECT id FROM admin_audit_log ORDER BY id ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(remaining_audits, vec!["a-new"]);

    let remaining_drafts: Vec<String> = conn
        .prepare("SELECT scope FROM user_drafts ORDER BY scope ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(remaining_drafts, vec!["discuss:channel:movies"]);

    let remaining_devices: Vec<String> = conn
        .prepare("SELECT device_id FROM user_devices ORDER BY device_id ASC")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(remaining_devices, vec!["dev-new"]);
}
