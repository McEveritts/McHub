use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use mchub_models::{
    AdminAuditEntry, AdminLivePulseResponse, BackupStatusResponse, ClientBrowserFamily,
    ClientMediaCapabilities, LoginRequest, MediaKind, OpsStatusResponse, PlayMethodKind,
    PlaybackSession, PlaybackStartRequest, S3BackupUploadOutcome, SessionResponse,
    StopNativePlayerHandleResponse,
};
use mchub_server::{
    backup, build_router,
    config::{Config, S3BackupConfig},
    metrics::{
        WEBPUSH_OUTCOME_FAILED, WEBPUSH_OUTCOME_GONE, WEBPUSH_OUTCOME_SENT, WEBPUSH_OUTCOME_SKIPPED,
    },
    player::registry::{
        new_cancel_signal, now_epoch_ms, HandleTelemetry, StreamHandle, UpstreamStream,
    },
    state::AppState,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct TestServer {
    origin: String,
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

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_origin = Some(origin.clone());
    config.session_secret =
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = demo_mode;
    customize(&mut config, temp.path());

    let state = AppState::new(config).expect("init AppState");
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    TestServer {
        origin,
        state,
        _temp: temp,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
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

async fn scrape_metrics(client: &reqwest::Client, srv: &TestServer, token: &str) -> String {
    let resp = client
        .get(srv.url("/metrics"))
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .send()
        .await
        .expect("scrape metrics");
    assert_eq!(resp.status(), StatusCode::OK);
    resp.text().await.expect("read metrics body")
}

fn parse_metric_u64(body: &str, metric_prefix: &str) -> u64 {
    let line = body
        .lines()
        .find(|line| line.starts_with(metric_prefix))
        .unwrap_or_else(|| {
            panic!("missing metric line starting with `{metric_prefix}` in:\n{body}")
        });
    line.rsplit_once(' ')
        .expect("metric value separator")
        .1
        .parse::<u64>()
        .expect("parse metric u64")
}

async fn spawn_mock_s3_once(
    status_line: &'static str,
    response_body: &'static [u8],
) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock s3 listener");
    let addr = listener.local_addr().expect("mock s3 addr");
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.expect("accept mock s3 conn");
        let mut raw = Vec::new();
        let mut chunk = [0u8; 4096];
        let header_end = loop {
            let n = stream.read(&mut chunk).await.expect("read s3 headers");
            assert!(n > 0);
            raw.extend_from_slice(&chunk[..n]);
            if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                break pos + 4;
            }
        };
        let header_text = std::str::from_utf8(&raw[..header_end - 4]).expect("utf-8 headers");
        let content_len: usize = header_text
            .lines()
            .skip(1)
            .find_map(|line| {
                let (k, v) = line.split_once(':')?;
                k.trim()
                    .eq_ignore_ascii_case("content-length")
                    .then(|| v.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);
        let mut received = raw.len().saturating_sub(header_end);
        while received < content_len {
            let n = stream.read(&mut chunk).await.expect("read s3 body");
            if n == 0 {
                break;
            }
            received += n;
        }
        let resp = format!(
            "HTTP/1.1 {status_line}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            response_body.len()
        );
        let _ = stream.write_all(resp.as_bytes()).await;
        let _ = stream.write_all(response_body).await;
        let _ = stream.shutdown().await;
    });
    (addr, handle)
}

#[tokio::test]
async fn metrics_separates_stream_proxy_routes_and_exports_native_player_and_delivery_counters() {
    let token = "ops-metrics-test-bearer-token-32-chars-minimum";
    let srv = spawn_test_server(true, |cfg, _| {
        cfg.metrics_enabled = true;
        cfg.metrics_token = Some(token.to_string());
    })
    .await;
    let client = http_client();
    let (alex_cookie, alex_session) = login_user(&client, &srv, "alex", "demo").await;

    // 1. Fast JSON media API request + playback negotiation in demo mode.
    let item_id = "demo-ep-severance-s2e3";
    let item_resp = client
        .get(srv.url(&format!("/api/hub/media/{item_id}/player")))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("player item");
    assert_eq!(item_resp.status(), StatusCode::OK);

    let start_resp = client
        .post(srv.url(&format!("/api/hub/media/{item_id}/playback")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&PlaybackStartRequest {
            capabilities: ClientMediaCapabilities::default(),
            ..Default::default()
        })
        .send()
        .await
        .expect("start playback");
    assert_eq!(start_resp.status(), StatusCode::OK);
    let playback: PlaybackSession = start_resp.json().await.expect("parse playback session");

    let metrics_before = scrape_metrics(&client, &srv, token).await;
    let hist_count_before = parse_metric_u64(
        &metrics_before,
        "mchub_http_request_duration_seconds_count ",
    );
    assert!(metrics_before.contains("mchub_player_active_handles 1\n"));
    assert!(metrics_before.contains(
        "mchub_player_active_handles_by_method{play_method=\"direct_play\",media_kind=\"vod\"} 1\n"
    ));
    assert!(metrics_before.contains("mchub_player_negotiations_total{outcome=\"ok\"} 1\n"));
    assert!(metrics_before.contains("mchub_player_negotiations_total{outcome=\"error\"} 0\n"));

    // 2. Execute multiple stream proxy requests (direct 206, direct 200, HLS 404 in demo mode).
    // None of these may increment `mchub_http_request_duration_seconds_count`.
    for _ in 0..3 {
        let stream_resp = client
            .get(srv.url(&format!(
                "/api/hub/media/{item_id}/stream/{}/direct",
                playback.handle
            )))
            .header(header::COOKIE, &alex_cookie)
            .header(header::RANGE, "bytes=0-63")
            .send()
            .await
            .expect("stream direct range");
        assert_eq!(stream_resp.status(), StatusCode::PARTIAL_CONTENT);
    }

    let hls_resp = client
        .get(srv.url(&format!(
            "/api/hub/media/{item_id}/stream/{}/hls/master.m3u8",
            playback.handle
        )))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("stream hls in demo mode");
    assert_eq!(hls_resp.status(), StatusCode::NOT_FOUND);

    // Scrape right after stream-only traffic: the ONLY new request counted in the duration
    // histogram is the previous `/metrics` scrape itself (+1), NOT the 4 stream proxy calls!
    let metrics_after_stream = scrape_metrics(&client, &srv, token).await;
    let hist_count_after_stream = parse_metric_u64(
        &metrics_after_stream,
        "mchub_http_request_duration_seconds_count ",
    );
    assert_eq!(
        hist_count_after_stream,
        hist_count_before + 1,
        "long-lived stream proxy requests must be excluded from short-request latency histogram"
    );
    assert!(metrics_after_stream.contains(
        "mchub_http_requests_total{method=\"GET\",route=\"/api/hub/media/:id/stream\",status_class=\"2xx\"} 3\n"
    ));
    assert!(metrics_after_stream.contains(
        "mchub_http_requests_total{method=\"GET\",route=\"/api/hub/media/:id/stream\",status_class=\"4xx\"} 1\n"
    ));
    assert!(metrics_after_stream
        .contains("mchub_player_errors_total{stage=\"hls_stream\",reason=\"not_found\"} 1\n"));

    // 3. Trigger a failed negotiation and record Web Push delivery outcomes.
    let bad_pb = client
        .post(srv.url("/api/hub/media/nonexistent-demo-item/playback"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&PlaybackStartRequest {
            capabilities: ClientMediaCapabilities::default(),
            ..Default::default()
        })
        .send()
        .await
        .expect("bad playback start");
    assert_eq!(bad_pb.status(), StatusCode::NOT_FOUND);

    srv.state
        .metrics
        .record_webpush_delivery(WEBPUSH_OUTCOME_SENT);
    srv.state
        .metrics
        .record_webpush_delivery(WEBPUSH_OUTCOME_SENT);
    srv.state
        .metrics
        .record_webpush_delivery(WEBPUSH_OUTCOME_GONE);
    srv.state
        .metrics
        .record_webpush_delivery(WEBPUSH_OUTCOME_FAILED);
    srv.state
        .metrics
        .record_webpush_delivery(WEBPUSH_OUTCOME_SKIPPED);
    srv.state
        .metrics
        .record_webpush_delivery("untrusted-dynamic-id");

    let metrics_final = scrape_metrics(&client, &srv, token).await;
    assert!(metrics_final.contains("mchub_player_negotiations_total{outcome=\"ok\"} 1\n"));
    assert!(metrics_final.contains("mchub_player_negotiations_total{outcome=\"error\"} 1\n"));
    assert!(metrics_final
        .contains("mchub_player_errors_total{stage=\"negotiate\",reason=\"not_playable\"} 1\n"));
    assert!(metrics_final.contains("mchub_webpush_deliveries_total{outcome=\"sent\"} 2\n"));
    assert!(metrics_final.contains("mchub_webpush_deliveries_total{outcome=\"gone\"} 1\n"));
    assert!(metrics_final.contains("mchub_webpush_deliveries_total{outcome=\"failed\"} 2\n"));
    assert!(metrics_final.contains("mchub_webpush_deliveries_total{outcome=\"skipped\"} 1\n"));

    // High-cardinality identifiers (user ID, item ID, handle ID) must NEVER appear in /metrics.
    assert!(!metrics_final.contains(&alex_session.user.id));
    assert!(!metrics_final.contains(item_id));
    assert!(!metrics_final.contains(&playback.handle));
    assert!(!metrics_final.contains("nonexistent-demo-item"));
    assert!(!metrics_final.contains("untrusted-dynamic-id"));
}

#[tokio::test]
async fn s3_backup_status_zero_secrets_in_backups_ops_status_and_metrics() {
    let token = "ops-s3-test-bearer-token-32-chars-minimum";
    let access_key = "AKIA_SECRET_KEY_ID_DO_NOT_LEAK";
    let secret_key = "wJalrXUtnFEMI_SECRET_ACCESS_KEY_DO_NOT_LEAK";

    let (ok_addr, ok_s3) = spawn_mock_s3_once("200 OK", b"").await;
    let srv = spawn_test_server(true, |cfg, _| {
        cfg.metrics_enabled = true;
        cfg.metrics_token = Some(token.to_string());
        cfg.backup_s3 = Some(S3BackupConfig {
            endpoint: format!("http://{ok_addr}"),
            bucket: "mchub-prod-backups".to_string(),
            region: "us-east-1".to_string(),
            prefix: "nightly/".to_string(),
            access_key_id: access_key.to_string(),
            secret_access_key: secret_key.to_string(),
            path_style: true,
        });
    })
    .await;
    let client = http_client();
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;

    // Before first upload: configured metadata only, zero secrets.
    let raw_backups_pre = client
        .get(srv.url("/api/hub/admin/backups"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get backups pre")
        .text()
        .await
        .expect("read backups pre");
    let raw_ops_pre = client
        .get(srv.url("/api/hub/admin/ops-status"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get ops pre")
        .text()
        .await
        .expect("read ops pre");
    for raw in [&raw_backups_pre, &raw_ops_pre] {
        assert!(!raw.contains(access_key));
        assert!(!raw.contains(secret_key));
        assert!(!raw.contains("AWS4-HMAC-SHA256"));
        assert!(!raw.contains("Authorization"));
        assert!(!raw.contains(&ok_addr.to_string()));
    }
    let backups_pre: BackupStatusResponse =
        serde_json::from_str(&raw_backups_pre).expect("parse backups pre");
    let ops_pre: OpsStatusResponse = serde_json::from_str(&raw_ops_pre).expect("parse ops pre");
    assert!(backups_pre.s3.enabled);
    assert_eq!(backups_pre.s3.bucket.as_deref(), Some("mchub-prod-backups"));
    assert_eq!(backups_pre.s3.prefix.as_deref(), Some("nightly/"));
    assert_eq!(backups_pre.s3.last_outcome, None);
    assert_eq!(ops_pre.backup_s3, backups_pre.s3);

    // Run local backup + upload to mock S3 server (200 OK).
    let info = backup::run_backup(&srv.state, None).expect("create local backup");
    backup::upload_backup_to_s3_if_configured(&srv.state, &info.filename).await;
    ok_s3.await.expect("mock s3 join");

    let backups_ok: BackupStatusResponse = client
        .get(srv.url("/api/hub/admin/backups"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get backups ok")
        .json()
        .await
        .expect("parse backups ok");
    let ops_ok: OpsStatusResponse = client
        .get(srv.url("/api/hub/admin/ops-status"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get ops ok")
        .json()
        .await
        .expect("parse ops ok");
    assert_eq!(
        backups_ok.s3.last_outcome,
        Some(S3BackupUploadOutcome::Uploaded)
    );
    assert_eq!(
        backups_ok.s3.last_filename.as_deref(),
        Some(info.filename.as_str())
    );
    assert!(backups_ok.s3.last_upload_at.is_some());
    assert!(backups_ok.s3.last_error.is_none());
    assert_eq!(ops_ok.backup_s3, backups_ok.s3);

    let prom_ok = scrape_metrics(&client, &srv, token).await;
    assert!(prom_ok.contains("mchub_backup_s3_uploads_total{outcome=\"uploaded\"} 1\n"));
    assert!(prom_ok.contains("mchub_backup_s3_uploads_total{outcome=\"failed\"} 0\n"));

    // Failed S3 upload on a second server (503 with sensitive response body).
    let (err_addr, err_s3) =
        spawn_mock_s3_once("503 Service Unavailable", b"internal-s3-secret-error").await;
    let fail_srv = spawn_test_server(true, |cfg, _| {
        cfg.metrics_enabled = true;
        cfg.metrics_token = Some(token.to_string());
        cfg.backup_s3 = Some(S3BackupConfig {
            endpoint: format!("http://{err_addr}"),
            bucket: "mchub-fail-backups".to_string(),
            region: "us-east-1".to_string(),
            prefix: String::new(),
            access_key_id: access_key.to_string(),
            secret_access_key: secret_key.to_string(),
            path_style: true,
        });
    })
    .await;
    let (fail_admin_cookie, _) = login_user(&client, &fail_srv, "admin", "admin").await;
    let fail_info = backup::run_backup(&fail_srv.state, None).expect("create fail backup");
    backup::upload_backup_to_s3_if_configured(&fail_srv.state, &fail_info.filename).await;
    err_s3.await.expect("err mock s3 join");

    let fail_backups_raw = client
        .get(fail_srv.url("/api/hub/admin/backups"))
        .header(header::COOKIE, &fail_admin_cookie)
        .send()
        .await
        .expect("get fail backups")
        .text()
        .await
        .expect("read fail backups");
    assert!(!fail_backups_raw.contains(access_key));
    assert!(!fail_backups_raw.contains(secret_key));
    assert!(!fail_backups_raw.contains("internal-s3-secret-error"));

    let fail_backups: BackupStatusResponse =
        serde_json::from_str(&fail_backups_raw).expect("parse fail backups");
    let fail_ops: OpsStatusResponse = client
        .get(fail_srv.url("/api/hub/admin/ops-status"))
        .header(header::COOKIE, &fail_admin_cookie)
        .send()
        .await
        .expect("get fail ops")
        .json()
        .await
        .expect("parse fail ops");
    assert_eq!(fail_backups.s3.prefix, None);
    assert_eq!(
        fail_backups.s3.last_outcome,
        Some(S3BackupUploadOutcome::Failed)
    );
    assert_eq!(
        fail_backups.s3.last_error.as_deref(),
        Some("S3 backup upload returned HTTP 503")
    );
    assert_eq!(fail_ops.backup_s3, fail_backups.s3);

    let prom_fail = scrape_metrics(&client, &fail_srv, token).await;
    assert!(prom_fail.contains("mchub_backup_s3_uploads_total{outcome=\"uploaded\"} 0\n"));
    assert!(prom_fail.contains("mchub_backup_s3_uploads_total{outcome=\"failed\"} 1\n"));

    // Verify backward-compatible #[serde(default)] deserialization for legacy payloads.
    let legacy_backup: BackupStatusResponse = serde_json::from_value(serde_json::json!({
        "enabled": true,
        "interval_hours": 24,
        "retain_count": 7,
        "backup_dir": "/var/lib/mchub/backups",
        "backups": []
    }))
    .expect("legacy BackupStatusResponse deserializes");
    assert!(!legacy_backup.s3.enabled);

    let legacy_ops: OpsStatusResponse = serde_json::from_value(serde_json::json!({
        "alert_channels": [],
        "alert_vote_threshold": 3,
        "ingest_webhook_configured": false,
        "ingest_debounce_secs": 30,
        "recent_ingest_posts": 0,
        "chat_rate_limit_max": 12,
        "chat_rate_limit_window_secs": 60,
        "backup_enabled": true,
        "backup_count": 0
    }))
    .expect("legacy OpsStatusResponse deserializes");
    assert!(!legacy_ops.backup_s3.enabled);

    let legacy_pulse: AdminLivePulseResponse = serde_json::from_value(serde_json::json!({
        "active_streams": 0,
        "paused_streams": 0,
        "direct_play_count": 0,
        "direct_stream_count": 0,
        "transcode_count": 0,
        "streams": [],
        "fetched_at": "2026-12-12T00:00:00Z",
        "demo_mode": false
    }))
    .expect("legacy AdminLivePulseResponse deserializes");
    assert_eq!(legacy_pulse.native_player.active_handles, 0);
}

#[derive(Clone)]
struct MockJfState {
    admin_still_admin: Arc<AtomicBool>,
    stopped_reports: Arc<Mutex<Vec<serde_json::Value>>>,
}

async fn spawn_mock_jellyfin() -> (String, MockJfState) {
    let jf_state = MockJfState {
        admin_still_admin: Arc::new(AtomicBool::new(true)),
        stopped_reports: Arc::new(Mutex::new(Vec::new())),
    };

    let router = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(
                |State(st): State<MockJfState>, Json(body): Json<serde_json::Value>| async move {
                    let username = body["Username"].as_str().unwrap_or("viewer");
                    let is_admin =
                        username == "admin" && st.admin_still_admin.load(Ordering::SeqCst);
                    let id = if username == "admin" {
                        "jf-admin-user-1"
                    } else {
                        "jf-member-user-2"
                    };
                    let token = if username == "admin" {
                        "jf-admin-token-live"
                    } else {
                        "jf-member-token-live"
                    };
                    Json(serde_json::json!({
                        "AccessToken": token,
                        "User": {
                            "Id": id,
                            "Name": username,
                            "Policy": {
                                "IsAdministrator": is_admin,
                                "IsDisabled": false
                            }
                        }
                    }))
                },
            ),
        )
        .route(
            "/Users/Me",
            get(
                |State(st): State<MockJfState>, headers: HeaderMap| async move {
                    let auth = headers
                        .get("authorization")
                        .or_else(|| headers.get("x-emby-authorization"))
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    let is_admin_token = auth.contains("jf-admin-token-live");
                    let is_admin = is_admin_token && st.admin_still_admin.load(Ordering::SeqCst);
                    let (id, name) = if is_admin_token {
                        ("jf-admin-user-1", "admin")
                    } else {
                        ("jf-member-user-2", "alex")
                    };
                    Json(serde_json::json!({
                        "Id": id,
                        "Name": name,
                        "Policy": {
                            "IsAdministrator": is_admin,
                            "IsDisabled": false
                        }
                    }))
                },
            ),
        )
        .route("/Sessions", get(|| async { Json(serde_json::json!([])) }))
        .route(
            "/LiveTv/Info",
            get(|| async { Json(serde_json::json!({ "IsEnabled": false, "Services": [] })) }),
        )
        .route(
            "/LiveTv/TunerHosts",
            get(|| async { Json(serde_json::json!([])) }),
        )
        .route(
            "/Sessions/Playing/Stopped",
            post(
                |State(st): State<MockJfState>, Json(body): Json<serde_json::Value>| async move {
                    st.stopped_reports
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .push(body);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .with_state(jf_state.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock jellyfin");
    let addr = listener.local_addr().expect("mock jf addr");
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    (format!("http://{addr}"), jf_state)
}

#[tokio::test]
async fn admin_live_pulse_native_player_visibility_and_stop_handle_security_and_teardown() {
    let token = "ops-pulse-test-bearer-token-32-chars-minimum";
    let (jf_url, jf_state) = spawn_mock_jellyfin().await;
    let srv = spawn_test_server(false, |cfg, _| {
        cfg.jellyfin_url = Some(jf_url.clone());
        cfg.metrics_enabled = true;
        cfg.metrics_token = Some(token.to_string());
    })
    .await;
    let client = http_client();

    let (admin_cookie, _) = login_user(&client, &srv, "admin", "pass").await;
    let (member_cookie, member_session) = login_user(&client, &srv, "alex", "pass").await;

    // Seed two active native-player handles (one VOD DirectPlay, one Live TV Transcode) with
    // distinct sensitive Jellyfin tokens and capability handles.
    let raw_cap_vod = "a".repeat(32);
    let raw_cap_live = "b".repeat(32);
    let secret_jf_token = "jf-super-secret-stream-token-987654321";
    let stamp = srv.state.player.begin_start();
    let now = Instant::now();

    let vod_handle = StreamHandle {
        handle: raw_cap_vod.clone(),
        session_token_hash: "sess-hash-secret-vod".to_string(),
        user_id: member_session.user.id.clone(),
        item_id: "itemvod001".to_string(),
        is_demo: false,
        jf_access_token: secret_jf_token.to_string(),
        jf_device_id: "dev-secret-vod".to_string(),
        jf_auth_header: StreamHandle::build_jf_auth_header("dev-secret-vod", secret_jf_token),
        pinned_hls_query_suffix: StreamHandle::build_pinned_suffix(
            "dev-secret-vod",
            "ps-secret-vod",
            "ms-vod-1",
            None,
        ),
        play_session_id: "ps-secret-vod".to_string(),
        media_source_id: "ms-vod-1".to_string(),
        live_stream_id: None,
        upstream: UpstreamStream::Direct {
            path_and_query: "/Videos/itemvod001/stream?static=true".to_string(),
            mime_type: "video/mp4".to_string(),
        },
        allowed_hls_variants: RwLock::new(None),
        subtitles: HashMap::new(),
        font_attachments: HashMap::new(),
        play_method: PlayMethodKind::DirectPlay,
        is_live: false,
        can_seek: true,
        browser: ClientBrowserFamily::Chromium,
        media_kind: MediaKind::Movie,
        media_title: "Dune: Part Two".to_string(),
        media_detail: Some("4K HDR".to_string()),
        video_codec: Some("hevc".to_string()),
        audio_codec: Some("aac".to_string()),
        container: Some("mp4".to_string()),
        bitrate: Some(18_000_000),
        transcode_reasons: Vec::new(),
        audio_track_codecs: HashMap::new(),
        burn_in_subtitles: false,
        telemetry: Mutex::new(HandleTelemetry {
            selected_audio_index: Some(1),
            selected_subtitle_index: None,
            position_ticks: 120 * 10_000_000,
            is_paused: false,
        }),
        created_at: now,
        last_activity_ms: AtomicU64::new(now_epoch_ms()),
        cancel_tx: new_cancel_signal(),
    };
    let vod_cancel_rx = vod_handle.subscribe_cancel();
    srv.state
        .player
        .insert_if_active(vod_handle, stamp, None)
        .expect("insert vod handle");

    let live_handle = StreamHandle {
        handle: raw_cap_live.clone(),
        session_token_hash: "sess-hash-secret-live".to_string(),
        user_id: member_session.user.id.clone(),
        item_id: "itemlive002".to_string(),
        is_demo: false,
        jf_access_token: secret_jf_token.to_string(),
        jf_device_id: "dev-secret-live".to_string(),
        jf_auth_header: StreamHandle::build_jf_auth_header("dev-secret-live", secret_jf_token),
        pinned_hls_query_suffix: StreamHandle::build_pinned_suffix(
            "dev-secret-live",
            "ps-secret-live",
            "ms-live-1",
            Some("ls-live-1"),
        ),
        play_session_id: "ps-secret-live".to_string(),
        media_source_id: "ms-live-1".to_string(),
        live_stream_id: Some("ls-live-1".to_string()),
        upstream: UpstreamStream::Hls {
            base_path: "/Videos/itemlive002/".to_string(),
            master_path: "/Videos/itemlive002/master.m3u8".to_string(),
            master_query: String::new(),
        },
        allowed_hls_variants: RwLock::new(None),
        subtitles: HashMap::new(),
        font_attachments: HashMap::new(),
        play_method: PlayMethodKind::Transcode,
        is_live: true,
        can_seek: false,
        browser: ClientBrowserFamily::Safari,
        media_kind: MediaKind::LiveTv,
        media_title: "NBC Sports".to_string(),
        media_detail: Some("Ch 220 · Live Guide".to_string()),
        video_codec: Some("h264".to_string()),
        audio_codec: Some("aac".to_string()),
        container: Some("ts".to_string()),
        bitrate: Some(9_500_000),
        transcode_reasons: vec!["ContainerNotSupported".to_string()],
        audio_track_codecs: HashMap::new(),
        burn_in_subtitles: false,
        telemetry: Mutex::new(HandleTelemetry {
            selected_audio_index: None,
            selected_subtitle_index: None,
            position_ticks: 0,
            is_paused: false,
        }),
        created_at: now,
        last_activity_ms: AtomicU64::new(now_epoch_ms()),
        cancel_tx: new_cancel_signal(),
    };
    srv.state
        .player
        .insert_if_active(live_handle, stamp, None)
        .expect("insert live handle");

    // 1. Admin Live Pulse exposes count + safe handle metadata with ZERO secrets.
    let pulse_raw = client
        .get(srv.url("/api/hub/admin/pulse"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get admin pulse")
        .text()
        .await
        .expect("read pulse body");
    assert!(!pulse_raw.contains(secret_jf_token));
    assert!(!pulse_raw.contains(&raw_cap_vod));
    assert!(!pulse_raw.contains(&raw_cap_live));
    assert!(!pulse_raw.contains("sess-hash-secret"));
    assert!(!pulse_raw.contains("ps-secret-"));
    assert!(!pulse_raw.contains("dev-secret-"));
    assert!(!pulse_raw.contains("ls-live-1"));

    let pulse: AdminLivePulseResponse =
        serde_json::from_str(&pulse_raw).expect("parse pulse response");
    assert_eq!(pulse.native_player.active_handles, 2);
    assert_eq!(pulse.native_player.direct_play_count, 1);
    assert_eq!(pulse.native_player.transcode_count, 1);
    assert_eq!(pulse.native_player.live_count, 1);
    assert_eq!(pulse.native_player.handles.len(), 2);

    let vod_admin_id = pulse
        .native_player
        .handles
        .iter()
        .find(|h| h.media_title == "Dune: Part Two")
        .expect("vod handle in pulse")
        .handle_id
        .clone();
    let live_admin_id = pulse
        .native_player
        .handles
        .iter()
        .find(|h| h.media_title == "NBC Sports")
        .expect("live handle in pulse")
        .handle_id
        .clone();

    let prom_before = scrape_metrics(&client, &srv, token).await;
    assert!(prom_before.contains("mchub_player_active_handles 2\n"));
    assert!(prom_before.contains(
        "mchub_player_active_handles_by_method{play_method=\"direct_play\",media_kind=\"vod\"} 1\n"
    ));
    assert!(prom_before.contains(
        "mchub_player_active_handles_by_method{play_method=\"transcode\",media_kind=\"live\"} 1\n"
    ));

    // 2. Stop-handle security checks: 401 unauth, 403 non-admin, 403 missing/bad CSRF Origin, 404 raw cap handle.
    let unauth = client
        .post(srv.url(&format!("/api/hub/admin/pulse/handles/{vod_admin_id}/stop")))
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("unauth stop");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let non_admin = client
        .post(srv.url(&format!("/api/hub/admin/pulse/handles/{vod_admin_id}/stop")))
        .header(header::COOKIE, &member_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("member stop");
    assert_eq!(non_admin.status(), StatusCode::FORBIDDEN);

    let no_origin = client
        .post(srv.url(&format!("/api/hub/admin/pulse/handles/{vod_admin_id}/stop")))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("missing origin stop");
    assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);

    let bad_origin = client
        .post(srv.url(&format!("/api/hub/admin/pulse/handles/{vod_admin_id}/stop")))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, "https://attacker.example")
        .send()
        .await
        .expect("evil origin stop");
    assert_eq!(bad_origin.status(), StatusCode::FORBIDDEN);

    let raw_cap_attempt = client
        .post(srv.url(&format!("/api/hub/admin/pulse/handles/{raw_cap_vod}/stop")))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("raw cap stop");
    assert_eq!(raw_cap_attempt.status(), StatusCode::NOT_FOUND);
    assert_eq!(srv.state.player.active_count(), 2);

    // 3. Valid admin stop terminates handle, cancels in-flight proxy, reports Stopped to Jellyfin, and audits.
    let stop_ok = client
        .post(srv.url(&format!("/api/hub/admin/pulse/handles/{vod_admin_id}/stop")))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("valid admin stop");
    assert_eq!(stop_ok.status(), StatusCode::OK);
    let stop_body: StopNativePlayerHandleResponse =
        stop_ok.json().await.expect("parse stop response");
    assert!(stop_body.stopped);
    assert_eq!(stop_body.handle_id, vod_admin_id);
    assert_eq!(stop_body.media_title, "Dune: Part Two");
    assert!(
        *vod_cancel_rx.borrow(),
        "in-flight proxy stream must be cancelled"
    );

    let reports = jf_state
        .stopped_reports
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .clone();
    assert_eq!(reports.len(), 1);
    assert_eq!(reports[0]["ItemId"].as_str(), Some("itemvod001"));
    assert_eq!(reports[0]["PlaySessionId"].as_str(), Some("ps-secret-vod"));

    // Second stop on the same handle returns 404.
    let stop_again = client
        .post(srv.url(&format!("/api/hub/admin/pulse/handles/{vod_admin_id}/stop")))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("repeat stop");
    assert_eq!(stop_again.status(), StatusCode::NOT_FOUND);

    // /metrics and audit trail reflect the stop cleanly.
    let prom_after = scrape_metrics(&client, &srv, token).await;
    assert!(prom_after.contains("mchub_player_active_handles 1\n"));
    assert!(prom_after.contains(
        "mchub_player_active_handles_by_method{play_method=\"direct_play\",media_kind=\"vod\"} 0\n"
    ));
    assert!(prom_after.contains(
        "mchub_player_active_handles_by_method{play_method=\"transcode\",media_kind=\"live\"} 1\n"
    ));

    let audit_entries: Vec<AdminAuditEntry> = client
        .get(srv.url("/api/hub/admin/audit?limit=10"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("get audit")
        .json()
        .await
        .expect("parse audit");
    let stop_audit = audit_entries
        .iter()
        .find(|e| e.action == "player_handle_stopped")
        .expect("player_handle_stopped audit entry");
    assert_eq!(stop_audit.target_id, vod_admin_id);
    assert!(stop_audit.summary.contains("Dune: Part Two"));
    assert!(!stop_audit.summary.contains(secret_jf_token));
    assert!(!stop_audit.summary.contains(&raw_cap_vod));

    // 4. Live Jellyfin admin revocation: demote admin in mock Jellyfin and clear revalidation cache.
    jf_state.admin_still_admin.store(false, Ordering::SeqCst);
    let raw_cookie_val = admin_cookie
        .strip_prefix("mchub_session=")
        .expect("raw session token");
    let token_hash = mchub_server::crypto::Crypto::hash_token(raw_cookie_val);
    srv.state.session_validation_cache.invalidate(&token_hash);

    let revoked_stop = client
        .post(srv.url(&format!(
            "/api/hub/admin/pulse/handles/{live_admin_id}/stop"
        )))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("demoted admin stop");
    assert_eq!(revoked_stop.status(), StatusCode::FORBIDDEN);
    assert_eq!(srv.state.player.active_count(), 1);
}
