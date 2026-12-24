use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{
    http::{header, HeaderMap, StatusCode},
    routing::post,
    Json, Router,
};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{
    AdminAuditEntry, AlertTestResponse, CreateIssueCommentRequest, CreateIssueRequest,
    IssueDetailResponse, IssueSeverity, IssueStatus, IssueSummary, LoginRequest, MediaKind,
    MergeIssueRequest, OpsStatusResponse, Platform, SessionResponse, UpdateIssueRequest,
};
use mchub_server::{
    build_router,
    config::Config,
    db::{Db, LATEST_SCHEMA_VERSION},
    state::AppState,
    webhooks::{
        self, AlertEvent, MAX_OUTBOX_ATTEMPTS, OUTBOX_DELIVERED_RETENTION_DAYS,
        OUTBOX_FAILED_RETENTION_DAYS,
    },
};
use rusqlite::{params, Connection};
use tokio::net::TcpListener;

struct TestServer {
    origin: String,
    data_dir: PathBuf,
    state: Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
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
    config.issue_rate_limit_max = 100;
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
        origin,
        data_dir,
        state,
        _temp: temp,
    }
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

async fn login_user(
    client: &reqwest::Client,
    srv: &TestServer,
    username: &str,
    password: &str,
) -> (String, SessionResponse) {
    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header(header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        })
        .send()
        .await
        .expect("login request");
    assert_eq!(resp.status(), StatusCode::OK, "login failed for {username}");
    let cookie = extract_mchub_cookie(resp.headers()).expect("mchub_session cookie");
    let body: SessionResponse = resp.json().await.expect("parse login response");
    (cookie, body)
}

async fn create_issue(
    client: &reqwest::Client,
    srv: &TestServer,
    cookie: &str,
    title: &str,
) -> IssueSummary {
    let resp = client
        .post(srv.url("/api/hub/issues"))
        .header(header::COOKIE, cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueRequest {
            platform: Platform::AppleTv,
            platform_details: None,
            media_kind: MediaKind::Series,
            media_item_id: None,
            media_title: title.to_string(),
            media_detail: None,
            symptom: Some("Buffering or stuttering".to_string()),
            summary: None,
            description: format!("Details for {title}"),
            severity: IssueSeverity::Normal,
            snapshot_token: None,
        })
        .send()
        .await
        .expect("create issue");
    assert_eq!(resp.status(), StatusCode::CREATED);
    resp.json().await.expect("parse created issue")
}

fn minimal_valid_png() -> Vec<u8> {
    fn crc32(data: &[u8]) -> u32 {
        let mut crc: u32 = 0xFFFF_FFFF;
        for &b in data {
            crc ^= b as u32;
            for _ in 0..8 {
                let mask = (crc & 1).wrapping_neg();
                crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
            }
        }
        !crc
    }
    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(12 + data.len());
        out.extend_from_slice(&(data.len() as u32).to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(data);
        let mut check = Vec::with_capacity(4 + data.len());
        check.extend_from_slice(kind);
        check.extend_from_slice(data);
        out.extend_from_slice(&crc32(&check).to_be_bytes());
        out
    }
    let ihdr = [
        0, 0, 0, 1, // width 1
        0, 0, 0, 1, // height 1
        8, // bit depth
        2, // color type RGB
        0, 0, 0, // compression, filter, interlace
    ];
    let idat = [
        0x78, 0x01, 0x01, 0x04, 0x00, 0xFB, 0xFF, 0x00, 0xFF, 0x00, 0x00, 0x01, 0x00, 0x01, 0x00,
    ];
    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    png.extend_from_slice(&chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&chunk(b"IDAT", &idat));
    png.extend_from_slice(&chunk(b"IEND", &[]));
    png
}

#[tokio::test]
async fn merged_sources_are_terminal_and_unmerge_requires_admin_and_csrf() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    let canonical = create_issue(&client, &srv, &alex_cookie, "Severance Main").await;
    let dup = create_issue(&client, &srv, &alex_cookie, "Severance Duplicate").await;

    // Attach a screenshot on the duplicate before merging so we can verify both upload and delete reject with 409.
    let png = minimal_valid_png();
    let up_pre = client
        .post(srv.url(&format!("/api/hub/issues/{}/screenshot", dup.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .header(header::CONTENT_TYPE, "image/png")
        .body(png.clone())
        .send()
        .await
        .expect("upload screenshot before merge");
    assert_eq!(up_pre.status(), StatusCode::OK);

    // Admin merges dup into canonical.
    let merge_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/merge", dup.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&MergeIssueRequest {
            target_issue_id: canonical.id.clone(),
            note: Some("Same issue".to_string()),
        })
        .send()
        .await
        .expect("merge issue");
    assert_eq!(merge_resp.status(), StatusCode::OK);

    // GET detail on merged source exposes merged_into_id and merged_into_summary.
    let detail: IssueDetailResponse = client
        .get(srv.url(&format!("/api/hub/issues/{}", dup.id)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("get merged detail")
        .json()
        .await
        .expect("parse detail");
    assert_eq!(
        detail.issue.merged_into_id.as_deref(),
        Some(canonical.id.as_str())
    );
    assert_eq!(
        detail.merged_into_summary.as_deref(),
        Some(canonical.summary.as_str())
    );

    // 1. Status change on merged source returns 409 naming the target issue (admin and reporter).
    for cookie in [&admin_cookie, &alex_cookie] {
        let patch_resp = client
            .patch(srv.url(&format!("/api/hub/issues/{}", dup.id)))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&UpdateIssueRequest {
                status: Some(IssueStatus::Open),
                severity: None,
                admin_note: None,
            })
            .send()
            .await
            .expect("patch merged source");
        assert_eq!(patch_resp.status(), StatusCode::CONFLICT);
        let body = patch_resp.text().await.expect("read patch error");
        assert!(
            body.contains(&canonical.id) && body.contains(&canonical.summary),
            "409 message must name target issue, got: {body}"
        );
    }

    // 2. Comment on merged source returns 409 naming the target issue.
    let comment_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", dup.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Any updates?".to_string(),
        })
        .send()
        .await
        .expect("comment on merged source");
    assert_eq!(comment_resp.status(), StatusCode::CONFLICT);
    let comment_err = comment_resp.text().await.expect("read comment error");
    assert!(
        comment_err.contains(&canonical.id) && comment_err.contains(&canonical.summary),
        "409 comment error must name target issue, got: {comment_err}"
    );

    // 3. Screenshot upload and delete on merged source return 409 naming the target issue.
    for cookie in [&admin_cookie, &alex_cookie] {
        let up_resp = client
            .post(srv.url(&format!("/api/hub/issues/{}/screenshot", dup.id)))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, &srv.origin)
            .header(header::CONTENT_TYPE, "image/png")
            .body(png.clone())
            .send()
            .await
            .expect("upload screenshot on merged");
        assert_eq!(up_resp.status(), StatusCode::CONFLICT);
        let up_err = up_resp.text().await.expect("read upload error");
        assert!(
            up_err.contains(&canonical.id) && up_err.contains(&canonical.summary),
            "409 screenshot upload error must name target issue, got: {up_err}"
        );

        let del_resp = client
            .delete(srv.url(&format!("/api/hub/issues/{}/screenshot", dup.id)))
            .header(header::COOKIE, cookie)
            .header(header::ORIGIN, &srv.origin)
            .send()
            .await
            .expect("delete screenshot on merged");
        assert_eq!(del_resp.status(), StatusCode::CONFLICT);
        let del_err = del_resp.text().await.expect("read delete error");
        assert!(
            del_err.contains(&canonical.id) && del_err.contains(&canonical.summary),
            "409 screenshot delete error must name target issue, got: {del_err}"
        );
    }

    // 4. Unmerge requires admin role AND valid CSRF origin.
    let non_admin_unmerge = client
        .post(srv.url(&format!("/api/hub/issues/{}/unmerge", dup.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("non-admin unmerge");
    assert_eq!(non_admin_unmerge.status(), StatusCode::FORBIDDEN);

    let missing_csrf_unmerge = client
        .post(srv.url(&format!("/api/hub/issues/{}/unmerge", dup.id)))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("missing csrf unmerge");
    assert_eq!(missing_csrf_unmerge.status(), StatusCode::FORBIDDEN);

    let wrong_origin_unmerge = client
        .post(srv.url(&format!("/api/hub/issues/{}/unmerge", dup.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, "https://evil.example.com")
        .send()
        .await
        .expect("wrong origin unmerge");
    assert_eq!(wrong_origin_unmerge.status(), StatusCode::FORBIDDEN);

    // Admin with valid Origin unmerges successfully.
    let unmerge_resp = client
        .post(srv.url(&format!("/api/hub/issues/{}/unmerge", dup.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("admin unmerge");
    assert_eq!(unmerge_resp.status(), StatusCode::OK);
    let reopened: IssueSummary = unmerge_resp.json().await.expect("parse unmerged issue");
    assert_eq!(reopened.status, IssueStatus::Open);
    assert!(reopened.merged_into_id.is_none());

    // Unmerging an already unmerged issue returns 409.
    let second_unmerge = client
        .post(srv.url(&format!("/api/hub/issues/{}/unmerge", dup.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("second unmerge");
    assert_eq!(second_unmerge.status(), StatusCode::CONFLICT);

    // Commenting on the reopened source now succeeds.
    let after_comment = client
        .post(srv.url(&format!("/api/hub/issues/{}/comments", dup.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateIssueCommentRequest {
            body: "Reopened and active again.".to_string(),
        })
        .send()
        .await
        .expect("comment after unmerge");
    assert_eq!(after_comment.status(), StatusCode::CREATED);

    // Audit log captured `issue_unmerged`.
    let audit: Vec<AdminAuditEntry> = client
        .get(srv.url("/api/hub/admin/audit?limit=20"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get audit log")
        .json()
        .await
        .expect("parse audit log");
    assert!(
        audit
            .iter()
            .any(|e| e.action == "issue_unmerged" && e.target_id == dup.id),
        "expected issue_unmerged audit entry for {}, got {audit:?}",
        dup.id
    );
}

#[tokio::test]
async fn deleting_canonical_issue_reopens_merged_sources_and_removes_watchers() {
    let srv = spawn_test_server(true, |_, _| {}).await;
    let client = reqwest::Client::new();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &srv, "sam", "demo").await;
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    let canonical = create_issue(&client, &srv, &alex_cookie, "Dune Canonical").await;
    let src_a = create_issue(&client, &srv, &sam_cookie, "Dune Dup A").await;
    let src_b = create_issue(&client, &srv, &alex_cookie, "Dune Dup B").await;

    // Sam votes on canonical so watchers exist on canonical.
    assert_eq!(
        client
            .post(srv.url(&format!("/api/hub/issues/{}/vote", canonical.id)))
            .header(header::COOKIE, &sam_cookie)
            .header(header::ORIGIN, &srv.origin)
            .send()
            .await
            .expect("vote canonical")
            .status(),
        StatusCode::OK
    );

    // Merge both duplicates into canonical.
    for src_id in [&src_a.id, &src_b.id] {
        assert_eq!(
            client
                .post(srv.url(&format!("/api/hub/issues/{src_id}/merge")))
                .header(header::COOKIE, &admin_cookie)
                .header(header::ORIGIN, &srv.origin)
                .json(&MergeIssueRequest {
                    target_issue_id: canonical.id.clone(),
                    note: None,
                })
                .send()
                .await
                .expect("merge into canonical")
                .status(),
            StatusCode::OK
        );
    }

    assert!(
        !srv.state
            .db
            .issue_watcher_ids(&canonical.id)
            .expect("watchers before delete")
            .is_empty(),
        "canonical issue should have watchers before deletion"
    );

    // Delete canonical issue.
    let del_resp = client
        .delete(srv.url(&format!("/api/hub/issues/{}", canonical.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("delete canonical");
    assert_eq!(del_resp.status(), StatusCode::OK);

    // Both merged sources must now be reopened with merged_into_id cleared.
    for src_id in [&src_a.id, &src_b.id] {
        let detail: IssueDetailResponse = client
            .get(srv.url(&format!("/api/hub/issues/{src_id}")))
            .header(header::COOKIE, &admin_cookie)
            .send()
            .await
            .expect("get reopened source")
            .json()
            .await
            .expect("parse reopened source");
        assert_eq!(detail.issue.status, IssueStatus::Open);
        assert!(detail.issue.merged_into_id.is_none());
    }

    // Deleted canonical's watchers/votes are completely removed.
    assert!(
        srv.state
            .db
            .issue_watcher_ids(&canonical.id)
            .expect("watchers after delete")
            .is_empty(),
        "deleted canonical issue must have no remaining watchers"
    );
    {
        let conn = Connection::open(srv.data_dir.join("mchub.sqlite")).expect("open sqlite");
        let vote_rows: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM issue_votes WHERE issue_id = ?1",
                params![canonical.id],
                |r| r.get(0),
            )
            .expect("count votes");
        assert_eq!(vote_rows, 0);
    }

    // Audit log records both deletion and reopening of merged sources.
    let audit: Vec<AdminAuditEntry> = client
        .get(srv.url("/api/hub/admin/audit?limit=25"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get audit")
        .json()
        .await
        .expect("parse audit");
    assert!(audit
        .iter()
        .any(|e| e.action == "issue_deleted" && e.target_id == canonical.id));
    assert!(audit
        .iter()
        .any(|e| e.action == "issue_unmerged" && e.target_id == src_a.id));
    assert!(audit
        .iter()
        .any(|e| e.action == "issue_unmerged" && e.target_id == src_b.id));
}

#[tokio::test]
async fn outbox_retries_500_then_429_retry_after_then_200_and_dedupes() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);

    let mock_app = Router::new().route(
        "/discord",
        post(move || {
            let calls = Arc::clone(&calls_c);
            async move {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                match n {
                    0 => (StatusCode::INTERNAL_SERVER_ERROR, HeaderMap::new(), "boom"),
                    1 => {
                        let mut headers = HeaderMap::new();
                        headers.insert(header::RETRY_AFTER, "180".parse().unwrap());
                        (StatusCode::TOO_MANY_REQUESTS, headers, "rate limited")
                    }
                    _ => (StatusCode::OK, HeaderMap::new(), "ok"),
                }
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let mock_addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        axum::serve(listener, mock_app).await.expect("serve mock");
    });

    let srv = spawn_test_server(true, |cfg, _| {
        cfg.alert_discord_webhook_url = Some(format!("http://{mock_addr}/discord"));
    })
    .await;

    let sample = IssueSummary {
        id: "ops-retry-issue".to_string(),
        reporter: mchub_models::UserSummary {
            id: "demo-alex".to_string(),
            username: "alex".to_string(),
            display_name: "Alex Rivera".to_string(),
            is_admin: false,
            has_avatar: false,
            avatar_url: None,
        },
        platform: Platform::AppleTv,
        platform_details: None,
        media_kind: MediaKind::Series,
        media_item_id: None,
        media_title: "Outbox Show".to_string(),
        media_detail: None,
        symptom: Some("Playback error".to_string()),
        summary: "Outbox Show — Playback error (Apple TV)".to_string(),
        description: "Cannot play".to_string(),
        severity: IssueSeverity::Outage,
        status: IssueStatus::Open,
        admin_note: None,
        resolved_by: None,
        vote_count: 1,
        viewer_voted: false,
        comment_count: 0,
        has_screenshot: false,
        has_playback_snapshot: false,
        merged_into_id: None,
        created_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    };

    // Enqueue twice -> deduped to 1 pending row.
    let first = webhooks::enqueue_event(&srv.state, &AlertEvent::OutageIssue(sample.clone()))
        .await
        .expect("enqueue first");
    assert_eq!(first.len(), 1);
    let second = webhooks::enqueue_event(&srv.state, &AlertEvent::OutageIssue(sample.clone()))
        .await
        .expect("enqueue duplicate");
    assert!(
        second.is_empty(),
        "identical pending alert must be deduped by dedupe_key"
    );
    let row_id = first[0].0.clone();

    // Tick 1: HTTP 500 -> stays pending, attempts = 1, ~30s backoff.
    let before_t1 = Utc::now();
    let r1 = webhooks::process_alert_outbox(&srv.state).await;
    assert_eq!(r1.attempted, 1);
    assert_eq!(r1.retried, 1);
    assert_eq!(r1.delivered, 0);
    let row_after_1 = srv
        .state
        .db
        .get_alert_outbox_rows_by_ids(std::slice::from_ref(&row_id))
        .expect("fetch row 1")[0]
        .clone();
    assert_eq!(row_after_1.status, "pending");
    assert_eq!(row_after_1.attempts, 1);
    assert_eq!(row_after_1.last_error.as_deref(), Some("HTTP 500"));
    let next1 = DateTime::parse_from_rfc3339(&row_after_1.next_attempt_at)
        .expect("parse next1")
        .with_timezone(&Utc);
    let delta1 = (next1 - before_t1).num_seconds();
    assert!(
        (25..=40).contains(&delta1),
        "expected ~30s backoff after attempt 1, got {delta1}s"
    );

    // Backdate and run Tick 2: HTTP 429 with Retry-After: 180 -> honours 180s!
    {
        let conn = Connection::open(srv.data_dir.join("mchub.sqlite")).expect("open sqlite");
        conn.execute(
            "UPDATE alert_outbox SET next_attempt_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
            params![row_id],
        )
        .expect("backdate 1");
    }
    let before_t2 = Utc::now();
    let r2 = webhooks::process_alert_outbox(&srv.state).await;
    assert_eq!(r2.retried, 1);
    let row_after_2 = srv
        .state
        .db
        .get_alert_outbox_rows_by_ids(std::slice::from_ref(&row_id))
        .expect("fetch row 2")[0]
        .clone();
    assert_eq!(row_after_2.status, "pending");
    assert_eq!(row_after_2.attempts, 2);
    assert!(row_after_2
        .last_error
        .as_deref()
        .is_some_and(|e| e.contains("HTTP 429")));
    let next2 = DateTime::parse_from_rfc3339(&row_after_2.next_attempt_at)
        .expect("parse next2")
        .with_timezone(&Utc);
    let delta2 = (next2 - before_t2).num_seconds();
    assert!(
        (175..=190).contains(&delta2),
        "expected Retry-After ~180s to be honoured, got {delta2}s"
    );

    // Backdate and run Tick 3: HTTP 200 -> delivered!
    {
        let conn = Connection::open(srv.data_dir.join("mchub.sqlite")).expect("open sqlite");
        conn.execute(
            "UPDATE alert_outbox SET next_attempt_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
            params![row_id],
        )
        .expect("backdate 2");
    }
    let r3 = webhooks::process_alert_outbox(&srv.state).await;
    assert_eq!(r3.delivered, 1);
    let row_after_3 = srv
        .state
        .db
        .get_alert_outbox_rows_by_ids(std::slice::from_ref(&row_id))
        .expect("fetch row 3")[0]
        .clone();
    assert_eq!(row_after_3.status, "delivered");
    assert_eq!(row_after_3.attempts, 3);
    assert!(row_after_3.delivered_at.is_some());
    assert!(row_after_3.last_error.is_none());

    // After delivery, a fresh event with the same dedupe_key (e.g. reopened outage episode) can enqueue again.
    let re_enqueued = webhooks::enqueue_event(&srv.state, &AlertEvent::OutageIssue(sample))
        .await
        .expect("re-enqueue after delivery");
    assert_eq!(re_enqueued.len(), 1);
}

#[tokio::test]
async fn outbox_caps_attempts_at_six_and_reports_failed_health() {
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_c = Arc::clone(&calls);

    let mock_app = Router::new().route(
        "/discord",
        post(move || {
            let calls = Arc::clone(&calls_c);
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                StatusCode::INTERNAL_SERVER_ERROR
            }
        }),
    );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let mock_addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        axum::serve(listener, mock_app).await.expect("serve mock");
    });

    let srv = spawn_test_server(true, |cfg, _| {
        cfg.alert_discord_webhook_url = Some(format!("http://{mock_addr}/discord"));
    })
    .await;
    let client = reqwest::Client::new();
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    let created = webhooks::enqueue_event(
        &srv.state,
        &AlertEvent::TestAlert {
            actor_name: "Admin".to_string(),
        },
    )
    .await
    .expect("enqueue test");
    let row_id = created[0].0.clone();

    for attempt in 1..=MAX_OUTBOX_ATTEMPTS {
        let report = webhooks::process_alert_outbox(&srv.state).await;
        assert_eq!(report.attempted, 1);
        let row = srv
            .state
            .db
            .get_alert_outbox_rows_by_ids(std::slice::from_ref(&row_id))
            .expect("fetch row")[0]
            .clone();
        assert_eq!(row.attempts, attempt);
        if attempt < MAX_OUTBOX_ATTEMPTS {
            assert_eq!(row.status, "pending");
            assert_eq!(report.retried, 1);
            let conn = Connection::open(srv.data_dir.join("mchub.sqlite")).expect("open sqlite");
            conn.execute(
                "UPDATE alert_outbox SET next_attempt_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
                params![row_id],
            )
            .expect("backdate");
        } else {
            assert_eq!(row.status, "failed");
            assert_eq!(report.failed, 1);
            assert_eq!(row.last_error.as_deref(), Some("HTTP 500"));
        }
    }

    // 7th tick must NOT retry a terminally failed row.
    let extra = webhooks::process_alert_outbox(&srv.state).await;
    assert_eq!(extra.attempted, 0);
    assert_eq!(calls.load(Ordering::SeqCst), MAX_OUTBOX_ATTEMPTS as usize);

    // Ops status surfaces failed_last_24h and sanitized last_error.
    let ops: OpsStatusResponse = client
        .get(srv.url("/api/hub/admin/ops-status"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get ops-status")
        .json()
        .await
        .expect("parse ops-status");
    assert_eq!(ops.alert_outbox.pending_count, 0);
    assert_eq!(ops.alert_outbox.failed_last_24h, 1);
    assert_eq!(ops.alert_outbox.last_error.as_deref(), Some("HTTP 500"));
}

#[tokio::test]
async fn outbox_delivers_channels_independently_and_redacts_secrets_in_last_error() {
    let ntfy_hits = Arc::new(AtomicUsize::new(0));
    let ntfy_hits_c = Arc::clone(&ntfy_hits);

    let mock_app = Router::new()
        .route(
            "/discord/secret_hook_token",
            post(|| async { StatusCode::INTERNAL_SERVER_ERROR }),
        )
        .route(
            "/ntfy/topic",
            post(move || {
                let hits = Arc::clone(&ntfy_hits_c);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    StatusCode::OK
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let mock_addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        axum::serve(listener, mock_app).await.expect("serve mock");
    });

    let srv = spawn_test_server(true, |cfg, _| {
        cfg.alert_discord_webhook_url =
            Some(format!("http://{mock_addr}/discord/secret_hook_token"));
        cfg.alert_ntfy_url = Some(format!("http://{mock_addr}/ntfy/topic"));
        cfg.alert_ntfy_token = Some("SUPER_SECRET_NTFY_TOKEN".to_string());
        // Unreachable endpoint with a secret bot token to verify transport-level error redaction.
        cfg.alert_telegram_api_base = Some("http://127.0.0.1:1".to_string());
        cfg.alert_telegram_bot_token = Some("99999:SUPER_SECRET_TG_BOT_TOKEN".to_string());
        cfg.alert_telegram_chat_id = Some("42".to_string());
    })
    .await;

    let client = reqwest::Client::new();
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    let resp = client
        .post(srv.url("/api/hub/admin/alerts/test"))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("send test alert");
    assert_eq!(resp.status(), StatusCode::OK);
    let raw_text = resp.text().await.expect("read test response");
    assert!(!raw_text.contains("secret_hook_token"));
    assert!(!raw_text.contains("SUPER_SECRET_NTFY_TOKEN"));
    assert!(!raw_text.contains("SUPER_SECRET_TG_BOT_TOKEN"));
    assert!(!raw_text.contains("http://"));

    let parsed: AlertTestResponse =
        serde_json::from_str(&raw_text).expect("parse AlertTestResponse");
    assert_eq!(parsed.attempted, 3);
    assert_eq!(parsed.queued, 3);
    assert_eq!(parsed.succeeded, 1);
    assert_eq!(parsed.pending, 2);
    assert_eq!(parsed.outbox_ids.len(), 3);
    assert_eq!(ntfy_hits.load(Ordering::SeqCst), 1);

    // Check independent row statuses and verify NO secret or URL appears anywhere in alert_outbox.last_error.
    let rows = srv
        .state
        .db
        .get_alert_outbox_rows_by_ids(&parsed.outbox_ids)
        .expect("load outbox rows");
    let ntfy_row = rows.iter().find(|r| r.channel == "ntfy").expect("ntfy row");
    let discord_row = rows
        .iter()
        .find(|r| r.channel == "discord")
        .expect("discord row");
    let tg_row = rows
        .iter()
        .find(|r| r.channel == "telegram")
        .expect("telegram row");

    assert_eq!(ntfy_row.status, "delivered");
    assert_eq!(discord_row.status, "pending");
    assert_eq!(tg_row.status, "pending");

    for row in &rows {
        if let Some(ref err) = row.last_error {
            assert!(!err.contains("http://"), "URL leaked in last_error: {err}");
            assert!(!err.contains("https://"), "URL leaked in last_error: {err}");
            assert!(
                !err.contains("secret_hook_token"),
                "discord secret leaked: {err}"
            );
            assert!(
                !err.contains("SUPER_SECRET_NTFY_TOKEN"),
                "ntfy token leaked: {err}"
            );
            assert!(
                !err.contains("SUPER_SECRET_TG_BOT_TOKEN"),
                "telegram token leaked: {err}"
            );
        }
    }

    // Ops status JSON also never leaks URLs or secrets.
    let ops_text = client
        .get(srv.url("/api/hub/admin/ops-status"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get ops-status")
        .text()
        .await
        .expect("read ops-status");
    assert!(!ops_text.contains("secret_hook_token"));
    assert!(!ops_text.contains("SUPER_SECRET_NTFY_TOKEN"));
    assert!(!ops_text.contains("SUPER_SECRET_TG_BOT_TOKEN"));
    assert!(!ops_text.contains("http://"));
}

#[tokio::test]
async fn migration_converts_pending_vote_alerts_and_prunes_old_delivered_rows() {
    let dir = tempfile::tempdir().expect("tempdir");
    let data_dir = dir.path().join("data");
    std::fs::create_dir_all(&data_dir).expect("mkdir data");
    let db_path = data_dir.join("mchub.sqlite");

    // 1. Seed a v5 database with a pending legacy vote-threshold alert row.
    {
        let conn = Connection::open(&db_path).expect("open v5 sqlite");
        conn.execute_batch(
            "
            PRAGMA user_version = 5;
            CREATE TABLE users (
                id TEXT PRIMARY KEY,
                username TEXT NOT NULL,
                display_name TEXT NOT NULL,
                is_admin INTEGER NOT NULL DEFAULT 0,
                primary_image_tag TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE channels (
                slug TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                description TEXT NOT NULL,
                icon TEXT NOT NULL,
                sort_order INTEGER NOT NULL DEFAULT 0
            );
            CREATE TABLE issues (
                id TEXT PRIMARY KEY,
                reporter_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                platform TEXT NOT NULL,
                platform_details TEXT,
                media_kind TEXT NOT NULL,
                media_item_id TEXT,
                media_title TEXT NOT NULL,
                media_detail TEXT,
                symptom TEXT,
                summary TEXT NOT NULL,
                description TEXT NOT NULL,
                severity TEXT NOT NULL DEFAULT 'normal',
                status TEXT NOT NULL DEFAULT 'open',
                admin_note TEXT,
                resolved_by TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL,
                playback_snapshot_json TEXT,
                screenshot_path TEXT,
                screenshot_mime TEXT,
                screenshot_bytes INTEGER,
                merged_into_id TEXT,
                alert_vote_notified_at TEXT,
                alert_outage_notified_at TEXT,
                alert_vote_pending INTEGER NOT NULL DEFAULT 0,
                alert_vote_attempts INTEGER NOT NULL DEFAULT 0,
                alert_vote_next_retry_at TEXT
            );
            CREATE TABLE issue_votes (
                issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                created_at TEXT NOT NULL,
                PRIMARY KEY (issue_id, user_id)
            );
            CREATE TABLE issue_comments (
                id TEXT PRIMARY KEY,
                issue_id TEXT NOT NULL REFERENCES issues(id) ON DELETE CASCADE,
                user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
                body TEXT NOT NULL,
                is_status_note INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL
            );
            INSERT INTO users VALUES ('u-mig', 'alex', 'Alex Rivera', 0, NULL, '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z');
            INSERT INTO issues (
                id, reporter_id, platform, media_kind, media_title, summary, description,
                severity, status, created_at, updated_at,
                alert_vote_notified_at, alert_vote_pending, alert_vote_attempts, alert_vote_next_retry_at
            ) VALUES (
                'iss-mig-vote', 'u-mig', 'apple_tv', 'movie', 'Andor', 'Andor — Buffering (Apple TV)', 'Buffers',
                'normal', 'open', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z',
                '2026-01-01T00:05:00.000Z', 1, 2, '2000-01-01T00:00:00.000Z'
            );
            INSERT INTO issue_votes VALUES ('iss-mig-vote', 'u-mig', '2026-01-01T00:01:00.000Z');
            ",
        )
        .expect("seed v5 schema");
    }

    // 2. Open with Db::open -> runs migration v6 (`apply_migration_ops`).
    let db = Db::open(&db_path).expect("upgrade v5 -> latest");
    assert_eq!(db.schema_version().expect("version"), LATEST_SCHEMA_VERSION);

    {
        let conn = Connection::open(&db_path).expect("inspect upgraded db");
        let legacy_pending: i64 = conn
            .query_row(
                "SELECT alert_vote_pending FROM issues WHERE id = 'iss-mig-vote'",
                [],
                |r| r.get(0),
            )
            .expect("query legacy pending");
        assert_eq!(legacy_pending, 0, "legacy pending flag must be cleared");

        let (kind, channel, status, attempts): (String, String, String, i64) = conn
            .query_row(
                "SELECT event_kind, channel, status, attempts
                 FROM alert_outbox
                 WHERE dedupe_key = 'vote_threshold:iss-mig-vote:all'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .expect("migrated outbox row");
        assert_eq!(kind, "vote_threshold");
        assert_eq!(channel, "all");
        assert_eq!(status, "pending");
        assert_eq!(attempts, 2);
    }

    // 3. Spin up a mock webhook server and AppState on this migrated DB -> worker fans out and delivers!
    let delivered_hits = Arc::new(AtomicUsize::new(0));
    let hits_c = Arc::clone(&delivered_hits);
    let mock_app = Router::new().route(
        "/discord",
        post(move |Json(val): Json<serde_json::Value>| {
            let hits = Arc::clone(&hits_c);
            async move {
                if val.to_string().contains("Andor") {
                    hits.fetch_add(1, Ordering::SeqCst);
                }
                StatusCode::NO_CONTENT
            }
        }),
    );
    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let mock_addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        axum::serve(listener, mock_app).await.expect("serve mock");
    });

    drop(db);
    let dist_dir = dir.path().join("dist");
    std::fs::create_dir_all(&dist_dir).expect("mkdir dist");
    let mut cfg = Config::default_for_tests("127.0.0.1:0".parse().unwrap(), data_dir, dist_dir);
    cfg.demo_mode = false;
    cfg.session_secret =
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string());
    cfg.alert_discord_webhook_url = Some(format!("http://{mock_addr}/discord"));
    let state = AppState::new(cfg).expect("AppState on migrated db");

    let report = webhooks::process_alert_outbox(&state).await;
    assert_eq!(report.delivered, 1);
    assert_eq!(delivered_hits.load(Ordering::SeqCst), 1);

    // 4. Pruning removes delivered rows older than 30 days while preserving recent ones.
    let fresh_id = state
        .db
        .enqueue_alert_outbox("test_alert", "discord", "{}", "prune-test:fresh")
        .expect("enqueue fresh")
        .expect("fresh id");
    state
        .db
        .mark_alert_outbox_delivered(&fresh_id)
        .expect("mark fresh delivered");

    let old_ts = (Utc::now() - ChronoDuration::days(OUTBOX_DELIVERED_RETENTION_DAYS + 2))
        .to_rfc3339_opts(SecondsFormat::Millis, true);
    {
        let conn = Connection::open(&db_path).expect("open for backdate");
        conn.execute(
            "UPDATE alert_outbox SET delivered_at = ?1 WHERE id != ?2 AND status = 'delivered'",
            params![old_ts, fresh_id],
        )
        .expect("backdate delivered_at");
    }

    let pruned = state
        .db
        .prune_alert_outbox(
            OUTBOX_DELIVERED_RETENTION_DAYS,
            OUTBOX_FAILED_RETENTION_DAYS,
        )
        .expect("prune delivered");
    assert_eq!(pruned, 1);
    assert_eq!(
        state
            .db
            .get_alert_outbox_rows_by_ids(&[fresh_id])
            .expect("fresh row still exists")
            .len(),
        1
    );
}

/// Inserts one `alert_outbox` row that finished (or, when `pending`, is due) `days_ago`.
fn seed_outbox_row(conn: &Connection, id: &str, channel: &str, status: &str, days_ago: i64) {
    let at =
        (Utc::now() - ChronoDuration::days(days_ago)).to_rfc3339_opts(SecondsFormat::Millis, true);
    let delivered = status == "delivered";
    conn.execute(
        "INSERT INTO alert_outbox (id, event_kind, channel, payload_json, dedupe_key, status,
                                   attempts, next_attempt_at, last_error, created_at, delivered_at)
         VALUES (?1, 'test_alert', ?2, '{}', ?1, ?3, 1, ?4, ?5, ?4, ?6)",
        params![
            id,
            channel,
            status,
            at,
            (!delivered).then(|| format!("error of {id}")),
            delivered.then_some(&at),
        ],
    )
    .expect("seed outbox row");
}

fn outbox_ids(conn: &Connection) -> Vec<String> {
    conn.prepare("SELECT id FROM alert_outbox ORDER BY id")
        .expect("prepare ids")
        .query_map([], |r| r.get(0))
        .expect("query ids")
        .collect::<Result<_, _>>()
        .expect("collect ids")
}

#[test]
fn pruning_drops_old_failures_later_than_successes_and_never_waiting_alerts() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mchub.sqlite");
    let db = Db::open(&path).expect("open db");
    let conn = Connection::open(&path).expect("open sqlite");
    for (id, status, days_ago) in [
        ("delivered-new", "delivered", 1),
        (
            "delivered-old",
            "delivered",
            OUTBOX_DELIVERED_RETENTION_DAYS + 1,
        ),
        ("failed-new", "failed", OUTBOX_DELIVERED_RETENTION_DAYS + 1),
        ("failed-old", "failed", OUTBOX_FAILED_RETENTION_DAYS + 1),
        ("pending-old", "pending", OUTBOX_FAILED_RETENTION_DAYS + 1),
    ] {
        seed_outbox_row(&conn, id, "discord", status, days_ago);
    }

    let pruned = db
        .prune_alert_outbox(
            OUTBOX_DELIVERED_RETENTION_DAYS,
            OUTBOX_FAILED_RETENTION_DAYS,
        )
        .expect("prune");
    assert_eq!(pruned, 2);
    assert_eq!(
        outbox_ids(&conn),
        ["delivered-new", "failed-new", "pending-old"]
    );
}

#[test]
fn last_alert_error_clears_once_its_channel_delivers_again() {
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("mchub.sqlite");
    let db = Db::open(&path).expect("open db");
    let conn = Connection::open(&path).expect("open sqlite");
    let health = || db.alert_outbox_health().expect("health");
    let discord_error = Some("error of discord-failed".to_string());

    seed_outbox_row(&conn, "discord-before", "discord", "delivered", 61);
    seed_outbox_row(&conn, "discord-failed", "discord", "failed", 60);
    assert_eq!(health().last_error, discord_error);
    assert!(health().last_error_at.is_some(), "a final failure is dated");

    seed_outbox_row(&conn, "ntfy-after", "ntfy", "delivered", 59);
    assert_eq!(
        health().last_error,
        discord_error,
        "another channel working says nothing about this one"
    );

    seed_outbox_row(&conn, "discord-after", "discord", "delivered", 58);
    assert_eq!(health().last_error, None);
    assert_eq!(health().last_error_at, None);

    // The failure outlives the delivery's own retention, and must not come back with it gone.
    db.prune_alert_outbox(
        OUTBOX_DELIVERED_RETENTION_DAYS,
        OUTBOX_FAILED_RETENTION_DAYS,
    )
    .expect("prune");
    assert_eq!(
        outbox_ids(&conn),
        ["discord-after", "discord-failed", "ntfy-after"]
    );
    assert_eq!(health().last_error, None);

    // An alert still being retried is not over, whatever else got through.
    seed_outbox_row(&conn, "discord-retrying", "discord", "pending", 59);
    assert_eq!(
        health().last_error.as_deref(),
        Some("error of discord-retrying")
    );
    assert_eq!(
        health().last_error_at,
        None,
        "the next retry is not when it failed"
    );
}
