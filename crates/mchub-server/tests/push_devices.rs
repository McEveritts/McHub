use std::{net::SocketAddr, sync::Arc};

use mchub_models::{
    AccountExport, AccountExportEnvelope, LoginRequest, PushDevicesResponse,
    RevokePushDeviceResponse, SessionResponse, WebPushSubscriptionKeys, WebPushSubscriptionRequest,
};
use mchub_server::{build_router, config::Config, crypto::Crypto, state::AppState};
use tokio::net::TcpListener;

const TEST_P256DH: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const TEST_AUTH_SECRET: &str = "BTBZMqHH6r4Tts7J_aSIgg";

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

async fn spawn_test_server(customize: impl FnOnce(&mut Config)) -> TestServer {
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
    customize(&mut config);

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

async fn subscribe_push(
    client: &reqwest::Client,
    srv: &TestServer,
    cookie: &str,
    endpoint: &str,
    user_agent: &str,
) {
    let resp = client
        .post(srv.url("/api/hub/notifications/push/subscribe"))
        .header(reqwest::header::COOKIE, cookie)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .header(reqwest::header::USER_AGENT, user_agent)
        .json(&WebPushSubscriptionRequest {
            endpoint: endpoint.to_string(),
            keys: WebPushSubscriptionKeys {
                p256dh: TEST_P256DH.to_string(),
                auth: TEST_AUTH_SECRET.to_string(),
            },
        })
        .send()
        .await
        .expect("subscribe push");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
}

#[tokio::test]
async fn push_devices_rejects_unauthenticated_requests() {
    let srv = spawn_test_server(|cfg| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let client = raw_http_client();

    let list_resp = client
        .get(srv.url("/api/hub/push-devices"))
        .send()
        .await
        .expect("unauthenticated GET");
    assert_eq!(list_resp.status(), reqwest::StatusCode::UNAUTHORIZED);

    let del_resp = client
        .delete(srv.url("/api/hub/push-devices/nonexistent-id"))
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("unauthenticated DELETE");
    assert_eq!(del_resp.status(), reqwest::StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn push_devices_reports_disabled_when_server_push_unconfigured() {
    let srv = spawn_test_server(|cfg| {
        cfg.web_push_enabled = false;
    })
    .await;
    let client = raw_http_client();
    let (cookie_alex, _) = login(&client, &srv, "alex", "demo").await;

    let resp = client
        .get(srv.url("/api/hub/push-devices"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("GET push devices when disabled");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let body: PushDevicesResponse = resp.json().await.expect("parse PushDevicesResponse");
    assert!(!body.enabled);
    assert!(body.devices.is_empty());
}

#[tokio::test]
async fn push_devices_list_has_zero_secret_leakage_and_marks_current_device() {
    let srv = spawn_test_server(|cfg| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let client = raw_http_client();

    let (cookie_alex, _) = login(&client, &srv, "alex", "demo").await;
    let (cookie_sam, _) = login(&client, &srv, "sam", "demo").await;

    let alex_ep_iphone = "http://127.0.0.1:19991/push/alex-iphone-secret-token-991";
    let alex_ep_linux = "http://127.0.0.1:19991/push/alex-linux-secret-token-992";
    let sam_ep = "http://127.0.0.1:19991/push/sam-private-endpoint-993";

    let alex_ua_iphone = "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1 SecretUA_Alex1";
    let alex_ua_linux =
        "Mozilla/5.0 (X11; Linux x86_64; rv:132.0) Gecko/20100101 Firefox/132.0 SecretUA_Alex2";
    let sam_ua = "Mozilla/5.0 (Linux; Android 15; Pixel 9) AppleWebKit/537.36 Chrome/131.0.0.0 Mobile Safari/537.36 SecretUA_Sam";

    subscribe_push(&client, &srv, &cookie_alex, alex_ep_iphone, alex_ua_iphone).await;
    subscribe_push(&client, &srv, &cookie_alex, alex_ep_linux, alex_ua_linux).await;
    subscribe_push(&client, &srv, &cookie_sam, sam_ep, sam_ua).await;

    let hash_iphone = Crypto::hash_token(alex_ep_iphone);
    let hash_linux = Crypto::hash_token(alex_ep_linux);
    let hash_sam = Crypto::hash_token(sam_ep);

    // Default GET without current-device header: zero secret leakage, is_current all false.
    let resp = client
        .get(srv.url("/api/hub/push-devices"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("GET push devices");
    assert_eq!(resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let raw_text = resp.text().await.expect("read body text");
    for forbidden in [
        "endpoint_enc",
        "p256dh_enc",
        "auth_enc",
        "endpoint_hash",
        "user_agent",
        alex_ep_iphone,
        alex_ep_linux,
        sam_ep,
        &hash_iphone,
        &hash_linux,
        &hash_sam,
        TEST_P256DH,
        TEST_AUTH_SECRET,
        "SecretUA_Alex1",
        "SecretUA_Alex2",
        "SecretUA_Sam",
        "Chrome on Android",
    ] {
        assert!(
            !raw_text.contains(forbidden),
            "push-devices response must never leak `{forbidden}`"
        );
    }

    let parsed: PushDevicesResponse =
        serde_json::from_str(&raw_text).expect("parse PushDevicesResponse");
    assert!(parsed.enabled);
    assert_eq!(parsed.devices.len(), 2);
    assert!(parsed.devices.iter().all(|d| !d.is_current));
    assert!(parsed.devices.iter().all(|d| !d.id.is_empty()));
    assert!(parsed.devices.iter().all(|d| !d.created_at.is_empty()));
    assert!(parsed.devices.iter().all(|d| d.last_used_at.is_some()));

    let labels: Vec<&str> = parsed
        .devices
        .iter()
        .map(|d| d.device_label.as_str())
        .collect();
    assert!(labels.contains(&"Safari on iPhone"));
    assert!(labels.contains(&"Firefox on Linux"));

    // Passing matching SHA-256 hash header marks that exact device `is_current: true` and sorts it first.
    let current_resp: PushDevicesResponse = client
        .get(srv.url("/api/hub/push-devices"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header("X-McHub-Push-Endpoint-Hash", &hash_iphone)
        .send()
        .await
        .expect("GET push devices with current hash")
        .json()
        .await
        .expect("parse PushDevicesResponse");
    assert_eq!(current_resp.devices.len(), 2);
    assert!(current_resp.devices[0].is_current);
    assert_eq!(current_resp.devices[0].device_label, "Safari on iPhone");
    assert!(!current_resp.devices[1].is_current);

    // Passing another user's endpoint hash never marks anything current or reveals Sam's device.
    let cross_hash_resp: PushDevicesResponse = client
        .get(srv.url("/api/hub/push-devices"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header("X-McHub-Push-Endpoint-Hash", &hash_sam)
        .send()
        .await
        .expect("GET push devices with sam hash")
        .json()
        .await
        .expect("parse PushDevicesResponse");
    assert_eq!(cross_hash_resp.devices.len(), 2);
    assert!(cross_hash_resp.devices.iter().all(|d| !d.is_current));
}

#[tokio::test]
async fn push_devices_delete_enforces_csrf_ownership_and_updates_remaining_count() {
    let srv = spawn_test_server(|cfg| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let client = raw_http_client();

    let (cookie_alex, sess_alex) = login(&client, &srv, "alex", "demo").await;
    let (cookie_sam, sess_sam) = login(&client, &srv, "sam", "demo").await;

    subscribe_push(
        &client,
        &srv,
        &cookie_alex,
        "http://127.0.0.1:19992/push/alex-1",
        "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) Chrome/131.0.0.0 Safari/537.36",
    )
    .await;
    subscribe_push(
        &client,
        &srv,
        &cookie_alex,
        "http://127.0.0.1:19992/push/alex-2",
        "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Safari/604.1",
    )
    .await;
    subscribe_push(
        &client,
        &srv,
        &cookie_sam,
        "http://127.0.0.1:19992/push/sam-1",
        "Mozilla/5.0 (Windows NT 10.0; Win64; x64) Edg/131.0.0.0",
    )
    .await;

    let alex_devices: PushDevicesResponse = client
        .get(srv.url("/api/hub/push-devices"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("list alex devices")
        .json()
        .await
        .expect("parse alex devices");
    assert_eq!(alex_devices.devices.len(), 2);

    let sam_devices: PushDevicesResponse = client
        .get(srv.url("/api/hub/push-devices"))
        .header(reqwest::header::COOKIE, &cookie_sam)
        .send()
        .await
        .expect("list sam devices")
        .json()
        .await
        .expect("parse sam devices");
    assert_eq!(sam_devices.devices.len(), 1);

    let target_alex_id = alex_devices.devices[0].id.clone();
    let sam_device_id = sam_devices.devices[0].id.clone();

    // 1. CSRF enforcement: missing Origin -> 403.
    let no_origin = client
        .delete(srv.url(&format!("/api/hub/push-devices/{target_alex_id}")))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("delete without origin");
    assert_eq!(no_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // 2. CSRF enforcement: cross-site Origin -> 403.
    let evil_origin = client
        .delete(srv.url(&format!("/api/hub/push-devices/{target_alex_id}")))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, "https://evil.example.com")
        .send()
        .await
        .expect("delete with evil origin");
    assert_eq!(evil_origin.status(), reqwest::StatusCode::FORBIDDEN);

    // 3. Cross-user delete attempt -> 404 NotFound, Sam's subscription remains untouched.
    let cross_user = client
        .delete(srv.url(&format!("/api/hub/push-devices/{sam_device_id}")))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("cross-user delete");
    assert_eq!(cross_user.status(), reqwest::StatusCode::NOT_FOUND);
    assert_eq!(
        srv.state
            .db
            .count_web_push_subscriptions(&sess_sam.user.id)
            .expect("count sam subs"),
        1
    );

    // 4. Delete unknown ID -> 404 NotFound.
    let missing = client
        .delete(srv.url("/api/hub/push-devices/00000000-0000-0000-0000-000000000000"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("delete missing id");
    assert_eq!(missing.status(), reqwest::StatusCode::NOT_FOUND);

    // 5. Delete own device -> 200 OK with Cache-Control: no-store and accurate remaining_count.
    let del_ok = client
        .delete(srv.url(&format!("/api/hub/push-devices/{target_alex_id}")))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("delete own device");
    assert_eq!(del_ok.status(), reqwest::StatusCode::OK);
    assert_eq!(
        del_ok
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let del_body: RevokePushDeviceResponse =
        del_ok.json().await.expect("parse RevokePushDeviceResponse");
    assert!(del_body.ok);
    assert_eq!(del_body.revoked_id, target_alex_id);
    assert_eq!(del_body.remaining_count, 1);

    // Re-deleting the same device now returns 404.
    let del_again = client
        .delete(srv.url(&format!("/api/hub/push-devices/{target_alex_id}")))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("delete already removed device");
    assert_eq!(del_again.status(), reqwest::StatusCode::NOT_FOUND);

    // Subsequent GET reflects the remaining device only.
    let after_list: PushDevicesResponse = client
        .get(srv.url("/api/hub/push-devices"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("list after delete")
        .json()
        .await
        .expect("parse list after delete");
    assert_eq!(after_list.devices.len(), 1);
    assert_ne!(after_list.devices[0].id, target_alex_id);
    assert_eq!(
        srv.state
            .db
            .count_web_push_subscriptions(&sess_alex.user.id)
            .expect("count alex subs"),
        1
    );
}

#[tokio::test]
async fn push_devices_delete_is_rate_limited_per_user() {
    let srv = spawn_test_server(|cfg| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let client = raw_http_client();

    let (cookie_alex, _) = login(&client, &srv, "alex", "demo").await;
    let (cookie_sam, _) = login(&client, &srv, "sam", "demo").await;

    // push_sub_limiter allows 20 requests per 60s window per user.
    for i in 0..20 {
        let resp = client
            .delete(srv.url(&format!("/api/hub/push-devices/missing-{i}")))
            .header(reqwest::header::COOKIE, &cookie_alex)
            .header(reqwest::header::ORIGIN, &srv.origin)
            .send()
            .await
            .expect("delete attempt");
        assert_eq!(
            resp.status(),
            reqwest::StatusCode::NOT_FOUND,
            "attempt #{i} should reach lookup before rate limit"
        );
    }

    let limited = client
        .delete(srv.url("/api/hub/push-devices/missing-21"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("21st delete attempt");
    assert_eq!(limited.status(), reqwest::StatusCode::TOO_MANY_REQUESTS);

    // Rate limit is scoped per user: Sam is unaffected.
    let sam_resp = client
        .delete(srv.url("/api/hub/push-devices/missing-sam"))
        .header(reqwest::header::COOKIE, &cookie_sam)
        .header(reqwest::header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("sam delete attempt");
    assert_eq!(sam_resp.status(), reqwest::StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn account_export_includes_sanitized_web_push_devices_without_secrets() {
    let srv = spawn_test_server(|cfg| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let client = raw_http_client();

    let (cookie_alex, sess_alex) = login(&client, &srv, "alex", "demo").await;
    let (cookie_sam, _) = login(&client, &srv, "sam", "demo").await;

    // 1. Before registering any push devices, export omits `web_push_devices` and parses cleanly.
    let empty_export_raw = client
        .get(srv.url("/api/hub/account/export"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("export without push devices")
        .text()
        .await
        .expect("read empty export text");
    assert!(!empty_export_raw.contains("web_push_devices"));
    let empty_envelope: AccountExportEnvelope =
        serde_json::from_str(&empty_export_raw).expect("parse empty AccountExportEnvelope");
    assert!(empty_envelope.web_push_devices.is_empty());

    // 2. Register push devices for both Alex and Sam.
    let alex_ep = "http://127.0.0.1:19993/push/alex-export-secret-endpoint";
    let sam_ep = "http://127.0.0.1:19993/push/sam-export-secret-endpoint";
    let alex_ua = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36 ExportSecretUA_Alex";
    let sam_ua =
        "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) Safari/604.1 ExportSecretUA_Sam";

    subscribe_push(&client, &srv, &cookie_alex, alex_ep, alex_ua).await;
    subscribe_push(&client, &srv, &cookie_sam, sam_ep, sam_ua).await;

    let alex_hash = Crypto::hash_token(alex_ep);
    let sam_hash = Crypto::hash_token(sam_ep);

    // Download Alex's export again and verify sanitized web_push_devices parity.
    let export_resp = client
        .get(srv.url("/api/hub/account/export"))
        .header(reqwest::header::COOKIE, &cookie_alex)
        .send()
        .await
        .expect("export with push devices");
    assert_eq!(export_resp.status(), reqwest::StatusCode::OK);
    assert_eq!(
        export_resp
            .headers()
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let raw_text = export_resp.text().await.expect("read export body");
    for forbidden in [
        "endpoint_enc",
        "p256dh_enc",
        "auth_enc",
        "endpoint_hash",
        alex_ep,
        sam_ep,
        &alex_hash,
        &sam_hash,
        TEST_P256DH,
        TEST_AUTH_SECRET,
        "ExportSecretUA_Alex",
        "ExportSecretUA_Sam",
        "Safari on iPhone",
    ] {
        assert!(
            !raw_text.contains(forbidden),
            "account export must never contain `{forbidden}`"
        );
    }

    // Legacy AccountExport parser remains 100% compatible.
    let legacy: AccountExport =
        serde_json::from_str(&raw_text).expect("legacy AccountExport parses enriched export");
    assert_eq!(legacy.profile.id, sess_alex.user.id);

    // AccountExportEnvelope exposes top-level sanitized `web_push_devices`.
    let envelope: AccountExportEnvelope =
        serde_json::from_str(&raw_text).expect("parse AccountExportEnvelope");
    assert_eq!(envelope.base.profile.id, sess_alex.user.id);
    assert_eq!(envelope.web_push_devices.len(), 1);
    assert_eq!(envelope.web_push_devices[0].device_label, "Chrome on macOS");
    assert!(!envelope.web_push_devices[0].id.is_empty());
    assert!(!envelope.web_push_devices[0].created_at.is_empty());
    assert!(envelope.web_push_devices[0].last_used_at.is_some());
    assert!(!envelope.web_push_devices[0].is_current);
}
