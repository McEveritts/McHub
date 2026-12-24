use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Key, Nonce};
use axum::body::Bytes;
use axum::extract::Path as AxumPath;
use axum::http::{HeaderMap, StatusCode};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use mchub_models::{
    LoginRequest, SessionResponse, UpdateNotificationPrefsRequest, WebPushTestResponse,
};
use mchub_server::{
    build_router,
    config::Config,
    state::AppState,
    webpush::{MAX_CONCURRENT_DISPATCHES, TEST_PUSH_RATE_LIMIT_MAX},
};
use p256::{PublicKey, SecretKey};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

// RFC 8291 Appendix A recipient keypair and auth secret so tests can decrypt delivered payloads.
const UA_PRIVATE_B64: &str = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
const UA_PUBLIC_B64: &str =
    "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
const UA_AUTH_B64: &str = "BTBZMqHH6r4Tts7J_aSIgg";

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

async fn spawn_test_server(customize: impl FnOnce(&mut Config, &std::path::Path)) -> TestServer {
    let temp = tempfile::tempdir().expect("create tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&dist_dir).expect("create dist dir");
    std::fs::write(dist_dir.join("index.html"), "<!doctype html><html></html>")
        .expect("write index.html");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral listener");
    let addr = listener.local_addr().expect("local addr");

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_origin = Some(format!("http://{addr}"));
    customize(&mut config, temp.path());

    let state = AppState::new(config).expect("init app state");
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    TestServer {
        origin: format!("http://{addr}"),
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

async fn login_user(
    client: &reqwest::Client,
    srv: &TestServer,
    username: &str,
    password: &str,
) -> (String, SessionResponse) {
    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header("Origin", &srv.origin)
        .json(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        })
        .send()
        .await
        .expect("login request");
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = resp
        .headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(';').next())
        .expect("session cookie")
        .to_string();
    let session: SessionResponse = resp.json().await.expect("parse session");
    (cookie, session)
}

async fn subscribe_push(client: &reqwest::Client, srv: &TestServer, cookie: &str, endpoint: &str) {
    let resp = client
        .post(srv.url("/api/hub/notifications/push/subscribe"))
        .header("Cookie", cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "endpoint": endpoint,
            "keys": {
                "p256dh": UA_PUBLIC_B64,
                "auth": UA_AUTH_B64,
            }
        }))
        .send()
        .await
        .expect("subscribe push");
    assert_eq!(resp.status(), StatusCode::OK);
}

fn test_hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = Sha256::digest(key);
        key_block[..32].copy_from_slice(&hashed);
    } else {
        key_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= key_block[i];
        opad[i] ^= key_block[i];
    }
    let mut inner = Sha256::new();
    inner.update(ipad);
    inner.update(data);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(opad);
    outer.update(inner_hash);
    outer.finalize().into()
}

fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
    let effective_salt = if salt.is_empty() {
        &[0u8; 32][..]
    } else {
        salt
    };
    test_hmac_sha256(effective_salt, ikm)
}

fn hkdf_expand<const N: usize>(prk: &[u8; 32], info: &[u8]) -> [u8; N] {
    let mut input = Vec::with_capacity(info.len() + 1);
    input.extend_from_slice(info);
    input.push(0x01);
    let block = test_hmac_sha256(prk, &input);
    let mut out = [0u8; N];
    out.copy_from_slice(&block[..N]);
    out
}

fn decrypt_rfc8291_payload(record: &[u8]) -> serde_json::Value {
    assert!(record.len() > 86, "encrypted record too short");
    let salt = &record[..16];
    let idlen = record[20] as usize;
    assert_eq!(idlen, 65, "expected uncompressed P-256 sender public key");
    let sender_pub_bytes = &record[21..86];
    let ciphertext = &record[86..];

    let ua_secret =
        SecretKey::from_slice(&URL_SAFE_NO_PAD.decode(UA_PRIVATE_B64).unwrap()).expect("ua secret");
    let ua_pub = URL_SAFE_NO_PAD.decode(UA_PUBLIC_B64).unwrap();
    let auth = URL_SAFE_NO_PAD.decode(UA_AUTH_B64).unwrap();
    let sender_pub = PublicKey::from_sec1_bytes(sender_pub_bytes).expect("sender pub");

    let shared = p256::ecdh::diffie_hellman(ua_secret.to_nonzero_scalar(), sender_pub.as_affine());
    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\0");
    key_info.extend_from_slice(&ua_pub);
    key_info.extend_from_slice(sender_pub_bytes);

    let prk_key = hkdf_extract(&auth, shared.raw_secret_bytes().as_slice());
    let ikm = hkdf_expand::<32>(&prk_key, &key_info);
    let prk = hkdf_extract(salt, &ikm);
    let cek = hkdf_expand::<16>(&prk, b"Content-Encoding: aes128gcm\0");
    let nonce = hkdf_expand::<12>(&prk, b"Content-Encoding: nonce\0");

    let cipher = Aes128Gcm::new(&Key::<Aes128Gcm>::from(cek));
    let mut plaintext = cipher
        .decrypt(&Nonce::from(nonce), ciphertext)
        .expect("decrypt aes128gcm payload");
    assert_eq!(
        plaintext.pop(),
        Some(0x02),
        "expected RFC 8291 0x02 delimiter"
    );
    serde_json::from_slice(&plaintext).expect("valid decrypted push json")
}

#[derive(Clone, Debug)]
struct CapturedPush {
    target: String,
    content_encoding: String,
    authorization: String,
    payload: serde_json::Value,
}

#[tokio::test]
async fn announcement_push_is_non_blocking_delivers_to_all_active_users_and_prunes_stale() {
    let captured: Arc<Mutex<Vec<CapturedPush>>> = Arc::new(Mutex::new(Vec::new()));
    let banned_hits = Arc::new(AtomicUsize::new(0));
    let captured_cl = Arc::clone(&captured);
    let banned_hits_cl = Arc::clone(&banned_hits);
    // Holds the push provider's answers until the semaphore is closed.
    let push_gate = Arc::new(tokio::sync::Semaphore::new(0));
    let push_gate_cl = Arc::clone(&push_gate);

    let push_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind push stub");
    let push_addr = push_listener.local_addr().expect("push stub addr");
    let push_router = axum::Router::new().route(
        "/push/{target}",
        axum::routing::post(
            move |AxumPath(target): AxumPath<String>, headers: HeaderMap, body: Bytes| {
                let captured = Arc::clone(&captured_cl);
                let banned_hits = Arc::clone(&banned_hits_cl);
                let push_gate = Arc::clone(&push_gate_cl);
                async move {
                    if target == "banned-user" {
                        banned_hits.fetch_add(1, Ordering::SeqCst);
                        return StatusCode::CREATED;
                    }
                    if target == "alex-stale" {
                        return StatusCode::GONE;
                    }
                    if target == "sam-404" {
                        return StatusCode::NOT_FOUND;
                    }
                    // Answer only after the announcement was created, to prove creation does not wait.
                    let _ = push_gate.acquire().await;
                    let enc = headers
                        .get("content-encoding")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    let payload = decrypt_rfc8291_payload(&body);
                    captured.lock().await.push(CapturedPush {
                        target,
                        content_encoding: enc,
                        authorization: auth,
                        payload,
                    });
                    StatusCode::CREATED
                }
            },
        ),
    );
    tokio::spawn(async move {
        let _ = axum::serve(push_listener, push_router).await;
    });

    let srv = spawn_test_server(|cfg, _| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let client = http_client();

    let (admin_cookie, admin_sess) = login_user(&client, &srv, "admin", "admin").await;
    let (alex_cookie, alex_sess) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, sam_sess) = login_user(&client, &srv, "sam", "demo").await;

    // Insert a 4th user with an active subscription, then ban them so announcement dispatch skips them.
    let banned_user_id = "user-banned-test";
    srv.state
        .db
        .upsert_user(banned_user_id, "bannedmember", "Banned Member", false, None)
        .expect("upsert banned user");
    let banned_ep = format!("http://{push_addr}/push/banned-user");
    let banned_ep_hash = mchub_server::crypto::Crypto::hash_token(&banned_ep);
    let banned_ep_enc = srv.state.crypto.encrypt_str(&banned_ep).expect("enc ep");
    let banned_p256_enc = srv
        .state
        .crypto
        .encrypt_str(UA_PUBLIC_B64)
        .expect("enc p256");
    let banned_auth_enc = srv.state.crypto.encrypt_str(UA_AUTH_B64).expect("enc auth");
    srv.state
        .db
        .upsert_web_push_subscription(
            banned_user_id,
            &banned_ep_hash,
            &banned_ep_enc,
            &banned_p256_enc,
            &banned_auth_enc,
            None,
        )
        .expect("upsert banned sub");

    // Alex disables ALL optional notification preferences; household announcements must still deliver.
    let prefs_resp = client
        .put(srv.url("/api/hub/notifications/prefs"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&UpdateNotificationPrefsRequest {
            mention: Some(false),
            thread_reply: Some(false),
            issue_status: Some(false),
            issue_comment: Some(false),
            seerr_available: Some(false),
        })
        .send()
        .await
        .expect("update prefs");
    assert_eq!(prefs_resp.status(), StatusCode::OK);

    // Subscribe devices for all 4 users.
    subscribe_push(
        &client,
        &srv,
        &admin_cookie,
        &format!("http://{push_addr}/push/admin-ok"),
    )
    .await;
    subscribe_push(
        &client,
        &srv,
        &alex_cookie,
        &format!("http://{push_addr}/push/alex-ok"),
    )
    .await;
    subscribe_push(
        &client,
        &srv,
        &alex_cookie,
        &format!("http://{push_addr}/push/alex-stale"),
    )
    .await;
    subscribe_push(
        &client,
        &srv,
        &sam_cookie,
        &format!("http://{push_addr}/push/sam-404"),
    )
    .await;

    // Ban `bannedmember` so their subscription is excluded from announcement delivery.
    srv.state
        .db
        .upsert_user_ban(banned_user_id, "Test suspension", None, &admin_sess.user.id)
        .expect("ban user");

    let long_body = format!(
        "Line 1\r\nLine 2\t{}",
        "Storage array upgrade starting soon. ".repeat(12)
    );
    // Below the server's own 5 s push limit, which would end the wait for the provider by itself.
    let create_resp = tokio::time::timeout(
        Duration::from_secs(4),
        client
            .post(srv.url("/api/hub/announcements"))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .json(&serde_json::json!({
                "title": "Server\nUpgrade\tTonight",
                "body": long_body,
                "tone": "warn",
                "expires_in_hours": 12
            }))
            .send(),
    )
    .await
    .expect("announcement creation stalled waiting for push delivery")
    .expect("create announcement");
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    push_gate.close();
    let created: serde_json::Value = create_resp.json().await.expect("created json");
    let created_id = created["id"].as_str().expect("announcement id").to_string();

    // Wait for background deliveries and stale pruning to complete.
    for _ in 0..60 {
        let delivered = captured.lock().await.len();
        let alex_subs = srv
            .state
            .db
            .count_web_push_subscriptions(&alex_sess.user.id)
            .expect("alex count");
        let sam_subs = srv
            .state
            .db
            .count_web_push_subscriptions(&sam_sess.user.id)
            .expect("sam count");
        if delivered == 2 && alex_subs == 1 && sam_subs == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let delivered = captured.lock().await.clone();
    assert_eq!(
        delivered.len(),
        2,
        "expected admin-ok and alex-ok deliveries"
    );
    let targets: Vec<&str> = delivered.iter().map(|d| d.target.as_str()).collect();
    assert!(targets.contains(&"admin-ok"));
    assert!(targets.contains(&"alex-ok"));
    assert_eq!(
        banned_hits.load(Ordering::SeqCst),
        0,
        "banned user must not receive announcement Web Push"
    );

    let expected_pub_key = srv
        .state
        .web_push
        .as_ref()
        .expect("web push enabled")
        .public_key()
        .to_string();
    let expected_tag = format!("announcement:{created_id}");
    for item in &delivered {
        assert_eq!(item.content_encoding, "aes128gcm");
        assert!(item.authorization.starts_with("vapid t="));
        assert!(item
            .authorization
            .contains(&format!(", k={expected_pub_key}")));
        assert_eq!(
            item.payload["title"].as_str(),
            Some("Announcement: Server Upgrade Tonight")
        );
        let body = item.payload["body"].as_str().expect("body str");
        assert!(body.chars().count() <= 240);
        assert!(body.ends_with('…'));
        assert!(!body.chars().any(char::is_control));
        assert_eq!(item.payload["url"].as_str(), Some("/"));
        assert_eq!(item.payload["tag"].as_str(), Some(expected_tag.as_str()));

        let serialized = item.payload.to_string();
        assert!(!serialized.contains(&admin_sess.user.id));
        assert!(!serialized.contains("demo.example.com"));
        assert!(!serialized.contains(&push_addr.to_string()));
    }

    assert_eq!(
        srv.state
            .db
            .count_web_push_subscriptions(&admin_sess.user.id)
            .expect("admin subs"),
        1
    );
    assert_eq!(
        srv.state
            .db
            .count_web_push_subscriptions(&alex_sess.user.id)
            .expect("alex subs"),
        1
    );
    assert_eq!(
        srv.state
            .db
            .count_web_push_subscriptions(&sam_sess.user.id)
            .expect("sam subs"),
        0
    );
}

#[tokio::test]
async fn announcement_push_respects_bounded_concurrency() {
    let in_flight = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let total = Arc::new(AtomicUsize::new(0));

    let in_flight_cl = Arc::clone(&in_flight);
    let peak_cl = Arc::clone(&peak);
    let total_cl = Arc::clone(&total);

    let push_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind push stub");
    let push_addr = push_listener.local_addr().expect("push stub addr");
    let push_router = axum::Router::new().route(
        "/push/{id}",
        axum::routing::post(move || {
            let in_flight = Arc::clone(&in_flight_cl);
            let peak = Arc::clone(&peak_cl);
            let total = Arc::clone(&total_cl);
            async move {
                let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(cur, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(60)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                total.fetch_add(1, Ordering::SeqCst);
                StatusCode::CREATED
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(push_listener, push_router).await;
    });

    let srv = spawn_test_server(|cfg, _| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let client = http_client();
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;

    for i in 0..7 {
        subscribe_push(
            &client,
            &srv,
            &admin_cookie,
            &format!("http://{push_addr}/push/admin-{i}"),
        )
        .await;
        subscribe_push(
            &client,
            &srv,
            &alex_cookie,
            &format!("http://{push_addr}/push/alex-{i}"),
        )
        .await;
    }

    let resp = client
        .post(srv.url("/api/hub/announcements"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .json(&serde_json::json!({
            "title": "Concurrency check",
            "body": "Testing bounded fan-out"
        }))
        .send()
        .await
        .expect("create announcement");
    assert_eq!(resp.status(), StatusCode::CREATED);

    for _ in 0..80 {
        if total.load(Ordering::SeqCst) == 14 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    assert_eq!(total.load(Ordering::SeqCst), 14);
    let observed_peak = peak.load(Ordering::SeqCst);
    assert!(
        (2..=MAX_CONCURRENT_DISPATCHES).contains(&observed_peak),
        "expected concurrent dispatch peak in 2..={MAX_CONCURRENT_DISPATCHES}, got {observed_peak}"
    );
}

#[tokio::test]
async fn test_push_endpoint_enforces_auth_csrf_disabled_and_no_subscriptions() {
    let client = http_client();

    // 1. Server with Web Push disabled.
    let disabled = spawn_test_server(|_, _| {}).await;
    let (disabled_cookie, _) = login_user(&client, &disabled, "admin", "admin").await;

    // Unauthenticated -> 401.
    let unauth = client
        .post(disabled.url("/api/hub/notifications/push/test"))
        .header("Origin", &disabled.origin)
        .send()
        .await
        .expect("unauth test push");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Missing Origin -> 403 CSRF.
    let missing_origin = client
        .post(disabled.url("/api/hub/notifications/push/test"))
        .header("Cookie", &disabled_cookie)
        .send()
        .await
        .expect("missing origin");
    assert_eq!(missing_origin.status(), StatusCode::FORBIDDEN);

    // Cross-origin -> 403 CSRF.
    let cross_origin = client
        .post(disabled.url("/api/hub/notifications/push/test"))
        .header("Cookie", &disabled_cookie)
        .header("Origin", "https://evil.example")
        .send()
        .await
        .expect("cross origin");
    assert_eq!(cross_origin.status(), StatusCode::FORBIDDEN);

    // Web Push disabled -> 503 with no-store.
    let disabled_resp = client
        .post(disabled.url("/api/hub/notifications/push/test"))
        .header("Cookie", &disabled_cookie)
        .header("Origin", &disabled.origin)
        .send()
        .await
        .expect("disabled test push");
    assert_eq!(disabled_resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        disabled_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    // 2. Server with Web Push enabled, user has zero subscriptions -> clean 200 status.
    let enabled = spawn_test_server(|cfg, _| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let (cookie, _) = login_user(&client, &enabled, "admin", "admin").await;

    let empty_resp = client
        .post(enabled.url("/api/hub/notifications/push/test"))
        .header("Cookie", &cookie)
        .header("Origin", &enabled.origin)
        .send()
        .await
        .expect("no-sub test push");
    assert_eq!(empty_resp.status(), StatusCode::OK);
    assert_eq!(
        empty_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let parsed: WebPushTestResponse = empty_resp.json().await.expect("parse WebPushTestResponse");
    assert!(!parsed.ok);
    assert_eq!(parsed.attempted, 0);
    assert_eq!(parsed.sent, 0);
    assert_eq!(parsed.failed, 0);
    assert_eq!(parsed.removed_stale, 0);
    assert_eq!(parsed.remaining_subscriptions, 0);
    assert!(parsed
        .message
        .as_deref()
        .unwrap_or("")
        .contains("No active push subscriptions"));
}

#[tokio::test]
async fn test_push_endpoint_reports_outcomes_prunes_stale_and_leaks_no_secrets() {
    let captured_payload: Arc<Mutex<Option<serde_json::Value>>> = Arc::new(Mutex::new(None));
    let captured_cl = Arc::clone(&captured_payload);

    let push_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind push stub");
    let push_addr = push_listener.local_addr().expect("push stub addr");
    let push_router = axum::Router::new().route(
        "/push/{kind}",
        axum::routing::post(move |AxumPath(kind): AxumPath<String>, body: Bytes| {
            let captured = Arc::clone(&captured_cl);
            async move {
                match kind.as_str() {
                    "ok-secret-token-xyz" => {
                        *captured.lock().await = Some(decrypt_rfc8291_payload(&body));
                        StatusCode::CREATED
                    }
                    "gone-secret-token-123" => StatusCode::GONE,
                    _ => StatusCode::INTERNAL_SERVER_ERROR,
                }
            }
        }),
    );
    tokio::spawn(async move {
        let _ = axum::serve(push_listener, push_router).await;
    });

    let vapid_private_b64 = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
    let vapid_public_b64 =
        "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";

    let metrics_token = "webpush-metrics-test-bearer-token-32-chars";
    let srv = spawn_test_server(|cfg, _| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
        cfg.web_push_vapid_public_key = Some(vapid_public_b64.to_string());
        cfg.web_push_vapid_private_key = Some(vapid_private_b64.to_string());
        cfg.metrics_enabled = true;
        cfg.metrics_token = Some(metrics_token.to_string());
    })
    .await;
    let client = http_client();
    let (cookie, sess) = login_user(&client, &srv, "admin", "admin").await;

    let ep_ok = format!("http://{push_addr}/push/ok-secret-token-xyz");
    let ep_gone = format!("http://{push_addr}/push/gone-secret-token-123");
    let ep_err = format!("http://{push_addr}/push/err-secret-token-999");

    subscribe_push(&client, &srv, &cookie, &ep_ok).await;
    subscribe_push(&client, &srv, &cookie, &ep_gone).await;
    subscribe_push(&client, &srv, &cookie, &ep_err).await;

    let resp = client
        .post(srv.url("/api/hub/notifications/push/test"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("test push");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let raw_body = resp.text().await.expect("raw body");
    for secret in [
        vapid_private_b64,
        UA_PUBLIC_B64,
        UA_AUTH_B64,
        "ok-secret-token-xyz",
        "gone-secret-token-123",
        "err-secret-token-999",
        &push_addr.to_string(),
    ] {
        assert!(
            !raw_body.contains(secret),
            "test push response must not leak `{secret}`: {raw_body}"
        );
    }

    let parsed: WebPushTestResponse =
        serde_json::from_str(&raw_body).expect("parse WebPushTestResponse");
    assert!(parsed.ok);
    assert_eq!(parsed.attempted, 3);
    assert_eq!(parsed.sent, 1);
    assert_eq!(parsed.failed, 1);
    assert_eq!(parsed.removed_stale, 1);
    assert_eq!(parsed.skipped, 0);
    assert_eq!(parsed.remaining_subscriptions, 2);

    assert_eq!(
        srv.state
            .db
            .count_web_push_subscriptions(&sess.user.id)
            .expect("remaining subs"),
        2
    );

    let payload = captured_payload
        .lock()
        .await
        .clone()
        .expect("expected decrypted test push payload");
    assert_eq!(payload["title"].as_str(), Some("McHub test notification"));
    assert_eq!(payload["url"].as_str(), Some("/"));
    assert_eq!(payload["tag"].as_str(), Some("mchub-push-test"));
    assert!(!payload.to_string().contains(vapid_private_b64));
    assert!(!payload.to_string().contains(&sess.user.id));

    // Verify Prometheus `/metrics` records non-zero Web Push delivery outcome counters.
    let metrics_resp = client
        .get(srv.url("/metrics"))
        .header("Authorization", format!("Bearer {metrics_token}"))
        .send()
        .await
        .expect("scrape metrics");
    assert_eq!(metrics_resp.status(), StatusCode::OK);
    let metrics_body = metrics_resp.text().await.expect("metrics body");
    for expected_line in [
        "mchub_webpush_deliveries_total{outcome=\"sent\"} 1",
        "mchub_webpush_deliveries_total{outcome=\"gone\"} 1",
        "mchub_webpush_deliveries_total{outcome=\"failed\"} 1",
        "mchub_webpush_deliveries_total{outcome=\"skipped\"} 0",
    ] {
        assert!(
            metrics_body.lines().any(|line| line == expected_line),
            "expected `{expected_line}` in /metrics output:\n{metrics_body}"
        );
    }
    for secret in [
        vapid_private_b64,
        UA_PUBLIC_B64,
        UA_AUTH_B64,
        "ok-secret-token-xyz",
        "gone-secret-token-123",
        "err-secret-token-999",
    ] {
        assert!(
            !metrics_body.contains(secret),
            "/metrics must not leak `{secret}`"
        );
    }
}

#[tokio::test]
async fn test_push_endpoint_enforces_strict_per_user_rate_limit() {
    let push_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind push stub");
    let push_addr = push_listener.local_addr().expect("push stub addr");
    let push_router = axum::Router::new().fallback(|| async { StatusCode::CREATED });
    tokio::spawn(async move {
        let _ = axum::serve(push_listener, push_router).await;
    });

    let srv = spawn_test_server(|cfg, _| {
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
    })
    .await;
    let client = http_client();

    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;

    subscribe_push(
        &client,
        &srv,
        &admin_cookie,
        &format!("http://{push_addr}/push/admin"),
    )
    .await;
    subscribe_push(
        &client,
        &srv,
        &alex_cookie,
        &format!("http://{push_addr}/push/alex"),
    )
    .await;

    for attempt in 0..TEST_PUSH_RATE_LIMIT_MAX {
        let resp = client
            .post(srv.url("/api/hub/notifications/push/test"))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .expect("allowed test push");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "expected attempt {attempt} to succeed"
        );
    }

    let blocked = client
        .post(srv.url("/api/hub/notifications/push/test"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("rate-limited test push");
    assert_eq!(blocked.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        blocked
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let retry_after: u64 = blocked
        .headers()
        .get("retry-after")
        .and_then(|v| v.to_str().ok())
        .expect("Retry-After header")
        .parse()
        .expect("numeric Retry-After");
    assert!(retry_after >= 1);

    let err_json: serde_json::Value = blocked.json().await.expect("429 json");
    assert_eq!(err_json["code"].as_str(), Some("too_many_requests"));
    let err_msg = err_json["error"].as_str().expect("error string");
    assert!(
        err_msg.contains("Wait ") && err_msg.contains("try again"),
        "expected clear retry guidance in 429 error, got: {err_msg}"
    );

    // Another user's per-user bucket is completely unaffected.
    let other_user = client
        .post(srv.url("/api/hub/notifications/push/test"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("other user test push");
    assert_eq!(other_user.status(), StatusCode::OK);
}
