use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use axum::{
    extract::State,
    http::{header, HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use blake2::Blake2b512;
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{
    ApplyUpdateRequest, LoginRequest, PublicConfig, RollbackUpdateRequest, SetUpdateChannelRequest,
    UpdateChannel, UpdateContainerHookKind, UpdateMode, UpdateOperationAccepted,
    UpdateOperationAction, UpdateOperationState, UpdateOperationSummary, UpdateReadinessResponse,
    UpdateReadinessStatus, UpdateSchemaChange, UpdateSignaturePolicy, UpdateSignatureStatus,
    UpdateStatusResponse,
};
use mchub_server::{
    backup::{list_backups, rotate_pre_migration_backups, run_backup},
    build_router,
    config::Config,
    crypto::Crypto,
    db::{Db, LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION},
    state::AppState,
    updater::{
        container_hook::{
            compute_generic_hook_signature, dispatch_container_hook, validate_hook_ip,
            ContainerHookConfig, ContainerHookDispatchRequest, GenericHookPayload,
            MAX_HOOK_RESPONSE_BYTES,
        },
        manager::{atomic_swap_symlink, atomic_write_file, AgentMetadata, RecoveryJournal},
        parse_utc_maintenance_window, read_pending_container_hook_op,
        reconcile_container_hook_with_version, reconcile_receipts_on_startup,
        signing::{verify_sha256sums_signature, PRODUCTION_PUBLIC_KEYS, PRODUCTION_SLOT1_KEY_ID},
        version::{current_build_info, parse_release_tag, DEFAULT_UPDATE_REPO},
    },
};
use ring::signature::{Ed25519KeyPair, KeyPair};
use rusqlite::Connection;
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Mutex as AsyncMutex;

struct TestMinisignKey {
    kp: Ed25519KeyPair,
    key_id: [u8; 8],
    pub_base64: String,
    key_id_hex: String,
}

impl TestMinisignKey {
    fn new(seed: [u8; 32], key_id: [u8; 8]) -> Self {
        let kp = Ed25519KeyPair::from_seed_unchecked(&seed).expect("test ed25519 keypair");
        let mut pub_bin = Vec::with_capacity(42);
        pub_bin.extend_from_slice(b"Ed");
        pub_bin.extend_from_slice(&key_id);
        pub_bin.extend_from_slice(kp.public_key().as_ref());
        let pub_base64 = BASE64_STANDARD.encode(&pub_bin);
        let key_id_hex = format!("{:016X}", u64::from_le_bytes(key_id));
        Self {
            kp,
            key_id,
            pub_base64,
            key_id_hex,
        }
    }

    fn sign(&self, data: &[u8], trusted_comment: &str) -> String {
        let prehash = Blake2b512::digest(data);
        let sig = self.kp.sign(prehash.as_slice());
        let mut line1_bin = Vec::with_capacity(74);
        line1_bin.extend_from_slice(b"ED");
        line1_bin.extend_from_slice(&self.key_id);
        line1_bin.extend_from_slice(sig.as_ref());

        let mut global_msg = Vec::with_capacity(64 + trusted_comment.len());
        global_msg.extend_from_slice(sig.as_ref());
        global_msg.extend_from_slice(trusted_comment.as_bytes());
        let global_sig = self.kp.sign(&global_msg);

        format!(
            "untrusted comment: test minisign signature\n{}\ntrusted comment: {}\n{}\n",
            BASE64_STANDARD.encode(&line1_bin),
            trusted_comment,
            BASE64_STANDARD.encode(global_sig.as_ref())
        )
    }
}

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
    pub_key: String,
    key_id_hex: String,
}

async fn spawn_mock_upstream() -> MockUpstream {
    let signing_key = TestMinisignKey::new([0x42; 32], [0xAA, 0xBB, 0xCC, 0xDD, 1, 2, 3, 4]);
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
    let stable_sig = signing_key.sign(
        stable_sums.as_bytes(),
        "mchub release tag=v9.0.0 channel=stable",
    );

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
    let nightly_sig = signing_key.sign(
        nightly_sums.as_bytes(),
        "mchub release tag=v9.1.0-nightly.12.1 channel=nightly",
    );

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
            { "name": "sha256sums.txt.minisig", "size": stable_sig.len() },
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
                { "name": "sha256sums.txt.minisig", "size": nightly_sig.len() },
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
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("x-emby-authorization")
                    .or_else(|| headers.get(header::AUTHORIZATION))
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth.contains("jf-member-tok") {
                    Json(serde_json::json!({
                        "Id": "member-1",
                        "Name": "alex",
                        "Policy": { "IsAdministrator": false, "IsDisabled": false }
                    }))
                } else {
                    Json(serde_json::json!({
                        "Id": "admin-1",
                        "Name": "admin",
                        "Policy": { "IsAdministrator": true, "IsDisabled": false }
                    }))
                }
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
            "/McEveritts/McHub/releases/download/v9.0.0/sha256sums.txt.minisig",
            get(move || {
                let s = stable_sig.clone();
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
            "/McEveritts/McHub/releases/download/v9.1.0-nightly.12.1/sha256sums.txt.minisig",
            get(move || {
                let s = nightly_sig.clone();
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
        pub_key: signing_key.pub_base64,
        key_id_hex: signing_key.key_id_hex,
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
        cfg.update_trusted_keys = vec![mock.pub_key.clone()];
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
        cfg.update_trusted_keys = vec![mock.pub_key.clone()];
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
        signature_status: Some(UpdateSignatureStatus::Verified),
        signature_key_id: Some(mock.key_id_hex.clone()),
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
            signature_status: None,
            signature_key_id: None,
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
        cfg.update_trusted_keys = vec![mock.pub_key.clone()];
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
        cfg.update_trusted_keys = vec![mock.pub_key.clone()];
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

fn seed_member_cookie(state: &AppState) -> String {
    state
        .db
        .upsert_user("member-1", "alex", "Alex", false, None)
        .expect("upsert member");
    let raw = Crypto::generate_session_token();
    let hash = Crypto::hash_token(&raw);
    let enc = state.crypto.encrypt_str("jf-member-tok").expect("encrypt");
    let exp = (Utc::now() + ChronoDuration::hours(24)).to_rfc3339_opts(SecondsFormat::Millis, true);
    state
        .db
        .create_session(
            &hash, "member-1", &enc, "dev-m1", None, None, None, None, &exp, None, None,
        )
        .expect("create member session");
    format!("mchub_session={raw}")
}

#[test]
fn production_minisign_slot1_key_parses_and_policies_behave_as_specified() {
    let slot1 = PRODUCTION_PUBLIC_KEYS[0].expect("slot 1 populated");
    assert!(PRODUCTION_PUBLIC_KEYS[1].is_none());
    minisign_verify::PublicKey::from_base64(slot1).expect("production slot 1 key parses");
    let parsed = mchub_server::updater::signing::parse_public_key_with_id(slot1)
        .expect("parse slot 1 with key id");
    assert_eq!(parsed.key_id, PRODUCTION_SLOT1_KEY_ID);

    let key = TestMinisignKey::new([0x11; 32], [1, 2, 3, 4, 5, 6, 7, 8]);
    let sums = b"aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa  mchub-v0.1.9-linux-x86_64.tar.gz\n";
    let valid_sig = key.sign(sums, "mchub release tag=v0.1.9 channel=stable");
    let v019 = parse_release_tag("v0.1.9").unwrap();
    let v019_nightly = parse_release_tag("v0.1.9-nightly.1.1").unwrap();
    let v018 = parse_release_tag("v0.1.8").unwrap();
    let keys = vec![key.pub_base64.clone()];

    // Valid signature passes.
    let ok = verify_sha256sums_signature(
        UpdateSignaturePolicy::Auto,
        DEFAULT_UPDATE_REPO,
        &keys,
        &v019,
        "v0.1.9",
        UpdateChannel::Stable,
        sums,
        Some(valid_sig.as_bytes()),
    );
    assert_eq!(ok.status, UpdateSignatureStatus::Verified);
    assert_eq!(ok.key_id.as_deref(), Some(key.key_id_hex.as_str()));

    // Tampered sha256sums.txt rejected.
    let tampered = verify_sha256sums_signature(
        UpdateSignaturePolicy::Auto,
        DEFAULT_UPDATE_REPO,
        &keys,
        &v019,
        "v0.1.9",
        UpdateChannel::Stable,
        b"tampered",
        Some(valid_sig.as_bytes()),
    );
    assert_eq!(tampered.status, UpdateSignatureStatus::Invalid);
    assert!(!tampered.is_allowed());

    // Stripped .minisig on >= 0.1.9-0 (both stable and nightly) blocked in auto AND required.
    for (ver, tag, chan) in [
        (&v019, "v0.1.9", UpdateChannel::Stable),
        (&v019_nightly, "v0.1.9-nightly.1.1", UpdateChannel::Nightly),
    ] {
        for policy in [UpdateSignaturePolicy::Auto, UpdateSignaturePolicy::Required] {
            let stripped = verify_sha256sums_signature(
                policy,
                DEFAULT_UPDATE_REPO,
                &keys,
                ver,
                tag,
                chan,
                sums,
                None,
            );
            assert_eq!(stripped.status, UpdateSignatureStatus::Missing);
            assert!(!stripped.is_allowed());
        }
    }

    // Trusted-comment tag & channel mismatch rejected.
    let wrong_chan = verify_sha256sums_signature(
        UpdateSignaturePolicy::Auto,
        DEFAULT_UPDATE_REPO,
        &keys,
        &v019,
        "v0.1.9",
        UpdateChannel::Nightly,
        sums,
        Some(valid_sig.as_bytes()),
    );
    assert_eq!(wrong_chan.status, UpdateSignatureStatus::Invalid);

    let wrong_tag = verify_sha256sums_signature(
        UpdateSignaturePolicy::Auto,
        DEFAULT_UPDATE_REPO,
        &keys,
        &v019_nightly,
        "v0.1.9-nightly.1.1",
        UpdateChannel::Stable,
        sums,
        Some(valid_sig.as_bytes()),
    );
    assert_eq!(wrong_tag.status, UpdateSignatureStatus::Invalid);

    // Legacy < 0.1.9-0 unsigned fallback allowed in auto, rejected in required.
    let legacy_auto = verify_sha256sums_signature(
        UpdateSignaturePolicy::Auto,
        DEFAULT_UPDATE_REPO,
        &[],
        &v018,
        "v0.1.8",
        UpdateChannel::Stable,
        sums,
        None,
    );
    assert_eq!(legacy_auto.status, UpdateSignatureStatus::LegacyUnsigned);
    assert!(legacy_auto.is_allowed());

    let legacy_req = verify_sha256sums_signature(
        UpdateSignaturePolicy::Required,
        DEFAULT_UPDATE_REPO,
        &[],
        &v018,
        "v0.1.8",
        UpdateChannel::Stable,
        sums,
        None,
    );
    assert_eq!(legacy_req.status, UpdateSignatureStatus::Missing);
    assert!(!legacy_req.is_allowed());
}

#[tokio::test]
async fn stripped_or_tampered_minisig_surfaces_badge_and_blocks_apply() {
    let arch = std::env::consts::ARCH.to_string();
    let tag = "v9.2.0";
    let asset = format!("mchub-{tag}-linux-{arch}.tar.gz");
    let fake_sha = "b".repeat(64);
    let manifest = serde_json::json!({
        "manifest": 1,
        "name": "mchub",
        "tag": tag,
        "version": "9.2.0",
        "channel": "stable",
        "git_sha": "3333333333333333333333333333333333333333",
        "source_ref": "refs/tags/v9.2.0",
        "built_at": "2026-12-12T00:00:00Z",
        "updater_protocol": 1,
        "db_schema_version": LATEST_SCHEMA_VERSION,
        "db_min_reader_version": MIN_READER_SCHEMA_VERSION,
        "artifacts": [{
            "name": asset,
            "arch": arch,
            "sha256": fake_sha,
            "size": 1024,
            "glibc_max": "2.36"
        }]
    })
    .to_string();
    let manifest_sha = hex::encode(Sha256::digest(manifest.as_bytes()));
    let sums = format!("{fake_sha}  {asset}\n{manifest_sha}  release-manifest.json\n");
    let release_json = serde_json::json!({
        "tag_name": tag,
        "target_commitish": "main",
        "draft": false,
        "prerelease": false,
        "published_at": "2026-12-12T00:00:00Z",
        "html_url": format!("https://github.com/McEveritts/McHub/releases/tag/{tag}"),
        "body": "Stripped signature release",
        "author": { "login": "github-actions[bot]" },
        "assets": [
            { "name": asset, "size": 1024 },
            { "name": "sha256sums.txt", "size": sums.len() },
            { "name": "release-manifest.json", "size": manifest.len() }
        ]
    });

    let app = Router::new()
        .route(
            "/Users/Me",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get("x-emby-authorization")
                    .or_else(|| headers.get(header::AUTHORIZATION))
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth.contains("jf-member-tok") {
                    Json(serde_json::json!({
                        "Id": "member-1",
                        "Name": "alex",
                        "Policy": { "IsAdministrator": false, "IsDisabled": false }
                    }))
                } else {
                    Json(serde_json::json!({
                        "Id": "admin-1",
                        "Name": "admin",
                        "Policy": { "IsAdministrator": true, "IsDisabled": false }
                    }))
                }
            }),
        )
        .route(
            "/repos/McEveritts/McHub/releases/latest",
            get(move || {
                let rel = release_json.clone();
                async move { Json(rel) }
            }),
        )
        .route(
            "/McEveritts/McHub/releases/download/v9.2.0/sha256sums.txt",
            get(move || {
                let s = sums.clone();
                async move { s }
            }),
        )
        .route(
            "/McEveritts/McHub/releases/download/v9.2.0/release-manifest.json",
            get(move || {
                let m = manifest.clone();
                async move { m }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
    let origin = format!("http://{}", listener.local_addr().expect("addr"));
    tokio::spawn(async move {
        axum::serve(listener, app).await.expect("serve");
    });

    let cur = current_build_info(None);
    let srv = spawn_server(false, |cfg, data_dir, root_dir, state_dir| {
        let cur_slot = root_dir.join("releases").join(&cur.tag);
        std::fs::create_dir_all(&cur_slot).expect("cur_slot");
        atomic_swap_symlink(&root_dir.join("current"), &cur_slot).expect("current link");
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
        cfg.jellyfin_url = Some(origin.clone());
        cfg.update_mode_override = Some(UpdateMode::Systemd);
        cfg.update_api_base = origin.clone();
        cfg.update_download_base = origin.clone();
        cfg.update_allow_insecure_loopback = true;
        cfg.update_signature_policy = UpdateSignaturePolicy::Auto;
    })
    .await;

    let cookie = seed_admin_cookie(&srv.state);
    let client = reqwest::Client::new();

    let status: UpdateStatusResponse = client
        .post(srv.url("/api/hub/admin/updates/check"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("check")
        .json()
        .await
        .expect("parse");
    let avail = status.available.expect("available");
    assert_eq!(avail.signature_status, UpdateSignatureStatus::Missing);

    // Apply is blocked with 422 Unprocessable Entity.
    let apply = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: tag.into(),
            expected_current_version: cur.version,
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: None,
        })
        .send()
        .await
        .expect("apply");
    assert_eq!(apply.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn container_hook_security_hmac_step_up_managed_block_and_reconciliation() {
    // 1. SSRF / IMDS & private IP checks.
    assert!(validate_hook_ip("169.254.169.254".parse().unwrap()).is_err());
    assert!(validate_hook_ip("fe80::1".parse().unwrap()).is_err());
    assert!(validate_hook_ip("fd00:ec2::254".parse().unwrap()).is_err());
    assert!(validate_hook_ip("::ffff:169.254.169.254".parse().unwrap()).is_err());
    assert!(validate_hook_ip("0.0.0.0".parse().unwrap()).is_err());
    assert!(validate_hook_ip("172.18.0.5".parse().unwrap()).is_ok());
    assert!(validate_hook_ip("192.168.1.20".parse().unwrap()).is_ok());
    assert!(validate_hook_ip("10.0.0.5".parse().unwrap()).is_ok());
    assert!(validate_hook_ip("127.0.0.1".parse().unwrap()).is_ok());

    // 2. Spawn mock container hook receiver (generic HMAC + oversized response + error leak test).
    #[derive(Clone, Default)]
    struct CapturedHook {
        timestamp: String,
        signature: String,
        body: Vec<u8>,
        hits: usize,
    }
    let captured = Arc::new(AsyncMutex::new(CapturedHook::default()));
    let cap_ok = Arc::clone(&captured);
    let hook_secret = "super-secret-container-hook-token";

    let hook_app = Router::new()
        .route(
            "/hooks/mchub-secret-path",
            post(move |headers: HeaderMap, body: axum::body::Bytes| {
                let cap = Arc::clone(&cap_ok);
                async move {
                    let mut lock = cap.lock().await;
                    lock.timestamp = headers
                        .get("x-mchub-timestamp")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    lock.signature = headers
                        .get("x-mchub-signature-256")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    lock.body = body.to_vec();
                    lock.hits += 1;
                    // Return 16 KiB body to verify 4 KiB read cap + discard.
                    (StatusCode::OK, "X".repeat(16 * 1024))
                }
            }),
        )
        .route(
            "/hooks/fail-leaky",
            post(|| async {
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "SENSITIVE-UPSTREAM-STACKTRACE-DO-NOT-LEAK",
                )
            }),
        )
        .route(
            "/hooks/redirect",
            post(|| async {
                (
                    StatusCode::FOUND,
                    [(header::LOCATION, "http://169.254.169.254/latest/meta-data/")],
                )
            }),
        )
        .route(
            "/hooks/watchtower",
            post(|headers: HeaderMap| async move {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if auth == "Bearer watchtower-tok-123" {
                    StatusCode::OK
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }),
        )
        .route(
            "/hooks/portainer",
            post(|headers: HeaderMap| async move {
                let key = headers
                    .get("x-api-key")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or_default();
                if key == "portainer-key-456" {
                    StatusCode::NO_CONTENT
                } else {
                    StatusCode::UNAUTHORIZED
                }
            }),
        );

    let hook_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind hook");
    let hook_addr = hook_listener.local_addr().expect("hook addr");
    tokio::spawn(async move {
        axum::serve(hook_listener, hook_app)
            .await
            .expect("serve hook");
    });

    // Verify response body cap (<= 4 KiB) and Debug redaction directly.
    let hook_url = format!("http://{hook_addr}/hooks/mchub-secret-path");
    let direct_cfg = ContainerHookConfig::parse_and_validate(
        &hook_url,
        Some(hook_secret.to_string()),
        UpdateContainerHookKind::Generic,
    )
    .expect("valid hook");
    let dbg = format!("{direct_cfg:?}");
    assert!(!dbg.contains("mchub-secret-path"));
    assert!(!dbg.contains(hook_secret));
    assert!(dbg.contains("[REDACTED]"));

    let outcome = dispatch_container_hook(
        &direct_cfg,
        &ContainerHookDispatchRequest {
            target_tag: "v9.0.0".into(),
            target_version: "9.0.0".into(),
            current_version: "0.1.8".into(),
            channel: UpdateChannel::Stable,
        },
    )
    .await
    .expect("dispatch ok");
    assert_eq!(outcome.status_code, 200);
    assert!(outcome.bytes_discarded <= MAX_HOOK_RESPONSE_BYTES);

    // Verify redirect is rejected (never followed) and upstream error body is never leaked.
    let redir_cfg = ContainerHookConfig::parse_and_validate(
        &format!("http://{hook_addr}/hooks/redirect"),
        None,
        UpdateContainerHookKind::Generic,
    )
    .expect("redir cfg");
    let redir_err = dispatch_container_hook(
        &redir_cfg,
        &ContainerHookDispatchRequest {
            target_tag: "v9.0.0".into(),
            target_version: "9.0.0".into(),
            current_version: "0.1.8".into(),
            channel: UpdateChannel::Stable,
        },
    )
    .await
    .unwrap_err();
    assert!(redir_err.to_string().contains("redirect"));

    let leaky_cfg = ContainerHookConfig::parse_and_validate(
        &format!("http://{hook_addr}/hooks/fail-leaky"),
        None,
        UpdateContainerHookKind::Generic,
    )
    .expect("leaky cfg");
    let leaky_err = dispatch_container_hook(
        &leaky_cfg,
        &ContainerHookDispatchRequest {
            target_tag: "v9.0.0".into(),
            target_version: "9.0.0".into(),
            current_version: "0.1.8".into(),
            channel: UpdateChannel::Stable,
        },
    )
    .await
    .unwrap_err();
    assert!(!leaky_err
        .to_string()
        .contains("SENSITIVE-UPSTREAM-STACKTRACE"));

    // Verify watchtower Bearer and portainer X-API-Key request formats.
    let wt_cfg = ContainerHookConfig::parse_and_validate(
        &format!("http://{hook_addr}/hooks/watchtower"),
        Some("watchtower-tok-123".into()),
        UpdateContainerHookKind::Watchtower,
    )
    .expect("wt cfg");
    let wt_res = dispatch_container_hook(
        &wt_cfg,
        &ContainerHookDispatchRequest {
            target_tag: "v9.0.0".into(),
            target_version: "9.0.0".into(),
            current_version: "0.1.8".into(),
            channel: UpdateChannel::Stable,
        },
    )
    .await
    .expect("watchtower dispatch");
    assert_eq!(wt_res.status_code, 200);

    let pt_cfg = ContainerHookConfig::parse_and_validate(
        &format!("http://{hook_addr}/hooks/portainer"),
        Some("portainer-key-456".into()),
        UpdateContainerHookKind::Portainer,
    )
    .expect("pt cfg");
    let pt_res = dispatch_container_hook(
        &pt_cfg,
        &ContainerHookDispatchRequest {
            target_tag: "v9.0.0".into(),
            target_version: "9.0.0".into(),
            current_version: "0.1.8".into(),
            channel: UpdateChannel::Stable,
        },
    )
    .await
    .expect("portainer dispatch");
    assert_eq!(pt_res.status_code, 204);

    // Reset capture hits before full API integration check.
    captured.lock().await.hits = 0;

    // 3. Full API integration in Container mode with step-up password + auto-window.
    let mock = spawn_mock_upstream().await;
    let cur = current_build_info(None);
    let srv = spawn_server(false, |cfg, _, _, _| {
        cfg.jellyfin_url = Some(mock.origin.clone());
        cfg.update_mode_override = Some(UpdateMode::Container);
        cfg.update_api_base = mock.origin.clone();
        cfg.update_download_base = mock.origin.clone();
        cfg.update_allow_insecure_loopback = true;
        cfg.update_trusted_keys = vec![mock.pub_key.clone()];
        cfg.update_require_password = true;
        cfg.update_auto_window = Some(parse_utc_maintenance_window("03:00-05:00").unwrap());
        cfg.update_container_hook = Some(direct_cfg.clone());
    })
    .await;
    let cookie = seed_admin_cookie(&srv.state);
    let client = reqwest::Client::new();

    srv.state
        .updater
        .refresh_channel_cache(&srv.state.config, UpdateChannel::Stable, true, false)
        .await;

    let status_text = client
        .get(srv.url("/api/hub/admin/updates"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("get status")
        .text()
        .await
        .expect("text");
    assert!(!status_text.contains("mchub-secret-path"));
    assert!(!status_text.contains(hook_secret));

    let status: UpdateStatusResponse = serde_json::from_str(&status_text).expect("parse status");
    assert_eq!(status.mode, UpdateMode::Container);
    assert!(status.capabilities.can_apply);
    assert_eq!(
        status
            .container_hook
            .as_ref()
            .map(|h| h.target_host.as_str()),
        Some(hook_addr.to_string().as_str())
    );
    assert!(status.rollback_pull_command.is_some());
    assert_eq!(
        status.auto_window.as_ref().map(|w| w.window.as_str()),
        Some("03:00-05:00")
    );
    assert!(status
        .auto_window
        .as_ref()
        .is_some_and(|w| !w.next_start_at.is_empty()));
    let avail = status.available.expect("available");
    assert_eq!(avail.signature_status, UpdateSignatureStatus::Verified);

    // Step-up password is required before triggering container hook.
    let no_pw = client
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
        .expect("apply no pw");
    assert_eq!(no_pw.status(), StatusCode::BAD_REQUEST);
    assert_eq!(captured.lock().await.hits, 0);

    // Valid step-up password dispatches container hook with valid HMAC-SHA256.
    let ok_apply = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.0.0".into(),
            expected_current_version: cur.version.clone(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: Some("correct-step-up-secret".into()),
        })
        .send()
        .await
        .expect("apply ok");
    assert_eq!(ok_apply.status(), StatusCode::ACCEPTED);
    let accepted: UpdateOperationAccepted = ok_apply.json().await.expect("parse accepted");
    assert_eq!(accepted.state, UpdateOperationState::Starting);

    {
        let cap = captured.lock().await;
        assert_eq!(cap.hits, 1);
        let expected_sig = compute_generic_hook_signature(hook_secret, &cap.timestamp, &cap.body);
        assert_eq!(cap.signature, expected_sig);
        let payload: GenericHookPayload =
            serde_json::from_slice(&cap.body).expect("parse generic payload");
        assert_eq!(payload.event, "update_requested");
        assert_eq!(payload.target_tag, "v9.0.0");
        assert_eq!(payload.target_version, "9.0.0");
        assert_eq!(payload.current_version, cur.version);
        assert_eq!(payload.channel, UpdateChannel::Stable);
        assert_eq!(payload.timestamp, cap.timestamp);
    }

    assert!(srv
        .state
        .db
        .audit_exists(
            "update_container_hook_requested",
            "update",
            &accepted.operation_id
        )
        .expect("audit exists"));
    assert!(read_pending_container_hook_op(&srv.state.db).is_some());

    // Single in-flight guard blocks second concurrent apply with 409 Conflict.
    let dup = client
        .post(srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.0.0".into(),
            expected_current_version: cur.version.clone(),
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: Some("correct-step-up-secret".into()),
        })
        .send()
        .await
        .expect("dup apply");
    assert_eq!(dup.status(), StatusCode::CONFLICT);

    // 4. Startup reconciliation: stays pending under 15m, marks Failed after 15m, marks Succeeded on version match.
    assert!(reconcile_container_hook_with_version(
        &srv.state.db,
        &cur.version,
        Utc::now() + ChronoDuration::minutes(5),
    )
    .is_none());
    let succeeded = reconcile_container_hook_with_version(&srv.state.db, "9.0.0", Utc::now())
        .expect("reconciled succeeded");
    assert_eq!(succeeded.state, UpdateOperationState::Succeeded);
    assert!(read_pending_container_hook_op(&srv.state.db).is_none());
    assert!(srv
        .state
        .db
        .audit_exists("update_succeeded", "update", &accepted.operation_id)
        .expect("audit succeeded"));

    // Seed another pending op and verify 15-minute timeout marks Failed.
    let timeout_op = mchub_server::updater::PendingContainerHookOp {
        id: uuid::Uuid::new_v4().to_string(),
        channel: UpdateChannel::Stable,
        from_version: cur.version.clone(),
        target_tag: "v9.0.0".into(),
        target_version: "9.0.0".into(),
        target_host: hook_addr.to_string(),
        kind: UpdateContainerHookKind::Generic,
        signature_status: UpdateSignatureStatus::Verified,
        signature_key_id: Some(mock.key_id_hex.clone()),
        started_at: (Utc::now() - ChronoDuration::minutes(16))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
        updated_at: (Utc::now() - ChronoDuration::minutes(16))
            .to_rfc3339_opts(SecondsFormat::Millis, true),
    };
    mchub_server::updater::write_pending_container_hook_op(&srv.state.db, Some(&timeout_op), None)
        .expect("write pending");
    let failed = reconcile_container_hook_with_version(&srv.state.db, &cur.version, Utc::now())
        .expect("reconciled failed");
    assert_eq!(failed.state, UpdateOperationState::Failed);
    assert!(read_pending_container_hook_op(&srv.state.db).is_none());
    assert!(srv
        .state
        .db
        .audit_exists("update_failed", "update", &timeout_op.id)
        .expect("audit failed"));

    // 4c. Floating container tag (:latest / :nightly) landing on a newer version than target_version succeeds.
    let floating_op = mchub_server::updater::PendingContainerHookOp {
        id: "container-floating-test".into(),
        channel: UpdateChannel::Stable,
        from_version: "0.1.8".into(),
        target_tag: "v0.1.9".into(),
        target_version: "0.1.9".into(),
        target_host: direct_cfg.target_host().to_string(),
        kind: UpdateContainerHookKind::Watchtower,
        signature_status: UpdateSignatureStatus::Verified,
        signature_key_id: Some("9CFA27F557C005AA".into()),
        started_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        updated_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    };
    mchub_server::updater::write_pending_container_hook_op(&srv.state.db, Some(&floating_op), None)
        .expect("write floating pending");
    let floating_done = reconcile_container_hook_with_version(&srv.state.db, "0.1.11", Utc::now())
        .expect("reconciled floating upgrade");
    assert_eq!(floating_done.state, UpdateOperationState::Succeeded);
    assert_eq!(floating_done.to_version.as_deref(), Some("0.1.11"));
    assert!(read_pending_container_hook_op(&srv.state.db).is_none());
    assert_eq!(
        mchub_server::updater::read_container_previous_tag(&srv.state.db).as_deref(),
        Some("v0.1.8")
    );

    // 5. Managed mode strictly ignores container hook.
    let managed_srv = spawn_server(false, |cfg, _, _, _| {
        cfg.jellyfin_url = Some(mock.origin.clone());
        cfg.update_mode_override = Some(UpdateMode::Managed);
        cfg.update_api_base = mock.origin.clone();
        cfg.update_download_base = mock.origin.clone();
        cfg.update_allow_insecure_loopback = true;
        cfg.update_trusted_keys = vec![mock.pub_key.clone()];
        cfg.update_container_hook = Some(direct_cfg);
    })
    .await;
    let managed_cookie = seed_admin_cookie(&managed_srv.state);
    let managed_status: UpdateStatusResponse = client
        .get(managed_srv.url("/api/hub/admin/updates"))
        .header(header::COOKIE, &managed_cookie)
        .send()
        .await
        .expect("managed status")
        .json()
        .await
        .expect("parse managed");
    assert_eq!(managed_status.mode, UpdateMode::Managed);
    assert!(!managed_status.capabilities.can_apply);
    assert!(managed_status.container_hook.is_none());
    let managed_apply = client
        .post(managed_srv.url("/api/hub/admin/updates/apply"))
        .header(header::COOKIE, &managed_cookie)
        .header(header::ORIGIN, &managed_srv.origin)
        .json(&ApplyUpdateRequest {
            target_tag: "v9.0.0".into(),
            expected_current_version: cur.version,
            allow_schema_restore: false,
            acknowledge_data_loss_since: None,
            password: None,
        })
        .send()
        .await
        .expect("managed apply");
    assert_eq!(managed_apply.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn readiness_endpoint_requires_admin_and_returns_structured_checks() {
    let mock = spawn_mock_upstream().await;
    let hook_cfg = ContainerHookConfig::parse_and_validate(
        "http://watchtower:8080/v1/update",
        Some("watchtower-secret".into()),
        UpdateContainerHookKind::Watchtower,
    )
    .expect("valid hook");
    let srv = spawn_server(false, |cfg, _, _, _| {
        cfg.jellyfin_url = Some(mock.origin.clone());
        cfg.update_mode_override = Some(UpdateMode::Container);
        cfg.update_api_base = mock.origin.clone();
        cfg.update_download_base = mock.origin.clone();
        cfg.update_allow_insecure_loopback = true;
        cfg.update_trusted_keys = vec![mock.pub_key.clone()];
        cfg.update_container_hook = Some(hook_cfg);
    })
    .await;
    let client = reqwest::Client::new();

    // Unauthenticated -> 401.
    let unauth = client
        .get(srv.url("/api/hub/admin/updates/readiness"))
        .send()
        .await
        .expect("unauth readiness");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Non-admin member -> 403.
    let member_cookie = seed_member_cookie(&srv.state);
    let non_admin = client
        .get(srv.url("/api/hub/admin/updates/readiness"))
        .header(header::COOKIE, &member_cookie)
        .send()
        .await
        .expect("member readiness");
    assert_eq!(non_admin.status(), StatusCode::FORBIDDEN);

    // Admin -> 200 with structured checks and no secret leak.
    let admin_cookie = seed_admin_cookie(&srv.state);
    let resp = client
        .get(srv.url("/api/hub/admin/updates/readiness"))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("admin readiness");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body_text = resp.text().await.expect("body text");
    assert!(!body_text.contains("watchtower-secret"));
    assert!(!body_text.contains("/v1/update"));

    let readiness: UpdateReadinessResponse =
        serde_json::from_str(&body_text).expect("parse readiness");
    assert_eq!(readiness.mode, UpdateMode::Container);
    let ids: Vec<&str> = readiness.checks.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ids,
        vec!["disk_space", "deployment", "signing", "github_api"]
    );
    assert_eq!(readiness.checks[1].status, UpdateReadinessStatus::Pass);
    assert_eq!(readiness.checks[2].status, UpdateReadinessStatus::Pass);
    assert_eq!(readiness.checks[3].status, UpdateReadinessStatus::Pass);
}

/// Runs `mchub-server release <args>` for an install below `dir` that does not exist, so it
/// stops at the layout check: nothing is fetched, swapped or restarted. Returns what it printed.
#[cfg(unix)]
fn release_cli(dir: &std::path::Path, channel: &str, args: &[&str]) -> String {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_mchub-server"))
        .arg("release")
        .args(args)
        .env_clear()
        .env("MCHUB_UPDATE_CHANNEL", channel)
        .env("MCHUB_UPDATE_ROOT_DIR", dir.join("root"))
        .env("MCHUB_UPDATE_STATE_DIR", dir.join("state"))
        .env("MCHUB_DATA_DIR", dir.join("data"))
        .env("MCHUB_UPDATE_SERVICE_NAME", "mchub-test")
        .env("MCHUB_UPDATE_SERVICE_USER", "nobody")
        .output()
        .expect("run release cli");
    assert!(!out.status.success(), "there is no install to work on");
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

#[cfg(unix)]
#[test]
fn release_apply_uses_the_channel_setting_and_only_apply_needs_it_valid() {
    let started = |dir: &std::path::Path| -> Vec<(UpdateOperationAction, Option<UpdateChannel>)> {
        let Ok(receipts) = std::fs::read_dir(dir.join("state").join("receipts")) else {
            return Vec::new();
        };
        receipts
            .map(|entry| {
                let raw = std::fs::read(entry.expect("receipt entry").path()).expect("receipt");
                let op: UpdateOperationSummary = serde_json::from_slice(&raw).expect("summary");
                (op.action, op.channel)
            })
            .collect()
    };
    let error = "MCHUB_UPDATE_CHANNEL must be one of: stable, nightly (got 'nightyl')";

    let dir = tempfile::tempdir().expect("tempdir");
    release_cli(dir.path(), "nightly", &["apply"]);
    assert_eq!(
        started(dir.path()),
        [(UpdateOperationAction::Apply, Some(UpdateChannel::Nightly))]
    );

    let dir = tempfile::tempdir().expect("tempdir");
    let printed = release_cli(dir.path(), "nightyl", &["apply"]);
    assert!(printed.contains(error), "{printed}");
    assert!(started(dir.path()).is_empty(), "refused before it began");

    let printed = release_cli(dir.path(), "nightyl", &["doctor"]);
    assert!(
        printed.contains(&format!("[FAIL] update_channel: {error}")),
        "{printed}"
    );

    release_cli(dir.path(), "nightyl", &["rollback"]);
    assert_eq!(
        started(dir.path()),
        [(UpdateOperationAction::Rollback, None)],
        "a typo in the channel must not stop a rollback"
    );
}
