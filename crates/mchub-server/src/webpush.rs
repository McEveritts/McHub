use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Key, Nonce};
use anyhow::{anyhow, bail, Context};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use futures::stream::{self, StreamExt as _};
use p256::ecdsa::signature::Signer as _;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToSec1Point as _;
use p256::{PublicKey, SecretKey};
use rand::rngs::SysRng;
use rand::TryRng as _;
use reqwest::header;
use reqwest::redirect::Policy;
use reqwest::StatusCode;
use tokio::sync::{mpsc, Mutex as AsyncMutex, Semaphore};
use url::{Host, Url};
use zeroize::{Zeroize as _, Zeroizing};

use crate::config::Config;
use crate::crypto::Crypto;
use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use crate::metrics::Metrics;
use crate::state::{AppState, LoginRateLimiter};

pub const MAX_CONCURRENT_DISPATCHES: usize = 8;
const MAX_CONCURRENT_PER_USER: usize = 2;
const MAX_CONCURRENT_ANNOUNCEMENT_BROADCASTS: usize = 4;
const PUSH_QUEUE_CAPACITY: usize = 1024;
pub const TEST_PUSH_RATE_LIMIT_MAX: usize = 3;
pub const TEST_PUSH_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);
const MAX_PUSH_ENDPOINT_BYTES: usize = 2048;
const MAX_PUSH_PLAINTEXT_BYTES: usize = 3800;
const RECORD_SIZE: u32 = 4096;
const VAPID_TTL_SECS: u64 = 12 * 3600;
const PUSH_DNS_TIMEOUT: Duration = Duration::from_secs(3);
const PUSH_CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const PUSH_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const VAPID_JWT_HEADER: &[u8] = br#"{"typ":"JWT","alg":"ES256"}"#;
const WEBPUSH_INFO_PREFIX: &[u8] = b"WebPush: info\0";
const CEK_INFO: &[u8] = b"Content-Encoding: aes128gcm\0";
const NONCE_INFO: &[u8] = b"Content-Encoding: nonce\0";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WebPushDeliveryOutcome {
    Sent,
    Gone,
    Failed,
    Skipped,
}

impl WebPushDeliveryOutcome {
    pub const fn as_metric_label(self) -> &'static str {
        match self {
            Self::Sent => "sent",
            Self::Gone => "gone",
            Self::Failed => "failed",
            Self::Skipped => "skipped",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WebPushDeliverySummary {
    pub attempted: usize,
    pub sent: usize,
    pub gone: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl WebPushDeliverySummary {
    pub fn record(&mut self, outcome: WebPushDeliveryOutcome) {
        self.attempted = self.attempted.saturating_add(1);
        match outcome {
            WebPushDeliveryOutcome::Sent => self.sent = self.sent.saturating_add(1),
            WebPushDeliveryOutcome::Gone => self.gone = self.gone.saturating_add(1),
            WebPushDeliveryOutcome::Failed => self.failed = self.failed.saturating_add(1),
            WebPushDeliveryOutcome::Skipped => self.skipped = self.skipped.saturating_add(1),
        }
    }
}

fn record_delivery_outcome(metrics: Option<&Arc<Metrics>>, outcome: WebPushDeliveryOutcome) {
    // Integration hook for `ops-metrics` (`crates/mchub-server/src/metrics.rs`):
    // Replace the line below with:
    //   if let Some(metrics) = metrics {
    //       metrics.record_webpush_delivery(outcome.as_metric_label());
    //   }
    let _ = (metrics, outcome.as_metric_label());
}

enum ClientResolveError {
    Blocked(String),
    Transient(String),
}

struct PushSubJob {
    service: Arc<WebPushService>,
    db: Db,
    crypto: Crypto,
    metrics: Arc<Metrics>,
    sub: crate::db::StoredWebPushSubscription,
    payload: Arc<[u8]>,
}

struct UserInFlightGuard {
    user_id: String,
    counts: Arc<StdMutex<HashMap<String, usize>>>,
}

impl Drop for UserInFlightGuard {
    fn drop(&mut self) {
        let mut guard = self.counts.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(count) = guard.get_mut(&self.user_id) {
            if *count <= 1 {
                guard.remove(&self.user_id);
            } else {
                *count -= 1;
            }
        }
    }
}

pub struct WebPushService {
    signing_key: SigningKey,
    public_key: String,
    subject: String,
    allow_insecure_loopback: bool,
    tx: OnceLock<mpsc::Sender<PushSubJob>>,
    user_in_flight: Arc<StdMutex<HashMap<String, usize>>>,
    outbound_semaphore: Arc<Semaphore>,
    announcement_semaphore: Arc<Semaphore>,
    test_push_limiter: LoginRateLimiter,
}

fn load_or_create_vapid_key(key_path: &Path) -> anyhow::Result<SigningKey> {
    if key_path.exists() {
        let raw = crate::crypto::read_hex_file_strict::<32>(key_path, "VAPID private key")?;
        return SigningKey::from_slice(raw.as_slice()).map_err(|_| {
            anyhow!(
                "VAPID private key at {} is not a valid P-256 scalar",
                key_path.display()
            )
        });
    }
    for _ in 0..64 {
        let mut candidate = Zeroizing::new([0u8; 32]);
        SysRng
            .try_fill_bytes(candidate.as_mut_slice())
            .map_err(|e| anyhow!("OS CSPRNG failed to generate VAPID private key: {e}"))?;
        if let Ok(signing_key) = SigningKey::from_slice(candidate.as_slice()) {
            let written = crate::crypto::write_hex_file_atomic_if_absent(
                key_path,
                "VAPID private key",
                &candidate,
            )?;
            if written {
                return Ok(signing_key);
            }
            let existing =
                crate::crypto::read_hex_file_strict::<32>(key_path, "VAPID private key")?;
            return SigningKey::from_slice(existing.as_slice()).map_err(|_| {
                anyhow!(
                    "VAPID private key at {} is not a valid P-256 scalar",
                    key_path.display()
                )
            });
        }
    }
    bail!("Failed to generate a valid P-256 VAPID private key after 64 attempts")
}

impl fmt::Debug for WebPushService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebPushService")
            .field("signing_key", &"[REDACTED]")
            .field("public_key", &self.public_key)
            .field("subject", &self.subject)
            .field("allow_insecure_loopback", &self.allow_insecure_loopback)
            .finish()
    }
}

impl WebPushService {
    pub fn from_config(config: &Config) -> anyhow::Result<Option<Arc<Self>>> {
        if !config.web_push_enabled {
            return Ok(None);
        }

        let (signing_key, public_key) = match (
            config.web_push_vapid_public_key.as_deref(),
            config.web_push_vapid_private_key.as_deref(),
        ) {
            (Some(pub_raw), Some(priv_raw)) => {
                let priv_bytes = Zeroizing::new(
                    URL_SAFE_NO_PAD
                        .decode(priv_raw.trim())
                        .context("Invalid unpadded base64url in MCHUB_VAPID_PRIVATE_KEY")?,
                );
                if priv_bytes.len() != 32 {
                    bail!(
                        "MCHUB_VAPID_PRIVATE_KEY must decode to exactly 32 bytes (got {})",
                        priv_bytes.len()
                    );
                }
                let signing_key = SigningKey::from_slice(priv_bytes.as_slice())
                    .map_err(|_| anyhow!("MCHUB_VAPID_PRIVATE_KEY is not a valid P-256 scalar"))?;

                let pub_bytes = URL_SAFE_NO_PAD
                    .decode(pub_raw.trim())
                    .context("Invalid unpadded base64url in MCHUB_VAPID_PUBLIC_KEY")?;
                if pub_bytes.len() != 65 {
                    bail!(
                        "MCHUB_VAPID_PUBLIC_KEY must decode to exactly 65 bytes (got {})",
                        pub_bytes.len()
                    );
                }

                let derived_point = signing_key.verifying_key().to_sec1_point(false);
                let derived_bytes = derived_point.as_bytes();
                if derived_bytes != pub_bytes.as_slice() {
                    bail!("MCHUB_VAPID_PUBLIC_KEY does not match MCHUB_VAPID_PRIVATE_KEY");
                }

                (signing_key, URL_SAFE_NO_PAD.encode(derived_bytes))
            }
            (Some(_), None) | (None, Some(_)) => {
                bail!(
                    "MCHUB_VAPID_PUBLIC_KEY and MCHUB_VAPID_PRIVATE_KEY must either both be set or both be omitted"
                );
            }
            (None, None) => {
                fs::create_dir_all(&config.data_dir).with_context(|| {
                    format!("Failed to create data dir {}", config.data_dir.display())
                })?;
                crate::crypto::tighten_dir_permissions(&config.data_dir);
                let key_path = config.data_dir.join("vapid.key");
                let signing_key = load_or_create_vapid_key(&key_path)?;
                let derived_point = signing_key.verifying_key().to_sec1_point(false);
                (
                    signing_key,
                    URL_SAFE_NO_PAD.encode(derived_point.as_bytes()),
                )
            }
        };

        let subject = match config
            .web_push_vapid_subject
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => s.to_string(),
            None if config.public_url.trim().starts_with("https://") => {
                config.public_url.trim().to_string()
            }
            None => {
                tracing::warn!(
                    "MCHUB_VAPID_SUBJECT is unset and MCHUB_PUBLIC_URL is not https://; \
                     falling back to 'mailto:admin@localhost' (some push providers such as APNs reject non-routable subjects)"
                );
                "mailto:admin@localhost".to_string()
            }
        };

        Ok(Some(Arc::new(Self {
            signing_key,
            public_key,
            subject,
            allow_insecure_loopback: config.web_push_allow_insecure_loopback,
            tx: OnceLock::new(),
            user_in_flight: Arc::new(StdMutex::new(HashMap::new())),
            outbound_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_DISPATCHES)),
            announcement_semaphore: Arc::new(Semaphore::new(
                MAX_CONCURRENT_ANNOUNCEMENT_BROADCASTS,
            )),
            test_push_limiter: LoginRateLimiter::new(
                TEST_PUSH_RATE_LIMIT_MAX,
                TEST_PUSH_RATE_LIMIT_WINDOW,
            ),
        })))
    }

    pub fn public_key(&self) -> &str {
        &self.public_key
    }

    pub fn allow_insecure_loopback(&self) -> bool {
        self.allow_insecure_loopback
    }

    pub fn check_test_push_rate_limit(&self, user_id: &str) -> Result<(), u64> {
        self.test_push_limiter.check_and_record(user_id)
    }

    fn sender(&self, handle: &tokio::runtime::Handle) -> &mpsc::Sender<PushSubJob> {
        const MAX_PENDING_PER_USER: usize = 32;
        self.tx.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<PushSubJob>(PUSH_QUEUE_CAPACITY);
            let shared_rx = Arc::new(AsyncMutex::new(rx));
            let user_pending: Arc<
                StdMutex<HashMap<String, std::collections::VecDeque<PushSubJob>>>,
            > = Arc::new(StdMutex::new(HashMap::new()));
            for _ in 0..MAX_CONCURRENT_DISPATCHES {
                let rx_clone = Arc::clone(&shared_rx);
                let pending_clone = Arc::clone(&user_pending);
                handle.spawn(async move {
                    loop {
                        let next_job = {
                            let mut guard = rx_clone.lock().await;
                            guard.recv().await
                        };
                        let Some(job) = next_job else {
                            break;
                        };
                        let acquired = {
                            let mut pending =
                                pending_clone.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(user_guard) =
                                job.service.try_acquire_user_slot(&job.sub.user_id)
                            {
                                Some((job, user_guard))
                            } else {
                                let queue = pending.entry(job.sub.user_id.clone()).or_default();
                                if queue.len() < MAX_PENDING_PER_USER {
                                    queue.push_back(job);
                                } else {
                                    record_delivery_outcome(
                                        Some(&job.metrics),
                                        WebPushDeliveryOutcome::Skipped,
                                    );
                                    tracing::debug!(
                                        subscription_id = %job.sub.id,
                                        "Per-user Web Push backlog cap reached; dropping delivery"
                                    );
                                }
                                None
                            }
                        };
                        let Some((mut current_job, user_guard)) = acquired else {
                            continue;
                        };
                        let mut user_guard = Some(user_guard);
                        loop {
                            let uid = current_job.sub.user_id.clone();
                            {
                                let permit = current_job.service.outbound_semaphore.acquire().await;
                                if let Ok(_permit) = permit {
                                    let _ = current_job
                                        .service
                                        .deliver_single(
                                            current_job.db,
                                            current_job.crypto,
                                            Some(&current_job.metrics),
                                            current_job.sub,
                                            &current_job.payload,
                                        )
                                        .await;
                                } else {
                                    record_delivery_outcome(
                                        Some(&current_job.metrics),
                                        WebPushDeliveryOutcome::Skipped,
                                    );
                                }
                            }
                            let next_for_user = {
                                let mut pending =
                                    pending_clone.lock().unwrap_or_else(|e| e.into_inner());
                                let next = pending.get_mut(&uid).and_then(|q| q.pop_front());
                                if pending.get(&uid).is_some_and(|q| q.is_empty()) {
                                    pending.remove(&uid);
                                }
                                if next.is_none() {
                                    drop(user_guard.take());
                                }
                                next
                            };
                            match next_for_user {
                                Some(next) => current_job = next,
                                None => break,
                            }
                        }
                    }
                });
            }
            tx
        })
    }

    fn try_acquire_user_slot(&self, user_id: &str) -> Option<UserInFlightGuard> {
        let mut guard = self
            .user_in_flight
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let current = guard.get(user_id).copied().unwrap_or(0);
        if current >= MAX_CONCURRENT_PER_USER {
            return None;
        }
        guard.insert(user_id.to_string(), current + 1);
        Some(UserInFlightGuard {
            user_id: user_id.to_string(),
            counts: Arc::clone(&self.user_in_flight),
        })
    }

    pub async fn deliver_subscriptions_bounded(
        self: &Arc<Self>,
        db: Db,
        crypto: Crypto,
        metrics: Option<Arc<Metrics>>,
        subs: Vec<crate::db::StoredWebPushSubscription>,
        payload: Arc<[u8]>,
        max_concurrency: usize,
    ) -> WebPushDeliverySummary {
        let limit = max_concurrency.clamp(1, MAX_CONCURRENT_DISPATCHES);
        let mut summary = WebPushDeliverySummary::default();
        let mut outcomes = stream::iter(subs)
            .map(|sub| {
                let service = Arc::clone(self);
                let db = db.clone();
                let crypto = crypto.clone();
                let metrics = metrics.clone();
                let payload = Arc::clone(&payload);
                async move {
                    let Ok(_permit) = service.outbound_semaphore.acquire().await else {
                        record_delivery_outcome(metrics.as_ref(), WebPushDeliveryOutcome::Skipped);
                        return WebPushDeliveryOutcome::Skipped;
                    };
                    service
                        .deliver_single(db, crypto, metrics.as_ref(), sub, &payload)
                        .await
                }
            })
            .buffer_unordered(limit);

        while let Some(outcome) = outcomes.next().await {
            summary.record(outcome);
        }
        summary
    }

    pub async fn send_test_push(
        self: &Arc<Self>,
        state: &AppState,
        user_id: &str,
    ) -> ApiResult<(WebPushDeliverySummary, usize)> {
        let db = state.db.clone();
        let uid = user_id.to_string();
        let subs = tokio::task::spawn_blocking(move || db.list_web_push_subscriptions(&uid))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

        if subs.is_empty() {
            return Ok((WebPushDeliverySummary::default(), 0));
        }

        let Some(payload) = build_push_payload_bytes(
            "McHub test notification",
            "Browser push alerts are working on this device.",
            "/",
            "mchub-push-test",
        ) else {
            record_delivery_outcome(Some(&state.metrics), WebPushDeliveryOutcome::Skipped);
            return Err(ApiError::Internal(
                "Failed to serialize test Web Push payload".to_string(),
            ));
        };

        let summary = self
            .deliver_subscriptions_bounded(
                state.db.clone(),
                state.crypto.clone(),
                Some(Arc::clone(&state.metrics)),
                subs,
                payload,
                MAX_CONCURRENT_PER_USER,
            )
            .await;

        let db = state.db.clone();
        let uid = user_id.to_string();
        let remaining = tokio::task::spawn_blocking(move || db.count_web_push_subscriptions(&uid))
            .await
            .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))??;

        Ok((summary, remaining))
    }

    async fn deliver_single(
        &self,
        db: Db,
        crypto: Crypto,
        metrics: Option<&Arc<Metrics>>,
        sub: crate::db::StoredWebPushSubscription,
        payload: &[u8],
    ) -> WebPushDeliveryOutcome {
        let outcome = self.deliver_single_inner(db, crypto, sub, payload).await;
        record_delivery_outcome(metrics, outcome);
        outcome
    }

    async fn deliver_single_inner(
        &self,
        db: Db,
        crypto: Crypto,
        sub: crate::db::StoredWebPushSubscription,
        payload: &[u8],
    ) -> WebPushDeliveryOutcome {
        if payload.len() > MAX_PUSH_PLAINTEXT_BYTES {
            return WebPushDeliveryOutcome::Skipped;
        }
        let Ok(now_unix) = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
        else {
            tracing::warn!("System clock is before UNIX epoch; skipping Web Push dispatch");
            return WebPushDeliveryOutcome::Skipped;
        };
        let exp_unix = now_unix.saturating_add(VAPID_TTL_SECS);

        let (endpoint, p256dh, auth) = match (
            crypto.decrypt_str(&sub.endpoint_enc),
            crypto.decrypt_str(&sub.p256dh_enc),
            crypto.decrypt_str(&sub.auth_enc),
        ) {
            (Ok(endpoint), Ok(p256dh), Ok(auth)) => (
                Zeroizing::new(endpoint),
                Zeroizing::new(p256dh),
                Zeroizing::new(auth),
            ),
            _ => {
                tracing::warn!(
                    subscription_id = %sub.id,
                    "Failed to decrypt stored Web Push subscription; skipping"
                );
                return WebPushDeliveryOutcome::Skipped;
            }
        };

        let p256dh_bytes = match decode_p256dh(&p256dh) {
            Ok(bytes) => bytes,
            Err(reason) => {
                tracing::warn!(
                    subscription_id = %sub.id,
                    reason = %reason,
                    "Stored Web Push p256dh key is invalid; skipping"
                );
                return WebPushDeliveryOutcome::Skipped;
            }
        };
        let auth_bytes = match decode_auth_secret(&auth) {
            Ok(bytes) => Zeroizing::new(bytes),
            Err(reason) => {
                tracing::warn!(
                    subscription_id = %sub.id,
                    reason = %reason,
                    "Stored Web Push auth secret is invalid; skipping"
                );
                return WebPushDeliveryOutcome::Skipped;
            }
        };
        let endpoint_url = match validate_push_endpoint(&endpoint, self.allow_insecure_loopback) {
            Ok(url) => url,
            Err(reason) => {
                tracing::warn!(
                    subscription_id = %sub.id,
                    reason = %reason,
                    "Stored Web Push endpoint failed SSRF validation; skipping"
                );
                return WebPushDeliveryOutcome::Skipped;
            }
        };
        let audience = match endpoint_audience(&endpoint_url) {
            Ok(aud) => aud,
            Err(reason) => {
                tracing::warn!(
                    subscription_id = %sub.id,
                    reason = %reason,
                    "Failed to derive VAPID audience for stored subscription; skipping"
                );
                return WebPushDeliveryOutcome::Skipped;
            }
        };
        let encrypted_body = match encrypt_aes128gcm(&p256dh_bytes, &auth_bytes, payload) {
            Ok(body) => body,
            Err(reason) => {
                tracing::warn!(
                    subscription_id = %sub.id,
                    reason = %reason,
                    "Failed to encrypt Web Push payload; skipping"
                );
                return WebPushDeliveryOutcome::Failed;
            }
        };
        let authorization = match build_vapid_authorization(
            &self.signing_key,
            &self.public_key,
            &audience,
            &self.subject,
            exp_unix,
        ) {
            Ok(header_val) => Zeroizing::new(header_val),
            Err(reason) => {
                tracing::warn!(
                    subscription_id = %sub.id,
                    reason = %reason,
                    "Failed to sign VAPID Authorization header; skipping"
                );
                return WebPushDeliveryOutcome::Failed;
            }
        };

        let client =
            match resolve_and_build_client(&endpoint_url, self.allow_insecure_loopback).await {
                Ok(client) => client,
                Err(ClientResolveError::Blocked(reason)) => {
                    tracing::debug!(
                        subscription_id = %sub.id,
                        reason = %reason,
                        "Web Push endpoint blocked during DNS resolution; skipping"
                    );
                    return WebPushDeliveryOutcome::Skipped;
                }
                Err(ClientResolveError::Transient(reason)) => {
                    tracing::debug!(
                        subscription_id = %sub.id,
                        reason = %reason,
                        "Web Push endpoint DNS or client setup failed"
                    );
                    return WebPushDeliveryOutcome::Failed;
                }
            };

        let response = client
            .post(endpoint_url)
            .header(header::CONTENT_ENCODING, "aes128gcm")
            .header(header::CONTENT_TYPE, "application/octet-stream")
            .header("TTL", "86400")
            .header("Urgency", "normal")
            .header(header::AUTHORIZATION, authorization.as_str())
            .body(encrypted_body)
            .send()
            .await;

        match response {
            Ok(resp) => {
                let status = resp.status();
                if status == StatusCode::NOT_FOUND || status == StatusCode::GONE {
                    let sub_id = sub.id.clone();
                    match tokio::task::spawn_blocking({
                        let db = db.clone();
                        move || db.delete_web_push_subscription_by_id(&sub_id)
                    })
                    .await
                    {
                        Ok(Ok(())) => {
                            tracing::debug!(
                                subscription_id = %sub.id,
                                status = status.as_u16(),
                                "Deleted expired Web Push subscription"
                            );
                        }
                        Ok(Err(err)) => {
                            tracing::warn!(
                                subscription_id = %sub.id,
                                error = %err,
                                "Failed to delete expired Web Push subscription"
                            );
                        }
                        Err(err) => {
                            tracing::warn!(
                                subscription_id = %sub.id,
                                error = %err,
                                "Web Push subscription deletion task failed"
                            );
                        }
                    }
                    WebPushDeliveryOutcome::Gone
                } else if status.is_success() {
                    WebPushDeliveryOutcome::Sent
                } else {
                    tracing::debug!(
                        subscription_id = %sub.id,
                        status = status.as_u16(),
                        "Web Push service returned non-success status"
                    );
                    WebPushDeliveryOutcome::Failed
                }
            }
            Err(err) => {
                let redacted = err.without_url();
                tracing::debug!(
                    subscription_id = %sub.id,
                    error = %redacted,
                    "Web Push delivery request failed"
                );
                WebPushDeliveryOutcome::Failed
            }
        }
    }
}

pub fn is_globally_routable_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            let [a, b, c, _] = v4.octets();
            let is_unspecified_net = a == 0;
            let is_cgnat = a == 100 && (b & 0b1100_0000) == 64;
            let is_ietf_protocol = a == 192 && b == 0 && c == 0;
            let is_test_net_1 = a == 192 && b == 0 && c == 2;
            let is_benchmark = a == 198 && (b & 0b1111_1110) == 18;
            let is_test_net_2 = a == 198 && b == 51 && c == 100;
            let is_test_net_3 = a == 203 && b == 0 && c == 113;
            let is_reserved = a >= 240;

            !(v4.is_loopback()
                || v4.is_private()
                || v4.is_link_local()
                || v4.is_broadcast()
                || v4.is_multicast()
                || is_unspecified_net
                || is_cgnat
                || is_ietf_protocol
                || is_test_net_1
                || is_benchmark
                || is_test_net_2
                || is_test_net_3
                || is_reserved)
        }
        IpAddr::V6(v6) => {
            let segments = v6.segments();
            let is_unique_local = (segments[0] & 0xfe00) == 0xfc00;
            let is_link_local = (segments[0] & 0xffc0) == 0xfe80;
            let is_site_local = (segments[0] & 0xffc0) == 0xfec0;
            let is_discard =
                segments[0] == 0x0100 && segments[1] == 0 && segments[2] == 0 && segments[3] == 0;
            let is_documentation = (segments[0] == 0x2001 && segments[1] == 0x0db8)
                || (segments[0] == 0x3fff && (segments[1] & 0xf000) == 0);
            let is_benchmarking =
                segments[0] == 0x2001 && segments[1] == 0x0002 && segments[2] == 0;
            let is_orchid = segments[0] == 0x2001
                && ((segments[1] & 0xfff0) == 0x0010 || (segments[1] & 0xfff0) == 0x0020);
            let is_srv6_sid = segments[0] == 0x5f00;
            let is_teredo = segments[0] == 0x2001 && segments[1] == 0x0000;
            let is_6to4 = segments[0] == 0x2002;
            let is_nat64_well_known = segments[0] == 0x0064
                && segments[1] == 0xff9b
                && segments[2] == 0
                && segments[3] == 0
                && segments[4] == 0
                && segments[5] == 0;
            let is_nat64_local =
                segments[0] == 0x0064 && segments[1] == 0xff9b && segments[2] == 0x0001;
            let is_ipv4_compatible = segments[..6].iter().all(|&s| s == 0);
            let is_ipv4_translated =
                segments[..4].iter().all(|&s| s == 0) && segments[4] == 0xffff && segments[5] == 0;

            !(v6.is_unspecified()
                || v6.is_loopback()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local
                || is_site_local
                || is_discard
                || is_documentation
                || is_benchmarking
                || is_orchid
                || is_srv6_sid
                || is_teredo
                || is_6to4
                || is_nat64_well_known
                || is_nat64_local
                || is_ipv4_compatible
                || is_ipv4_translated)
        }
    }
}

fn is_allowed_push_ip(ip: IpAddr, scheme: &str, allow_insecure_loopback: bool) -> bool {
    let canonical = ip.to_canonical();
    if scheme == "http" {
        allow_insecure_loopback && canonical.is_loopback()
    } else {
        is_globally_routable_ip(canonical) || (allow_insecure_loopback && canonical.is_loopback())
    }
}

pub fn validate_push_endpoint(raw: &str, allow_insecure_loopback: bool) -> Result<Url, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_PUSH_ENDPOINT_BYTES {
        return Err(format!(
            "Push endpoint URL must be between 1 and {MAX_PUSH_ENDPOINT_BYTES} bytes"
        ));
    }
    if trimmed.bytes().any(|b| b.is_ascii_control()) {
        return Err("Push endpoint URL must not contain control characters".to_string());
    }

    let url = Url::parse(trimmed).map_err(|_| "Invalid push endpoint URL".to_string())?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Push endpoint URL must not contain credentials".to_string());
    }
    if url.fragment().is_some() {
        return Err("Push endpoint URL must not contain a fragment".to_string());
    }
    if url.port() == Some(0) {
        return Err("Push endpoint URL port must not be 0".to_string());
    }

    let host = url
        .host()
        .ok_or_else(|| "Push endpoint URL must include a host".to_string())?;

    match url.scheme() {
        "http" if allow_insecure_loopback => {
            let allowed = match host {
                Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
                Host::Ipv4(v4) => IpAddr::V4(v4).to_canonical().is_loopback(),
                Host::Ipv6(v6) => IpAddr::V6(v6).to_canonical().is_loopback(),
            };
            if !allowed {
                return Err(
                    "Insecure HTTP push endpoints are only allowed for loopback addresses"
                        .to_string(),
                );
            }
            Ok(url)
        }
        "https" => {
            match host {
                Host::Ipv4(v4) => {
                    if !is_allowed_push_ip(IpAddr::V4(v4), "https", allow_insecure_loopback) {
                        return Err("Push endpoint IP address is not globally routable".to_string());
                    }
                }
                Host::Ipv6(v6) => {
                    if !is_allowed_push_ip(IpAddr::V6(v6), "https", allow_insecure_loopback) {
                        return Err("Push endpoint IP address is not globally routable".to_string());
                    }
                }
                Host::Domain(d) => {
                    let lower = d.to_ascii_lowercase();
                    if !(allow_insecure_loopback && lower == "localhost") {
                        let stripped = lower.trim_end_matches('.');
                        if stripped.is_empty()
                            || !stripped.contains('.')
                            || stripped.split('.').any(str::is_empty)
                            || stripped == "localhost"
                            || stripped.ends_with(".localhost")
                            || stripped.contains(".localhost.")
                            || stripped.ends_with(".local")
                            || stripped.contains(".local.")
                            || stripped.ends_with(".internal")
                            || stripped.contains(".internal.")
                        {
                            return Err("Push endpoint hostname is not permitted".to_string());
                        }
                    }
                }
            }
            Ok(url)
        }
        _ => Err("Push endpoint URL must use HTTPS".to_string()),
    }
}

async fn resolve_and_build_client(
    url: &Url,
    allow_insecure_loopback: bool,
) -> Result<reqwest::Client, ClientResolveError> {
    let port = url.port_or_known_default().ok_or_else(|| {
        ClientResolveError::Blocked("Push endpoint URL has no known port".to_string())
    })?;
    let scheme = url.scheme();

    let mut builder = reqwest::Client::builder()
        .no_proxy()
        .connect_timeout(PUSH_CONNECT_TIMEOUT)
        .timeout(PUSH_REQUEST_TIMEOUT)
        .redirect(Policy::none())
        .user_agent(concat!("McHub/", env!("MCHUB_EFFECTIVE_VERSION")));

    match url.host() {
        Some(Host::Ipv4(v4)) => {
            if !is_allowed_push_ip(IpAddr::V4(v4), scheme, allow_insecure_loopback) {
                return Err(ClientResolveError::Blocked(
                    "Push endpoint IP address is not permitted".to_string(),
                ));
            }
        }
        Some(Host::Ipv6(v6)) => {
            if !is_allowed_push_ip(IpAddr::V6(v6), scheme, allow_insecure_loopback) {
                return Err(ClientResolveError::Blocked(
                    "Push endpoint IP address is not permitted".to_string(),
                ));
            }
        }
        Some(Host::Domain(domain)) => {
            let addrs: Vec<SocketAddr> =
                tokio::time::timeout(PUSH_DNS_TIMEOUT, tokio::net::lookup_host((domain, port)))
                    .await
                    .map_err(|_| {
                        ClientResolveError::Transient(
                            "Timed out resolving push endpoint host".to_string(),
                        )
                    })?
                    .map_err(|_| {
                        ClientResolveError::Transient(
                            "Failed to resolve push endpoint host".to_string(),
                        )
                    })?
                    .collect();
            if addrs.is_empty() {
                return Err(ClientResolveError::Transient(
                    "Push endpoint host resolved to no addresses".to_string(),
                ));
            }
            if !addrs
                .iter()
                .all(|addr| is_allowed_push_ip(addr.ip(), scheme, allow_insecure_loopback))
            {
                return Err(ClientResolveError::Blocked(
                    "Push endpoint host resolved to a disallowed IP address".to_string(),
                ));
            }
            builder = builder.resolve_to_addrs(domain, &addrs);
        }
        None => {
            return Err(ClientResolveError::Blocked(
                "Push endpoint URL is missing a host".to_string(),
            ))
        }
    }

    builder.build().map_err(|_| {
        ClientResolveError::Transient("Failed to build Web Push HTTP client".to_string())
    })
}

fn endpoint_audience(url: &Url) -> Result<String, String> {
    let host = url
        .host_str()
        .ok_or_else(|| "Push endpoint URL is missing a host".to_string())?;
    let default_port = match url.scheme() {
        "https" => Some(443),
        "http" => Some(80),
        _ => None,
    };
    let port_suffix = match url.port() {
        Some(port) if Some(port) != default_port => format!(":{port}"),
        _ => String::new(),
    };
    Ok(format!("{}://{host}{port_suffix}", url.scheme()))
}

pub fn decode_p256dh(raw: &str) -> Result<[u8; 65], String> {
    let trimmed = raw.trim();
    if trimmed.len() > 128 {
        return Err("Invalid push p256dh key length".to_string());
    }
    let cleaned = trimmed.trim_end_matches('=');
    let decoded = URL_SAFE_NO_PAD
        .decode(cleaned)
        .map_err(|_| "Invalid base64url encoding in push p256dh key".to_string())?;
    let arr: [u8; 65] = decoded
        .try_into()
        .map_err(|_| "Push p256dh key must decode to 65 bytes".to_string())?;
    if arr[0] != 0x04 {
        return Err("Push p256dh key must be an uncompressed SEC1 point".to_string());
    }
    PublicKey::from_sec1_bytes(&arr)
        .map_err(|_| "Push p256dh key is not a valid NIST P-256 point".to_string())?;
    Ok(arr)
}

pub fn decode_auth_secret(raw: &str) -> Result<[u8; 16], String> {
    let trimmed = raw.trim();
    if trimmed.len() > 64 {
        return Err("Invalid push auth secret length".to_string());
    }
    let cleaned = trimmed.trim_end_matches('=');
    let decoded = Zeroizing::new(
        URL_SAFE_NO_PAD
            .decode(cleaned)
            .map_err(|_| "Invalid base64url encoding in push auth secret".to_string())?,
    );
    if decoded.len() != 16 {
        return Err("Push auth secret must decode to 16 bytes".to_string());
    }
    let mut arr = [0u8; 16];
    arr.copy_from_slice(decoded.as_slice());
    Ok(arr)
}

fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> Zeroizing<[u8; 32]> {
    let effective_salt = if salt.is_empty() {
        &[0u8; 32][..]
    } else {
        salt
    };
    Zeroizing::new(crate::crypto::hmac_sha256(effective_salt, ikm))
}

fn hkdf_expand_small<const N: usize>(prk: &[u8; 32], info: &[u8]) -> Zeroizing<[u8; N]> {
    const {
        assert!(
            N <= 32,
            "hkdf_expand_small only supports outputs up to 32 bytes"
        );
    }
    let mut input = Zeroizing::new(Vec::with_capacity(info.len() + 1));
    input.extend_from_slice(info);
    input.push(0x01);
    let block = Zeroizing::new(crate::crypto::hmac_sha256(prk, input.as_slice()));
    let mut out = Zeroizing::new([0u8; N]);
    out.copy_from_slice(&block[..N]);
    out
}

fn encrypt_aes128gcm_with_params(
    recipient_pub_bytes: &[u8; 65],
    auth_secret: &[u8; 16],
    ephemeral_secret: &SecretKey,
    salt: &[u8; 16],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    if plaintext.len() > MAX_PUSH_PLAINTEXT_BYTES {
        return Err(format!(
            "Push payload exceeds maximum size of {MAX_PUSH_PLAINTEXT_BYTES} bytes"
        ));
    }
    if recipient_pub_bytes[0] != 0x04 {
        return Err("Recipient p256dh key must be an uncompressed SEC1 point".to_string());
    }

    let recipient_pub = PublicKey::from_sec1_bytes(recipient_pub_bytes)
        .map_err(|_| "Recipient p256dh key is not a valid NIST P-256 point".to_string())?;
    let shared = p256::ecdh::diffie_hellman(
        ephemeral_secret.to_nonzero_scalar(),
        recipient_pub.as_affine(),
    );

    let as_point = ephemeral_secret.public_key().to_sec1_point(false);
    let as_public = as_point.as_bytes();
    if as_public.len() != 65 {
        return Err("Unexpected ephemeral public key encoding length".to_string());
    }

    let mut key_info = Vec::with_capacity(WEBPUSH_INFO_PREFIX.len() + 65 + 65);
    key_info.extend_from_slice(WEBPUSH_INFO_PREFIX);
    key_info.extend_from_slice(recipient_pub_bytes);
    key_info.extend_from_slice(as_public);

    let prk_key = hkdf_extract(auth_secret, shared.raw_secret_bytes().as_slice());
    let ikm = hkdf_expand_small::<32>(&prk_key, &key_info);
    let prk = hkdf_extract(salt, ikm.as_slice());
    let cek = hkdf_expand_small::<16>(&prk, CEK_INFO);
    let nonce_bytes = hkdf_expand_small::<12>(&prk, NONCE_INFO);

    let mut padded = Zeroizing::new(Vec::with_capacity(plaintext.len() + 1));
    padded.extend_from_slice(plaintext);
    padded.push(0x02);

    let mut cipher_key = Key::<Aes128Gcm>::from(*cek);
    let cipher = Aes128Gcm::new(&cipher_key);
    cipher_key.as_mut_slice().zeroize();
    let nonce = Nonce::from(*nonce_bytes);
    let ciphertext = cipher
        .encrypt(&nonce, padded.as_slice())
        .map_err(|_| "AES-128-GCM encryption failed".to_string())?;

    let mut record = Vec::with_capacity(16 + 4 + 1 + 65 + ciphertext.len());
    record.extend_from_slice(salt);
    record.extend_from_slice(&RECORD_SIZE.to_be_bytes());
    record.push(65u8);
    record.extend_from_slice(as_public);
    record.extend_from_slice(&ciphertext);
    Ok(record)
}

pub fn encrypt_aes128gcm(
    recipient_pub_bytes: &[u8; 65],
    auth_secret: &[u8; 16],
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let mut salt = [0u8; 16];
    SysRng
        .try_fill_bytes(&mut salt)
        .map_err(|_| "OS CSPRNG failed to generate Web Push salt".to_string())?;

    let mut raw_scalar = Zeroizing::new([0u8; 32]);
    let ephemeral_secret = loop {
        SysRng
            .try_fill_bytes(raw_scalar.as_mut_slice())
            .map_err(|_| "OS CSPRNG failed to generate ephemeral P-256 scalar".to_string())?;
        if let Ok(secret) = SecretKey::from_slice(raw_scalar.as_slice()) {
            break secret;
        }
    };

    encrypt_aes128gcm_with_params(
        recipient_pub_bytes,
        auth_secret,
        &ephemeral_secret,
        &salt,
        plaintext,
    )
}

pub fn build_vapid_authorization(
    signing_key: &SigningKey,
    public_key_b64: &str,
    audience: &str,
    subject: &str,
    exp_unix: u64,
) -> Result<String, String> {
    let header_b64 = URL_SAFE_NO_PAD.encode(VAPID_JWT_HEADER);
    let claims_json = serde_json::to_vec(&serde_json::json!({
        "aud": audience,
        "exp": exp_unix,
        "sub": subject,
    }))
    .map_err(|_| "Failed to serialize VAPID JWT claims".to_string())?;
    let claims_b64 = URL_SAFE_NO_PAD.encode(&claims_json);
    let signing_input = format!("{header_b64}.{claims_b64}");

    let signature: Signature = signing_key.sign(signing_input.as_bytes());
    let sig_bytes = signature.to_bytes();
    let sig_b64 = URL_SAFE_NO_PAD.encode(sig_bytes.as_slice());

    Ok(format!(
        "vapid t={signing_input}.{sig_b64}, k={public_key_b64}"
    ))
}

pub fn sanitize_push_url(link_path: &str) -> &str {
    let trimmed = link_path.trim();
    if trimmed.starts_with('/')
        && !trimmed.starts_with("//")
        && !trimmed.starts_with("/\\")
        && !trimmed.bytes().any(|b| b.is_ascii_control())
    {
        trimmed
    } else {
        "/"
    }
}

pub fn build_push_payload_bytes(
    title: &str,
    body: &str,
    link_path: &str,
    tag: &str,
) -> Option<Arc<[u8]>> {
    let safe_url = sanitize_push_url(link_path);
    let payload_vec = match serde_json::to_vec(&serde_json::json!({
        "title": title,
        "body": body,
        "url": safe_url,
        "tag": tag,
    })) {
        Ok(bytes) => bytes,
        Err(_) => {
            tracing::debug!("Failed to serialize Web Push payload; skipping push");
            return None;
        }
    };
    if payload_vec.len() > MAX_PUSH_PLAINTEXT_BYTES {
        tracing::debug!(
            payload_len = payload_vec.len(),
            "Web Push payload exceeds maximum length; skipping delivery"
        );
        return None;
    }
    Some(Arc::from(payload_vec))
}

fn load_all_active_subscriptions(db: &Db) -> ApiResult<Vec<crate::db::StoredWebPushSubscription>> {
    let users = db.list_users()?;
    let mut seen_sub_ids = HashSet::new();
    let mut all_subs = Vec::new();
    for user in users {
        match db.list_web_push_subscriptions(&user.id) {
            Ok(user_subs) => {
                for sub in user_subs {
                    if seen_sub_ids.insert(sub.id.clone()) {
                        all_subs.push(sub);
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "Failed to load Web Push subscriptions for household user; continuing"
                );
            }
        }
    }
    Ok(all_subs)
}

pub fn dispatch_announcement(
    state: &Arc<AppState>,
    title: &str,
    body: &str,
    link_path: &str,
    tag: &str,
) {
    let Some(service) = state.web_push.as_ref().map(Arc::clone) else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Some(payload) = build_push_payload_bytes(title, body, link_path, tag) else {
        record_delivery_outcome(Some(&state.metrics), WebPushDeliveryOutcome::Skipped);
        return;
    };

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let metrics = Arc::clone(&state.metrics);

    handle.spawn(async move {
        let Ok(_broadcast_permit) = service.announcement_semaphore.acquire().await else {
            return;
        };
        let db_for_load = db.clone();
        let subs =
            match tokio::task::spawn_blocking(move || load_all_active_subscriptions(&db_for_load))
                .await
            {
                Ok(Ok(subs)) => subs,
                Ok(Err(err)) => {
                    tracing::warn!(
                        error = %err,
                        "Failed to load household Web Push subscriptions for announcement"
                    );
                    return;
                }
                Err(err) => {
                    tracing::warn!(
                        error = %err,
                        "Announcement Web Push subscription lookup task failed"
                    );
                    return;
                }
            };
        if subs.is_empty() {
            return;
        }

        let summary = service
            .deliver_subscriptions_bounded(
                db,
                crypto,
                Some(metrics),
                subs,
                payload,
                MAX_CONCURRENT_DISPATCHES,
            )
            .await;
        tracing::debug!(
            attempted = summary.attempted,
            sent = summary.sent,
            gone = summary.gone,
            failed = summary.failed,
            skipped = summary.skipped,
            "Completed household announcement Web Push dispatch"
        );
    });
}

pub fn dispatch_notification(
    state: &AppState,
    user_id: &str,
    title: &str,
    body: &str,
    link_path: &str,
    tag: &str,
) {
    let Some(service) = state.web_push.as_ref().map(Arc::clone) else {
        return;
    };
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let subs = match state.db.list_web_push_subscriptions(user_id) {
        Ok(subs) if !subs.is_empty() => subs,
        Ok(_) => return,
        Err(err) => {
            tracing::warn!(error = %err, "Failed to load Web Push subscriptions");
            return;
        }
    };

    let Some(payload) = build_push_payload_bytes(title, body, link_path, tag) else {
        record_delivery_outcome(Some(&state.metrics), WebPushDeliveryOutcome::Skipped);
        return;
    };
    let tx = service.sender(&handle);
    for sub in subs {
        let job = PushSubJob {
            service: Arc::clone(&service),
            db: state.db.clone(),
            crypto: state.crypto.clone(),
            metrics: Arc::clone(&state.metrics),
            sub,
            payload: Arc::clone(&payload),
        };
        if tx.try_send(job).is_err() {
            record_delivery_outcome(Some(&state.metrics), WebPushDeliveryOutcome::Skipped);
            tracing::debug!("Web Push dispatch queue full; dropping delivery");
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::signature::Verifier as _;
    use p256::ecdsa::VerifyingKey;

    #[test]
    fn rfc8291_appendix_a_encrypt_and_decrypt_roundtrip() {
        let ua_private_b64 = "q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94";
        let ua_public_b64 =
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
        let as_private_b64 = "yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw";
        let as_public_b64 =
            "BP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A8";
        let auth_b64 = "BTBZMqHH6r4Tts7J_aSIgg";
        let salt_b64 = "DGv6ra1nlYgDCS1FRnbzlw";
        let plaintext = b"When I grow up, I want to be a watermelon";
        let expected_ciphertext_b64 =
            "8pfeW0KbunFT06SuDKoJH9Ql87S1QUrdirN6GcG7sFz1y1sqLgVi1VhjVkHsUoEsbI_0LpXMuGvnzQ";
        let expected_record_b64 = "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN";

        let ua_secret =
            SecretKey::from_slice(&URL_SAFE_NO_PAD.decode(ua_private_b64).unwrap()).unwrap();
        let ua_pub = decode_p256dh(ua_public_b64).unwrap();
        assert_eq!(
            ua_secret.public_key().to_sec1_point(false).as_bytes(),
            &ua_pub
        );

        let as_secret =
            SecretKey::from_slice(&URL_SAFE_NO_PAD.decode(as_private_b64).unwrap()).unwrap();
        let as_pub = decode_p256dh(as_public_b64).unwrap();
        assert_eq!(
            as_secret.public_key().to_sec1_point(false).as_bytes(),
            &as_pub
        );

        let auth = decode_auth_secret(auth_b64).unwrap();
        let salt: [u8; 16] = URL_SAFE_NO_PAD
            .decode(salt_b64)
            .unwrap()
            .try_into()
            .unwrap();

        let record =
            encrypt_aes128gcm_with_params(&ua_pub, &auth, &as_secret, &salt, plaintext).unwrap();
        assert_eq!(&record[..16], &salt);
        assert_eq!(&record[16..20], &RECORD_SIZE.to_be_bytes());
        assert_eq!(record[20], 65);
        assert_eq!(&record[21..86], &as_pub);
        assert_eq!(
            URL_SAFE_NO_PAD.encode(&record[86..]),
            expected_ciphertext_b64
        );
        assert_eq!(URL_SAFE_NO_PAD.encode(&record), expected_record_b64);

        // Recipient-side decryption using ua_private and sender public key from the header.
        let header_salt = &record[..16];
        let header_sender_pub = &record[21..86];
        let ciphertext = &record[86..];
        let sender_pub = PublicKey::from_sec1_bytes(header_sender_pub).unwrap();
        let shared =
            p256::ecdh::diffie_hellman(ua_secret.to_nonzero_scalar(), sender_pub.as_affine());
        let mut key_info = Vec::with_capacity(144);
        key_info.extend_from_slice(WEBPUSH_INFO_PREFIX);
        key_info.extend_from_slice(&ua_pub);
        key_info.extend_from_slice(header_sender_pub);
        let prk_key = hkdf_extract(&auth, shared.raw_secret_bytes().as_slice());
        let ikm = hkdf_expand_small::<32>(&prk_key, &key_info);
        let prk = hkdf_extract(header_salt, ikm.as_slice());
        let cek = hkdf_expand_small::<16>(&prk, CEK_INFO);
        let nonce_bytes = hkdf_expand_small::<12>(&prk, NONCE_INFO);
        let cipher = Aes128Gcm::new(&Key::<Aes128Gcm>::from(*cek));
        let decrypted = cipher
            .decrypt(&Nonce::from(*nonce_bytes), ciphertext)
            .unwrap();
        assert_eq!(decrypted, b"When I grow up, I want to be a watermelon\x02");

        let oversized = vec![b'a'; MAX_PUSH_PLAINTEXT_BYTES + 1];
        assert!(encrypt_aes128gcm(&ua_pub, &auth, &oversized).is_err());
    }

    #[test]
    fn rfc8292_vapid_jwt_structure_and_signature_verify() {
        let priv_bytes = URL_SAFE_NO_PAD
            .decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")
            .unwrap();
        let signing_key = SigningKey::from_slice(&priv_bytes).unwrap();
        let pub_point = signing_key.verifying_key().to_sec1_point(false);
        let pub_b64 = URL_SAFE_NO_PAD.encode(pub_point.as_bytes());
        let audience = "https://fcm.googleapis.com";
        let subject = "mailto:admin@example.com";
        let exp = 1_800_000_000u64;

        let header =
            build_vapid_authorization(&signing_key, &pub_b64, audience, subject, exp).unwrap();
        let rest = header
            .strip_prefix("vapid t=")
            .expect("header must start with 'vapid t='");
        let (jwt, key_param) = rest.split_once(", k=").expect("header must include ', k='");
        assert_eq!(key_param, pub_b64);

        let parts: Vec<&str> = jwt.split('.').collect();
        assert_eq!(parts.len(), 3);
        let header_json: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[0]).unwrap()).unwrap();
        assert_eq!(header_json["typ"], "JWT");
        assert_eq!(header_json["alg"], "ES256");

        let claims_json: serde_json::Value =
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
        assert_eq!(claims_json["aud"], audience);
        assert_eq!(claims_json["exp"], exp);
        assert_eq!(claims_json["sub"], subject);

        let sig_bytes = URL_SAFE_NO_PAD.decode(parts[2]).unwrap();
        assert_eq!(sig_bytes.len(), 64);
        let signature = Signature::from_slice(&sig_bytes).unwrap();
        let verifying_key = VerifyingKey::from_sec1_bytes(pub_point.as_bytes()).unwrap();
        let signing_input = format!("{}.{}", parts[0], parts[1]);
        assert!(verifying_key
            .verify(signing_input.as_bytes(), &signature)
            .is_ok());
    }

    #[test]
    fn validate_push_endpoint_enforces_ssrf_rules() {
        let valid = [
            "https://fcm.googleapis.com/fcm/send/example-token",
            "https://updates.push.services.mozilla.com/wpush/v2/example-token",
            "https://web.push.apple.com/example-token",
            "https://8.8.8.8/push",
            "https://[2001:4860:4860::8888]/push",
        ];
        for endpoint in valid {
            assert!(
                validate_push_endpoint(endpoint, false).is_ok(),
                "expected valid endpoint: {endpoint}"
            );
        }

        let oversized = format!("https://fcm.googleapis.com/{}", "a".repeat(2048));
        let blocked = [
            "",
            "   ",
            oversized.as_str(),
            "https://fcm.googleapis.com/push\nheader",
            "https://user@fcm.googleapis.com/push",
            "https://user:pass@fcm.googleapis.com/push",
            "https://fcm.googleapis.com/push#fragment",
            "https://fcm.googleapis.com:0/push",
            "http://fcm.googleapis.com/fcm/send/example-token",
            "http://127.0.0.1:8080/push",
            "http://localhost:8080/push",
            "ftp://fcm.googleapis.com/push",
            "https://127.0.0.1/push",
            "https://10.0.0.1/push",
            "https://172.16.0.1/push",
            "https://192.168.1.10/push",
            "https://169.254.169.254/latest/meta-data/",
            "https://100.64.0.1/push",
            "https://0.0.0.0/push",
            "https://0.1.2.3/push",
            "https://224.0.0.1/push",
            "https://192.0.0.1/push",
            "https://192.0.2.1/push",
            "https://198.18.0.1/push",
            "https://198.51.100.1/push",
            "https://203.0.113.1/push",
            "https://240.0.0.1/push",
            "https://255.255.255.255/push",
            "https://[::1]/push",
            "https://[::]/push",
            "https://[fc00::1]/push",
            "https://[fd12:3456::1]/push",
            "https://[fe80::1]/push",
            "https://[ff02::1]/push",
            "https://[2001:db8::1]/push",
            "https://[::ffff:127.0.0.1]/push",
            "https://[::ffff:169.254.169.254]/push",
            "https://[::ffff:10.0.0.1]/push",
            "https://localhost/push",
            "https://localhost./push",
            "https://sub.localhost/push",
            "https://a.localhost.example/push",
            "https://printer.local/push",
            "https://metadata.google.internal/push",
            "https://intranet/push",
        ];
        for endpoint in blocked {
            assert!(
                validate_push_endpoint(endpoint, false).is_err(),
                "expected blocked endpoint: {endpoint}"
            );
        }

        for endpoint in [
            "http://127.0.0.1:8080/push",
            "http://[::1]:8080/push",
            "http://localhost:8080/push",
            "https://127.0.0.1:8443/push",
            "https://localhost:8443/push",
        ] {
            assert!(
                validate_push_endpoint(endpoint, true).is_ok(),
                "expected loopback override to allow: {endpoint}"
            );
        }

        for endpoint in [
            "http://fcm.googleapis.com/push",
            "http://169.254.169.254/latest/meta-data/",
            "https://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/push",
            "http://sub.localhost:8080/push",
            "https://sub.localhost:8443/push",
        ] {
            assert!(
                validate_push_endpoint(endpoint, true).is_err(),
                "expected loopback override to keep blocking: {endpoint}"
            );
        }
    }

    #[test]
    fn is_globally_routable_ip_blocks_ipv4_translated_and_special_ipv6() {
        for raw in [
            "::ffff:0:192.0.2.1",
            "::ffff:0:10.0.0.1",
            "100::1",
            "2001:2::1",
            "2001:10::1",
            "2001:20::1",
            "3fff::1",
            "5f00::1",
        ] {
            let ip: IpAddr = raw.parse().expect("parse ipv6");
            assert!(
                !is_globally_routable_ip(ip),
                "expected non-global IPv6 address to be blocked: {raw}"
            );
        }
        assert!(is_globally_routable_ip(
            "2606:4700:4700::1111".parse().expect("parse public ipv6")
        ));
    }

    #[test]
    fn sanitize_push_url_rejects_open_redirects_and_control_chars() {
        assert_eq!(sanitize_push_url("/"), "/");
        assert_eq!(sanitize_push_url("/home"), "/home");
        assert_eq!(
            sanitize_push_url(" /discuss?channel=general "),
            "/discuss?channel=general"
        );
        assert_eq!(sanitize_push_url(""), "/");
        assert_eq!(sanitize_push_url("//evil.example/phish"), "/");
        assert_eq!(sanitize_push_url("/\\evil.example/phish"), "/");
        assert_eq!(sanitize_push_url("https://evil.example/phish"), "/");
        assert_eq!(sanitize_push_url("javascript:alert(1)"), "/");
        assert_eq!(sanitize_push_url("/home\r\nX-Injected: 1"), "/");
    }

    #[test]
    fn build_push_payload_bytes_sanitizes_url_and_bounds_size() {
        let bytes = build_push_payload_bytes(
            "Announcement: Maintenance",
            "Server restarts at 2am",
            "//evil.example/x",
            "announcement:abc",
        )
        .expect("payload bytes");
        let parsed: serde_json::Value = serde_json::from_slice(&bytes).expect("valid json");
        assert_eq!(parsed["title"], "Announcement: Maintenance");
        assert_eq!(parsed["body"], "Server restarts at 2am");
        assert_eq!(parsed["url"], "/");
        assert_eq!(parsed["tag"], "announcement:abc");

        let huge = "x".repeat(MAX_PUSH_PLAINTEXT_BYTES + 64);
        assert!(build_push_payload_bytes("Title", &huge, "/", "tag").is_none());
    }

    #[test]
    fn delivery_outcome_labels_and_summary_counts_match_metrics_contract() {
        assert_eq!(WebPushDeliveryOutcome::Sent.as_metric_label(), "sent");
        assert_eq!(WebPushDeliveryOutcome::Gone.as_metric_label(), "gone");
        assert_eq!(WebPushDeliveryOutcome::Failed.as_metric_label(), "failed");
        assert_eq!(WebPushDeliveryOutcome::Skipped.as_metric_label(), "skipped");

        let mut summary = WebPushDeliverySummary::default();
        summary.record(WebPushDeliveryOutcome::Sent);
        summary.record(WebPushDeliveryOutcome::Sent);
        summary.record(WebPushDeliveryOutcome::Gone);
        summary.record(WebPushDeliveryOutcome::Failed);
        summary.record(WebPushDeliveryOutcome::Skipped);
        assert_eq!(
            summary,
            WebPushDeliverySummary {
                attempted: 5,
                sent: 2,
                gone: 1,
                failed: 1,
                skipped: 1,
            }
        );
    }

    #[test]
    fn test_push_rate_limit_is_per_user_and_enforced() {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default_for_tests(
            "127.0.0.1:0".parse().expect("addr"),
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
        );
        cfg.web_push_enabled = true;
        let service = WebPushService::from_config(&cfg)
            .expect("from_config")
            .expect("enabled");

        for _ in 0..TEST_PUSH_RATE_LIMIT_MAX {
            assert!(service.check_test_push_rate_limit("user-a").is_ok());
        }
        let retry = service
            .check_test_push_rate_limit("user-a")
            .expect_err("expected per-user rate limit");
        assert!(retry >= 1);

        // Separate user remains unaffected.
        assert!(service.check_test_push_rate_limit("user-b").is_ok());
    }

    #[tokio::test]
    async fn deliver_subscriptions_bounded_enforces_concurrency_and_classifies_outcomes() {
        use axum::extract::Path as AxumPath;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak_in_flight = Arc::new(AtomicUsize::new(0));
        let in_flight_cl = Arc::clone(&in_flight);
        let peak_cl = Arc::clone(&peak_in_flight);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock push server");
        let addr = listener.local_addr().expect("local addr");

        let app = axum::Router::new().route(
            "/push/{kind}",
            axum::routing::post(move |AxumPath(kind): AxumPath<String>| {
                let in_flight = Arc::clone(&in_flight_cl);
                let peak = Arc::clone(&peak_cl);
                async move {
                    let cur = in_flight.fetch_add(1, Ordering::SeqCst) + 1;
                    peak.fetch_max(cur, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    in_flight.fetch_sub(1, Ordering::SeqCst);
                    match kind.as_str() {
                        k if k.starts_with("ok") => axum::http::StatusCode::CREATED,
                        "gone" => axum::http::StatusCode::GONE,
                        "notfound" => axum::http::StatusCode::NOT_FOUND,
                        _ => axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                    }
                }
            }),
        );
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default_for_tests(
            "127.0.0.1:0".parse().expect("addr"),
            dir.path().to_path_buf(),
            dir.path().to_path_buf(),
        );
        cfg.web_push_enabled = true;
        cfg.web_push_allow_insecure_loopback = true;
        let service = WebPushService::from_config(&cfg)
            .expect("service")
            .expect("enabled");
        let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
        let crypto = Crypto::from_config(dir.path(), None).expect("crypto");

        db.upsert_user("u-1", "alice", "Alice", false, None)
            .expect("upsert user");
        let p256dh =
            "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
        let auth_secret = "BTBZMqHH6r4Tts7J_aSIgg";

        let endpoints = [
            format!("http://{addr}/push/ok-1"),
            format!("http://{addr}/push/ok-2"),
            format!("http://{addr}/push/ok-3"),
            format!("http://{addr}/push/ok-4"),
            format!("http://{addr}/push/ok-5"),
            format!("http://{addr}/push/ok-6"),
            format!("http://{addr}/push/gone"),
            format!("http://{addr}/push/notfound"),
            format!("http://{addr}/push/fail"),
            "https://169.254.169.254/latest/meta-data".to_string(),
        ];
        for endpoint in &endpoints {
            let ep_hash = Crypto::hash_token(endpoint);
            let ep_enc = crypto.encrypt_str(endpoint).expect("enc ep");
            let p256_enc = crypto.encrypt_str(p256dh).expect("enc p256");
            let auth_enc = crypto.encrypt_str(auth_secret).expect("enc auth");
            db.upsert_web_push_subscription("u-1", &ep_hash, &ep_enc, &p256_enc, &auth_enc, None)
                .expect("upsert sub");
        }

        let subs = db.list_web_push_subscriptions("u-1").expect("list subs");
        assert_eq!(subs.len(), 10);

        let payload = build_push_payload_bytes("Title", "Body", "/", "tag").expect("payload");
        let summary = service
            .deliver_subscriptions_bounded(db.clone(), crypto, None, subs, payload, 3)
            .await;

        assert_eq!(summary.attempted, 10);
        assert_eq!(summary.sent, 6);
        assert_eq!(summary.gone, 2);
        assert_eq!(summary.failed, 1);
        assert_eq!(summary.skipped, 1);
        assert!(
            peak_in_flight.load(Ordering::SeqCst) <= 3,
            "expected peak concurrency <= 3, got {}",
            peak_in_flight.load(Ordering::SeqCst)
        );
        // Only the 2 stale (404/410) subscriptions should be deleted; ok, 500, and skipped remain.
        assert_eq!(db.count_web_push_subscriptions("u-1").expect("count"), 8);
    }
}
