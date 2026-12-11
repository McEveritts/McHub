use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, StatusCode},
    routing::{get, post},
    Json, Router,
};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{
    ApplyUpdateRequest, LoginRequest, PublicConfig, RollbackUpdateRequest, SetUpdateChannelRequest,
    UpdateChannel, UpdateMode, UpdateOperationAccepted, UpdateOperationAction,
    UpdateOperationState, UpdateOperationSummary, UpdateSchemaChange, UpdateStatusResponse,
};
use mchub_server::{
    backup::{list_backups, rotate_pre_migration_backups, run_backup},
    build_router,
    config::Config,
    crypto::Crypto,
    db::{Db, LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION},
    state::AppState,
    updater::{
        manager::{atomic_swap_symlink, atomic_write_file, AgentMetadata, RecoveryJournal},
        reconcile_receipts_on_startup,
        version::current_build_info,
    },
};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

struct TestServer {
    origin: String,
    data_dir: PathBuf,
    root_dir: PathBuf,
    state_dir: PathBuf,
    state: Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

struct MockUpstream {
    origin: String,
    gh_hits: Arc<AtomicUsize>,
}

async fn spawn_mock_upstream() -> MockUpstream {
    let arch = std::env::consts::ARCH.to_string();
    let stable_tag = "v9.0.0".to_string();
    let nightly_tag = "v9.1.0-nightly.12.1".to_string();
    let older_nightly_tag = "v9.1.0-nightly.2.1".to_string();
    let stable_asset = format!("mchub-{stable_tag}-linux-{arch}.tar.gz");
    let nightly_asset = format!("mchub-{nightly_tag}-linux-{arch}.tar.gz");
    let older_nightly_asset = format!("mchub-{older_nightly_tag}-linux-{arch}.tar.gz");
    let fake_sha = "a".repeat(64);

    let stable_manifest = serde_json::json!({
        "manifest": 1,
        "name": "mchub",
        "tag": stable_tag,
        "version": "9.0.0",
        "channel": "stable",
        "git_sha": "1111111111111111111111111111111111111111",
        "source_ref": "refs/tags/v9.0.0",
        "built_at": "2026-12-11T00:00:00Z",
        "updater_protocol": 1,
        "db_schema_version": LATEST_SCHEMA_VERSION + 1,
        "db_min_reader_version": LATEST_SCHEMA_VERSION,
        "artifacts": [{
            "name": stable_asset,
            "arch": arch,
            "sha256": fake_sha,
            "size": 1024,
            "glibc_max": "2.36"
        }]
    })
    .to_string();
    let stable_manifest_sha = hex::encode(Sha256::digest(stable_manifest.as_bytes()));
    let stable_sums =
        format!("{fake_sha}  {stable_asset}\n{stable_manifest_sha}  release-manifest.json\n");

    let nightly_manifest = serde_json::json!({
        "manifest": 1,
        "name": "mchub",
        "tag": nightly_tag,
        "version": "9.1.0-nightly.12.1",
        "channel": "nightly",
        "git_sha": "2222222222222222222222222222222222222222",
        "source_ref": "refs/heads/nightly",
        "built_at": "2026-12-11T05:00:00Z",
        "updater_protocol": 1,
        "db_schema_version": LATEST_SCHEMA_VERSION,
        "db_min_reader_version": MIN_READER_SCHEMA_VERSION,
        "artifacts": [{
            "name": nightly_asset,
            "arch": arch,
            "sha256": fake_sha,
            "size": 2048,
            "glibc_max": "2.36"
        }]
    })
    .to_string();
    let nightly_manifest_sha = hex::encode(Sha256::digest(nightly_manifest.as_bytes()));
    let nightly_sums =
        format!("{fake_sha}  {nightly_asset}\n{nightly_manifest_sha}  release-manifest.json\n");

    let gh_hits = Arc::new(AtomicUsize::new(0));
    let stable_rel = serde_json::json!({
        "tag_name": "v9.0.0",
        "target_commitish": "main",
        "draft": false,
        "prerelease": false,
        "published_at": "2026-12-11T00:00:00Z",
        "html_url": "https://evil.example.com/spoof",
        "body": "\u{feff}Release Notes\r\n- Stable build",
        "author": { "login": "github-actions[bot]" },
        "assets": [
            { "name": stable_asset, "size": 1024 },
            { "name": "sha256sums.txt", "size": 128 },
            { "name": "release-manifest.json", "size": stable_manifest.len() }
        ]
    });
    let releases_list = serde_json::json!([
        {
            "tag_name": "v9.9.9-nightly.1.1",
            "target_commitish": "nightly",
            "draft": false,
            "prerelease": true,
            "published_at": "2026-12-11T06:00:00Z",
            "html_url": "https://github.com/McEveritts/McHub/releases/tag/v9.9.9-nightly.1.1",
            "body": "Missing author must be rejected",
            "author": { "login": "" },
            "assets": [
                { "name": format!("mchub-v9.9.9-nightly.1.1-linux-{arch}.tar.gz"), "size": 512 },
                { "name": "sha256sums.txt", "size": 64 }
            ]
        },
        {
            "tag_name": "v9.1.0-nightly.2.1",
            "target_commitish": "nightly",
            "draft": false,
            "prerelease": true,
            "published_at": "2026-12-11T04:00:00Z",
            "html_url": "https://github.com/McEveritts/McHub/releases/tag/v9.1.0-nightly.2.1",
            "body": "Older nightly",
            "author": { "login": "McEveritts" },
            "assets": [
                { "name": older_nightly_asset, "size": 1500 },
                { "name": "sha256sums.txt", "size": 64 }
            ]
        },
        {
            "tag_name": "v9.1.0-nightly.12.1",
            "target_commitish": "nightly",
            "draft": false,
            "prerelease": true,
            "published_at": "2026-12-11T05:00:00Z",
            "html_url": "https://github.com/McEveritts/McHub/releases/tag/v9.1.0-nightly.12.1",
            "body": "Newest nightly notes",
            "author": { "login": "github-actions[bot]" },
            "assets": [
                { "name": nightly_asset, "size": 2048 },
                { "name": "sha256sums.txt", "size": 128 },
                { "name": "release-manifest.json", "size": nightly_manifest.len() }
            ]
        }
    ]);

    let hits_ref = Arc::clone(&gh_hits);
    let stable_rel_c = stable_rel.clone();
    let app = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|Json(body): Json<serde_json::Value>| async move {
                let pw = body.get("Pw").and_then(|v| v.as_str()).unwrap_or("");
                if pw == "correct-step-up-secret" {
                    (
                        StatusCode::OK,
                        Json(serde_json::json!({
                            "AccessToken": "ephemeral-verify-tok",
                            "User": {
                                "Id": "admin-1",
                                "Name": "admin",
                                "Policy": { "IsAdministrator": true, "IsDisabled": false }
                            }
                        })),
                    )
                } else {
                    (
                        StatusCode::UNAUTHORIZED,
                        Json(serde_json::json!({ "error": "invalid credentials" })),
                    )
                }
            }),
        )
        .route(
            "/Sessions/Logout",
            post(|| async { StatusCode::NO_CONTENT }),
        )
        .route(
            "/Users/Me",
            get(|| async {
                Json(serde_json::json!({
                    "Id": "admin-1",
                    "Name": "admin",
                    "Policy": { "IsAdministrator": true, "IsDisabled": false }
                }))
            }),
        )
        .route(
            "/repos/McEveritts/McHub/releases/latest",
            get(move |State(hits): State<Arc<AtomicUsize>>| {
                let body = stable_rel_c.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    ([(header::ETAG, "\"etag-stable-1\"")], Json(body))
                }
            }),
        )
        .route(
            "/repos/McEveritts/McHub/releases",
            get(move |State(hits): State<Arc<AtomicUsize>>| {
                let body = releases_list.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    ([(header::ETAG, "\"etag-nightly-1\"")], Json(body))
                }
            }),
        )
        .route(
            "/McEveritts/McHub/releases/download/v9.0.0/sha256sums.txt",
            get(move || {
                let s = stable_sums.clone();
                async move { s }
            }),
        )
        .route(
            "/McEveritts/McHub/releases/download/v9.0.0/release-manifest.json",
            get(move || {
                let s = stable_manifest.clone();
                async move { s }
            }),
        )
        .route(
            "/McEveritts/McHub/releases/download/v9.1.0-nightly.12.1/sha256sums.txt",
            get(move || {
                let s = nightly_sums.clone();
                async move { s }
            }),
        )
        .route(
            "/McEveritts/McHub/releases/download/v9.1.0-nightly.12.1/release-manifest.json",
            get(move || {
                let s = nightly_manifest.clone();
                async move { s }
            }),
        )
        .with_state(hits_ref);

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind mock");
    let addr = listener.local_addr().expect("mock addr");
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve mock");
    });

    MockUpstream {
        origin: format!("http://{addr}"),
        gh_hits,
    }
}

async fn spawn_server(
    demo_mode: bool,
    customize: impl FnOnce(&mut Config, &std::path::Path, &std::path::Path, &std::path::Path),
) -> TestServer {
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    let root_dir = temp.path().join("opt-mchub");
    let state_dir = temp.path().join("updater-state");
    std::fs::create_dir_all(&data_dir).expect("data_dir");
    std::fs::create_dir_all(&dist_dir).expect("dist_dir");
    std::fs::create_dir_all(&root_dir).expect("root_dir");
    std::fs::create_dir_all(&state_dir).expect("state_dir");
    std::fs::write(dist_dir.join("index.html"), "<!doctype html>").expect("index.html");

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let addr = listener.local_addr().expect("addr");
    let origin = format!("http://{addr}");

    let mut cfg = Config::default_for_tests(addr, data_dir.clone(), dist_dir);
    cfg.public_origin = Some(origin.clone());
    cfg.session_secret =
        Some("0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef".to_string());
    cfg.demo_mode = demo_mode;
    cfg.update_root_dir = root_dir.clone();
    cfg.update_state_dir = state_dir.clone();
    customize(&mut cfg, &data_dir, &root_dir, &state_dir);

    let state = AppState::new(cfg).expect("AppState::new");
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve");
    });

    TestServer {
        origin,
        data_dir,
        root_dir,
        state_dir,
        state,
        _temp: temp,
    }
}

fn seed_admin_cookie(state: &AppState) -> String {
    state
        .db
        .upsert_user("admin-1", "admin", "Admin", true, None)
        .expect("upsert admin");
    let raw = Crypto::generate_session_token();
    let hash = Crypto::hash_token(&raw);
    let enc = state.crypto.encrypt_str("jf-admin-tok").expect("encrypt");
    let exp = (Utc::now() + ChronoDuration::hours(24)).to_rfc3339_opts(SecondsFormat::Millis, true);
    state
        .db
        .create_session(
            &hash, "admin-1", &enc, "dev-1", None, None, None, None, &exp, None, None,
        )
        .expect("create session");
    format!("mchub_session={raw}")
}

#[tokio::test]
async fn demo_mode_disables_updater_without_outbound_requests() {
    let mock = spawn_mock_upstream().await;
    let srv = spawn_server(true, |cfg, _, _, _| {
        cfg.update_mode_override = None;
        cfg.update_api_base = mock.origin.clone();
        cfg.update_download_base = mock.origin.clone();
        cfg.update_allow_insecure_loopback = true;
    })
    .await;
    let client = reqwest::Client::new();

    let login = client
        .post(srv.url("/api/hub/auth/login"))
        .header(header::ORIGIN, &srv.origin)
        .json(&LoginRequest {
            username: "admin".into(),
            password: "admin".into(),
        })
        .send()
        .await
        .expect("login");
    let cookie = login
        .headers()
        .get(header::SET_COOKIE)
        .expect("cookie")
        .to_str()
        .expect("str")
        .split(';')
        .next()
        .expect("pair")
        .to_string();

    let status_resp = client
        .get(srv.url("/api/hub/admin/updates"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("get status");
    assert_eq!(status_resp.status(), StatusCode::OK);
    assert_eq!(
        status_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let status: UpdateStatusResponse = status_resp.json().await.expect("parse status");
    assert_eq!(status.mode, UpdateMode::Demo);
    assert!(!status.capabilities.can_check);
    assert!(!status.capabilities.can_change_channel);
    assert!(!status.capabilities.can_apply);
    assert!(!status.capabilities.can_rollback);

    let check = client
        .post(srv.url("/api/hub/admin/updates/check"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("check");
    assert_eq!(check.status(), StatusCode::FORBIDDEN);
    assert_eq!(mock.gh_hits.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn container_mode_checks_channels_and_sanitizes_urls() {
    let mock = spawn_mock_upstream().await;
    let srv = spawn_server(false, |cfg, _, _, _| {
        cfg.jellyfin_url = Some(mock.origin.clone());
        cfg.update_mode_override = Some(UpdateMode::Container);
        cfg.update_api_base = mock.origin.clone();
        cfg.update_download_base = mock.origin.clone();
        cfg.update_allow_insecure_loopback = true;
    })
    .await;
    let cookie = seed_admin_cookie(&srv.state);
    let client = reqwest::Client::new();

    // Public config now includes version & build identity.
    let pub_cfg: PublicConfig = client
        .get(srv.url("/api/hub/config"))
        .send()
        .await
        .expect("config")
        .json()
        .await
        .expect("parse config");
    assert!(pub_cfg.version.is_some());
    assert!(pub_cfg.build_id.is_some());

    // Cross-origin POST is rejected before hitting upstream.
    let csrf_fail = client
        .post(srv.url("/api/hub/admin/updates/check"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "https://attacker.invalid")
        .send()
        .await
        .expect("csrf check");
    assert_eq!(csrf_fail.status(), StatusCode::FORBIDDEN);
    assert_eq!(mock.gh_hits.load(Ordering::SeqCst), 0);

    // Check stable channel.
    let checked: UpdateStatusResponse = client
        .post(srv.url("/api/hub/admin/updates/check"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("check stable")
        .json()
        .await
        .expect("parse checked");
    assert_eq!(checked.mode, UpdateMode::Container);
    assert_eq!(checked.channel, UpdateChannel::Stable);
    assert!(checked.update_available);
    let rel = checked.available.expect("stable available");
    assert_eq!(rel.tag, "v9.0.0");
    assert!(!rel.html_url.contains("evil.example.com"));
    assert!(rel
        .html_url
        .ends_with("/McEveritts/McHub/releases/tag/v9.0.0"));
    assert_eq!(rel.schema_change, UpdateSchemaChange::Upgrade);
    assert_eq!(
        rel.pull_command.as_deref(),
        Some("docker pull ghcr.io/mceveritts/mchub:9.0.0")
    );
    assert_eq!(rel.notes_text, "Release Notes\n- Stable build");

    // Switch channel to nightly and re-check (picks 9.1.0-nightly.12.1 over 2.1, skips empty author 9.9.9).
    let switched_resp = client
        .put(srv.url("/api/hub/admin/updates/channel"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SetUpdateChannelRequest {
            channel: UpdateChannel::Nightly,
        })
        .send()
        .await
        .expect("switch channel");
    assert_eq!(switched_resp.status(), StatusCode::OK);
    let switched: UpdateStatusResponse = switched_resp.json().await.expect("parse switched");
    assert_eq!(switched.channel, UpdateChannel::Nightly);

    srv.state
        .updater
        .refresh_channel_cache(&srv.state.config, UpdateChannel::Nightly, true, false)
        .await;
    let nightly: UpdateStatusResponse = client
        .get(srv.url("/api/hub/admin/updates"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("get nightly")
        .json()
        .await
        .expect("parse nightly");
    let nrel = nightly.available.expect("nightly available");
    assert_eq!(nrel.tag, "v9.1.0-nightly.12.1");
    assert!(nrel.prerelease);
    assert!(nightly
        .skipped
        .iter()
        .any(|s| s.tag == "v9.9.9-nightly.1.1" && s.reason == "missing_author"));

    // Container mode rejects apply with 403.
    let apply_resp = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.1.0-nightly.12.1".into(),
            expected_current_version: nightly.current.version,
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: None,
        })
        .send()
        .await
        .expect("apply in container");
    assert_eq!(apply_resp.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn systemd_mode_queues_exclusive_request_and_reconciles_receipts() {
    let mock = spawn_mock_upstream().await;
    let cur = current_build_info(None);
    let prev_tag = "v0.1.0";

    let srv = spawn_server(false, |cfg, data_dir, root_dir, state_dir| {
        let cur_slot = root_dir.join("releases").join(&cur.tag);
        let prev_slot = root_dir.join("releases").join(prev_tag);
        std::fs::create_dir_all(&cur_slot).expect("cur_slot");
        std::fs::create_dir_all(&prev_slot).expect("prev_slot");
        atomic_swap_symlink(&root_dir.join("current"), &cur_slot).expect("current link");
        atomic_swap_symlink(&root_dir.join("previous"), &prev_slot).expect("previous link");
        let agent = AgentMetadata {
            protocol: 1,
            root_dir: root_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            state_dir: state_dir.to_path_buf(),
            service_name: "mchub".to_string(),
            service_user: "mchub".to_string(),
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        };
        atomic_write_file(
            &state_dir.join("agent.json"),
            &serde_json::to_vec(&agent).expect("agent json"),
            0o640,
        )
        .expect("write agent.json");

        cfg.jellyfin_url = Some(mock.origin.clone());
        cfg.update_mode_override = Some(UpdateMode::Systemd);
        cfg.update_api_base = mock.origin.clone();
        cfg.update_download_base = mock.origin.clone();
        cfg.update_allow_insecure_loopback = true;
    })
    .await;
    let cookie = seed_admin_cookie(&srv.state);
    let client = reqwest::Client::new();

    srv.state
        .updater
        .refresh_channel_cache(&srv.state.config, UpdateChannel::Stable, true, false)
        .await;

    let status: UpdateStatusResponse = client
        .get(srv.url("/api/hub/admin/updates"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("parse");
    assert!(status.layout_ok);
    assert!(status.capabilities.can_apply);
    assert!(status.capabilities.can_rollback);
    assert_eq!(
        status.previous.as_ref().map(|p| p.tag.as_str()),
        Some(prev_tag)
    );
    assert!(srv.root_dir.join("current").read_link().is_ok());

    // CAS mismatch returns 409.
    let cas_fail = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.0.0".into(),
            expected_current_version: "0.0.1".into(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: None,
        })
        .send()
        .await
        .expect("cas fail");
    assert_eq!(cas_fail.status(), StatusCode::CONFLICT);

    // Valid apply returns 202 and writes data_dir/updater/request.json.
    let accepted_resp = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.0.0".into(),
            expected_current_version: cur.version.clone(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: None,
        })
        .send()
        .await
        .expect("apply");
    assert_eq!(accepted_resp.status(), StatusCode::ACCEPTED);
    let accepted: UpdateOperationAccepted = accepted_resp.json().await.expect("parse accepted");
    assert_eq!(accepted.state, UpdateOperationState::Requested);
    assert!(srv.data_dir.join("updater").join("request.json").is_file());

    // Second rollback/apply while queued is rejected with 409.
    let dup = client
        .post(srv.url("/api/hub/admin/updates/rollback"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&RollbackUpdateRequest {
            expected_current_version: cur.version.clone(),
            restore_snapshot: false,
            password: None,
        })
        .send()
        .await
        .expect("dup");
    assert_eq!(dup.status(), StatusCode::CONFLICT);

    // Pending operation is readable by ID; invalid traversal ID returns 400.
    let op_resp = client
        .get(srv.url(&format!(
            "/api/hub/admin/updates/operations/{}",
            accepted.operation_id
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("get op");
    assert_eq!(op_resp.status(), StatusCode::OK);

    let bad_id = client
        .get(srv.url("/api/hub/admin/updates/operations/not-a-uuid"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("bad id");
    assert_eq!(bad_id.status(), StatusCode::BAD_REQUEST);

    // Write a terminal receipt & log and verify reading + idempotent startup audit reconciliation.
    let term_id = uuid::Uuid::new_v4().to_string();
    let receipt = UpdateOperationSummary {
        id: term_id.clone(),
        action: UpdateOperationAction::Apply,
        state: UpdateOperationState::RolledBack,
        channel: Some(UpdateChannel::Stable),
        from_version: cur.version,
        to_version: Some("9.0.0".into()),
        started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        completed_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
        exit_code: Some(2),
        error: Some("readiness probe timed out".into()),
        snapshot_path: None,
        snapshot_schema_version: Some(LATEST_SCHEMA_VERSION),
        has_log: true,
    };
    std::fs::create_dir_all(srv.state_dir.join("receipts")).expect("receipts dir");
    std::fs::create_dir_all(srv.state_dir.join("logs")).expect("logs dir");
    atomic_write_file(
        &srv.state_dir
            .join("receipts")
            .join(format!("{term_id}.json")),
        &serde_json::to_vec(&receipt).expect("receipt json"),
        0o640,
    )
    .expect("write receipt");
    atomic_write_file(
        &srv.state_dir.join("logs").join(format!("{term_id}.log")),
        b"line 1\nline 2\n",
        0o640,
    )
    .expect("write log");

    let log_resp = client
        .get(srv.url(&format!("/api/hub/admin/updates/operations/{term_id}/log")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("get log");
    assert_eq!(log_resp.status(), StatusCode::OK);
    assert_eq!(log_resp.text().await.expect("text"), "line 1\nline 2\n");

    reconcile_receipts_on_startup(Arc::clone(&srv.state)).await;
    reconcile_receipts_on_startup(Arc::clone(&srv.state)).await;
    assert!(srv
        .state
        .db
        .audit_exists("update_rolled_back", "update", &term_id)
        .expect("audit exists"));
}

#[tokio::test]
async fn orphaned_swapping_journal_sets_recovery_required_and_allows_rollback() {
    let mock = spawn_mock_upstream().await;
    let cur = current_build_info(None);
    let prev_tag = "v0.1.0";
    let orphan_id = uuid::Uuid::new_v4().to_string();
    let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);

    let srv = spawn_server(false, |cfg, data_dir, root_dir, state_dir| {
        let cur_slot = root_dir.join("releases").join(&cur.tag);
        let prev_slot = root_dir.join("releases").join(prev_tag);
        std::fs::create_dir_all(&cur_slot).expect("cur_slot");
        std::fs::create_dir_all(&prev_slot).expect("prev_slot");
        std::fs::create_dir_all(state_dir.join("receipts")).expect("receipts dir");
        atomic_swap_symlink(&root_dir.join("current"), &cur_slot).expect("current link");
        atomic_swap_symlink(&root_dir.join("previous"), &prev_slot).expect("previous link");

        let agent = AgentMetadata {
            protocol: 1,
            root_dir: root_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            state_dir: state_dir.to_path_buf(),
            service_name: "mchub".to_string(),
            service_user: "mchub".to_string(),
            updated_at: now.clone(),
        };
        atomic_write_file(
            &state_dir.join("agent.json"),
            &serde_json::to_vec(&agent).expect("agent json"),
            0o640,
        )
        .expect("write agent.json");

        let journal = RecoveryJournal {
            operation_id: orphan_id.clone(),
            action: UpdateOperationAction::Apply,
            state: UpdateOperationState::Swapping,
            from_version: cur.version.clone(),
            to_version: Some("9.0.0".to_string()),
            previous_slot: Some(prev_tag.to_string()),
            candidate_slot: Some("v9.0.0".to_string()),
            snapshot_path: None,
            snapshot_schema_version: None,
            snapshot_sha256: None,
            started_at: now.clone(),
            updated_at: now.clone(),
            error: None,
        };
        atomic_write_file(
            &state_dir.join("state.json"),
            &serde_json::to_vec(&journal).expect("journal json"),
            0o640,
        )
        .expect("write state.json");

        let orphan_receipt = UpdateOperationSummary {
            id: orphan_id.clone(),
            action: UpdateOperationAction::Apply,
            state: UpdateOperationState::Swapping,
            channel: Some(UpdateChannel::Stable),
            from_version: cur.version.clone(),
            to_version: Some("9.0.0".to_string()),
            started_at: now.clone(),
            updated_at: now.clone(),
            completed_at: None,
            exit_code: None,
            error: None,
            snapshot_path: None,
            snapshot_schema_version: None,
            has_log: false,
        };
        atomic_write_file(
            &state_dir.join("receipts").join(format!("{orphan_id}.json")),
            &serde_json::to_vec(&orphan_receipt).expect("receipt json"),
            0o640,
        )
        .expect("write orphan receipt");

        cfg.jellyfin_url = Some(mock.origin.clone());
        cfg.update_mode_override = Some(UpdateMode::Systemd);
        cfg.update_api_base = mock.origin.clone();
        cfg.update_download_base = mock.origin.clone();
        cfg.update_allow_insecure_loopback = true;
    })
    .await;
    let cookie = seed_admin_cookie(&srv.state);
    let client = reqwest::Client::new();

    let status: UpdateStatusResponse = client
        .get(srv.url("/api/hub/admin/updates"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("parse status");
    assert!(status.recovery_required);
    assert!(!status.capabilities.can_apply);
    assert!(status.capabilities.can_rollback);
    let op = status.operation.expect("orphaned operation surfaced");
    assert_eq!(op.state, UpdateOperationState::RecoveryRequired);
    assert!(op.error.as_deref().is_some_and(|e| !e.is_empty()));

    let receipt: UpdateOperationSummary = client
        .get(srv.url(&format!("/api/hub/admin/updates/operations/{orphan_id}")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("get orphan receipt")
        .json()
        .await
        .expect("parse orphan receipt");
    assert_eq!(receipt.state, UpdateOperationState::RecoveryRequired);
    assert!(receipt.error.as_deref().is_some_and(|e| !e.is_empty()));

    let rb_resp = client
        .post(srv.url("/api/hub/admin/updates/rollback"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&RollbackUpdateRequest {
            expected_current_version: cur.version,
            restore_snapshot: false,
            password: None,
        })
        .send()
        .await
        .expect("rollback request");
    assert_eq!(rb_resp.status(), StatusCode::ACCEPTED);
}

#[test]
fn schema_meta_allows_additive_and_rejects_breaking_or_stale_downgrade() {
    let temp = tempfile::tempdir().expect("tempdir");
    let db_path = temp.path().join("mchub.sqlite");
    let db = Db::open(&db_path).expect("open fresh");
    assert_eq!(db.schema_version().expect("ver"), LATEST_SCHEMA_VERSION);
    assert_eq!(
        db.schema_min_reader_version().expect("min reader"),
        MIN_READER_SCHEMA_VERSION
    );
    drop(db);

    // Matching schema_meta with min_reader_version <= LATEST_SCHEMA_VERSION succeeds without lowering user_version.
    {
        let conn = Connection::open(&db_path).expect("raw open");
        conn.execute_batch(&format!(
            "PRAGMA user_version = {}; UPDATE schema_meta SET schema_version = {}, min_reader_version = {} WHERE id = 1;",
            LATEST_SCHEMA_VERSION + 1,
            LATEST_SCHEMA_VERSION + 1,
            LATEST_SCHEMA_VERSION
        ))
        .expect("bump additive");
    }
    let reopened = Db::open(&db_path).expect("additive newer schema opens");
    assert_eq!(
        reopened.schema_version().expect("ver preserved"),
        LATEST_SCHEMA_VERSION + 1
    );
    drop(reopened);

    // Breaking min_reader_version > LATEST_SCHEMA_VERSION fails closed.
    {
        let conn = Connection::open(&db_path).expect("raw open");
        conn.execute_batch(&format!(
            "UPDATE schema_meta SET min_reader_version = {} WHERE id = 1;",
            LATEST_SCHEMA_VERSION + 1
        ))
        .expect("bump min_reader");
    }
    assert!(Db::open(&db_path).is_err());

    // Stale schema_meta (schema_version != user_version) fails closed even if min_reader_version is low.
    {
        let conn = Connection::open(&db_path).expect("raw open");
        conn.execute_batch(&format!(
            "PRAGMA user_version = {}; UPDATE schema_meta SET schema_version = {}, min_reader_version = 1 WHERE id = 1;",
            LATEST_SCHEMA_VERSION + 2,
            LATEST_SCHEMA_VERSION + 1
        ))
        .expect("desync schema_meta");
    }
    assert!(Db::open(&db_path).is_err());
}

#[test]
fn pre_migration_backups_are_listed_and_rotated_independently() {
    let temp = tempfile::tempdir().expect("tempdir");
    let cfg = Config::default_for_tests(
        "127.0.0.1:0".parse().expect("addr"),
        temp.path().to_path_buf(),
        temp.path().join("dist"),
    );
    let state = AppState::new(cfg).expect("state");
    run_backup(&state, None).expect("regular backup");

    let dir = state.config.backup_dir();
    for i in 0..4 {
        std::fs::write(
            dir.join(format!(
                "pre-migration-v9-to-v10-20261211-00000{i}-abc123.sqlite"
            )),
            b"stub",
        )
        .expect("write stub");
        std::thread::sleep(std::time::Duration::from_millis(10));
    }

    rotate_pre_migration_backups(&dir, 2);
    let listed = list_backups(&state.config).expect("list");
    assert_eq!(listed.backups.len(), 1);
    assert_eq!(listed.pre_migration_backups.len(), 2);
}

#[tokio::test]
async fn step_up_password_gates_apply_and_never_persists_secret() {
    let mock = spawn_mock_upstream().await;
    let cur = current_build_info(None);

    let srv = spawn_server(false, |cfg, data_dir, root_dir, state_dir| {
        let cur_slot = root_dir.join("releases").join(&cur.tag);
        let prev_slot = root_dir.join("releases").join("v0.1.6");
        std::fs::create_dir_all(&cur_slot).expect("cur_slot");
        std::fs::create_dir_all(&prev_slot).expect("prev_slot");
        let prev_manifest = serde_json::json!({
            "manifest": 1,
            "name": "mchub",
            "tag": "v0.1.6",
            "version": "0.1.6",
            "channel": "stable",
            "git_sha": "0000000000000000000000000000000000000000",
            "updater_protocol": 1,
            "db_schema_version": LATEST_SCHEMA_VERSION,
            "db_min_reader_version": LATEST_SCHEMA_VERSION,
            "artifacts": []
        });
        atomic_write_file(
            &prev_slot.join("release-manifest.json"),
            &serde_json::to_vec(&prev_manifest).expect("prev manifest"),
            0o644,
        )
        .expect("write prev manifest");
        atomic_swap_symlink(&root_dir.join("current"), &cur_slot).expect("current link");
        atomic_swap_symlink(&root_dir.join("previous"), &prev_slot).expect("previous link");
        let agent = AgentMetadata {
            protocol: 1,
            root_dir: root_dir.to_path_buf(),
            data_dir: data_dir.to_path_buf(),
            state_dir: state_dir.to_path_buf(),
            service_name: "mchub".to_string(),
            service_user: "mchub".to_string(),
            updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        };
        atomic_write_file(
            &state_dir.join("agent.json"),
            &serde_json::to_vec(&agent).expect("agent json"),
            0o640,
        )
        .expect("write agent.json");

        cfg.jellyfin_url = Some(mock.origin.clone());
        cfg.update_mode_override = Some(UpdateMode::Systemd);
        cfg.update_require_password = true;
        cfg.update_api_base = mock.origin.clone();
        cfg.update_download_base = mock.origin.clone();
        cfg.update_allow_insecure_loopback = true;
    })
    .await;
    let cookie = seed_admin_cookie(&srv.state);
    let client = reqwest::Client::new();

    srv.state
        .updater
        .refresh_channel_cache(&srv.state.config, UpdateChannel::Stable, true, false)
        .await;

    let status: UpdateStatusResponse = client
        .get(srv.url("/api/hub/admin/updates"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("status")
        .json()
        .await
        .expect("parse");
    assert!(status.require_password);

    let missing = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.0.0".into(),
            expected_current_version: cur.version.clone(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: None,
        })
        .send()
        .await
        .expect("missing pw");
    assert_eq!(missing.status(), StatusCode::BAD_REQUEST);
    let missing_body: mchub_models::ApiErrorResponse = missing.json().await.expect("parse");
    assert_eq!(missing_body.code, "step_up_required");

    let wrong = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.0.0".into(),
            expected_current_version: cur.version.clone(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: Some("wrong-password".into()),
        })
        .send()
        .await
        .expect("wrong pw");
    assert_eq!(wrong.status(), StatusCode::UNAUTHORIZED);
    let wrong_body: mchub_models::ApiErrorResponse = wrong.json().await.expect("parse");
    assert_eq!(wrong_body.code, "step_up_failed");

    let secret = "correct-step-up-secret";
    let ok = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.0.0".into(),
            expected_current_version: cur.version.clone(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: Some(secret.into()),
        })
        .send()
        .await
        .expect("ok pw");
    assert_eq!(ok.status(), StatusCode::ACCEPTED);

    let req_path = srv.data_dir.join("updater").join("request.json");
    let queued = std::fs::read_to_string(&req_path).expect("read queued request");
    assert!(!queued.contains(secret));
    std::fs::remove_file(&req_path).expect("clear queued apply");

    // Rollback enforces the exact same coded step-up password contract (requests 4 and 5 fit
    // inside `update_action_limiter`'s 5-per-300s window alongside the 3 apply checks above).
    srv.state
        .db
        .upsert_user("admin-1", "admin", "Admin", true, None)
        .expect("upsert admin");
    let rb_missing = client
        .post(srv.url("/api/hub/admin/updates/rollback"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&RollbackUpdateRequest {
            expected_current_version: cur.version.clone(),
            restore_snapshot: false,
            password: None,
        })
        .send()
        .await
        .expect("rb missing pw");
    assert_eq!(rb_missing.status(), StatusCode::BAD_REQUEST);
    let rb_missing_body: mchub_models::ApiErrorResponse = rb_missing.json().await.expect("parse");
    assert_eq!(rb_missing_body.code, "step_up_required");

    let rb_ok = client
        .post(srv.url("/api/hub/admin/updates/rollback"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&RollbackUpdateRequest {
            expected_current_version: cur.version,
            restore_snapshot: false,
            password: Some(secret.into()),
        })
        .send()
        .await
        .expect("rb ok pw");
    assert_eq!(rb_ok.status(), StatusCode::ACCEPTED);
    let rb_queued = std::fs::read_to_string(&req_path).expect("read queued rollback");
    assert!(!rb_queued.contains(secret));
}

#[test]
fn workspace_state_serde_json_distinguishes_absent_null_and_value() {
    let absent: mchub_models::UpdateWorkspaceStateRequest =
        serde_json::from_str(r#"{"device_id":"d1","device_label":"Desk"}"#).expect("parse absent");
    assert_eq!(absent.discuss_thread_id, None);
    assert_eq!(absent.issues_detail_id, None);

    let cleared: mchub_models::UpdateWorkspaceStateRequest = serde_json::from_str(concat!(
        r#"{"device_id":"d1","device_label":"Desk","#,
        r#""discuss_thread_id":null,"issues_detail_id":null}"#,
    ))
    .expect("parse null");
    assert_eq!(cleared.discuss_thread_id, Some(None));
    assert_eq!(cleared.issues_detail_id, Some(None));

    let set: mchub_models::UpdateWorkspaceStateRequest = serde_json::from_str(concat!(
        r#"{"device_id":"d1","device_label":"Desk","#,
        r#""discuss_thread_id":"t-42","issues_detail_id":"i-7"}"#,
    ))
    .expect("parse value");
    assert_eq!(set.discuss_thread_id, Some(Some("t-42".to_string())));
    assert_eq!(set.issues_detail_id, Some(Some("i-7".to_string())));
}

#[tokio::test]
async fn create_mute_succeeds_past_200_users_and_demoted_admin_cannot_announce() {
    let demote_app = Router::new().route(
        "/Users/Me",
        get(|| async {
            Json(serde_json::json!({
                "Id": "admin-1",
                "Name": "admin",
                "Policy": { "IsAdministrator": false, "IsDisabled": false }
            }))
        }),
    );
    let demote_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let demote_origin = format!("http://{}", demote_listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        axum::serve(demote_listener, demote_app)
            .await
            .expect("serve demote mock");
    });

    // 1. Demoted admin (SQLite still says is_admin = true) is rejected on announcements.
    let demote_srv = spawn_server(false, |cfg, _, _, _| {
        cfg.jellyfin_url = Some(demote_origin.clone());
    })
    .await;
    let demote_cookie = seed_admin_cookie(&demote_srv.state);
    let client = reqwest::Client::new();
    let announce_resp = client
        .post(demote_srv.url("/api/hub/announcements"))
        .header(header::COOKIE, &demote_cookie)
        .header(header::ORIGIN, &demote_srv.origin)
        .json(&serde_json::json!({
            "title": "Should fail",
            "body": "Demoted admin cannot publish",
            "tone": "info"
        }))
        .send()
        .await
        .expect("announce");
    assert_eq!(announce_resp.status(), StatusCode::FORBIDDEN);

    // 2. Trusted-proxy peer-aware CSRF + create_mute beyond LIMIT 200 users.
    let mock = spawn_mock_upstream().await;
    let srv = spawn_server(false, |cfg, _, _, _| {
        cfg.jellyfin_url = Some(mock.origin.clone());
        cfg.trust_proxy = true;
        cfg.public_origin = None;
    })
    .await;
    let cookie = seed_admin_cookie(&srv.state);
    for i in 0..205 {
        let id = format!("user-{i:03}");
        let name = format!("aaa_member_{i:03}");
        srv.state
            .db
            .upsert_user(&id, &name, &name, false, None)
            .expect("seed user");
    }
    srv.state
        .db
        .upsert_user("user-zzz", "zzz_tail_member", "Tail Member", false, None)
        .expect("seed tail user");

    let mute_resp = client
        .post(srv.url("/api/hub/admin/mutes"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, "https://hub.trusted.example")
        .header("x-forwarded-proto", "https")
        .header("x-forwarded-host", "hub.trusted.example")
        .json(&mchub_models::CreateMuteRequest {
            user_id: "user-zzz".into(),
            duration_minutes: 15,
            reason: Some("test past 200 users".into()),
        })
        .send()
        .await
        .expect("mute user");
    assert_eq!(mute_resp.status(), StatusCode::OK);

    // 3. ApiError::with_code preserves custom machine-readable error code.
    let custom = mchub_server::error::ApiError::with_code(
        StatusCode::CONFLICT,
        "custom_conflict_code",
        "details",
    );
    assert_eq!(custom.status_code(), StatusCode::CONFLICT);
    assert_eq!(custom.code(), "custom_conflict_code");
}
