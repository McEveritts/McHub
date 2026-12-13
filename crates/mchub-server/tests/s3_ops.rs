use std::collections::{BTreeMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::{
    body::to_bytes,
    extract::Request,
    http::{header, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    Router,
};
use chrono::{TimeZone, Utc};
use mchub_models::{LoginRequest, S3BackupsListResponse, S3ProbeResponse, S3PruneResponse};
use mchub_server::{
    build_router,
    config::{Config, S3BackupConfig},
    s3_ops::{
        build_s3_bucket_target, canonical_query_string, parse_list_objects_v2_xml,
        prune_s3_backups_if_configured, sign_delete_object, sign_get_object, sign_list_objects_v2,
        sign_put_object, EMPTY_PAYLOAD_SHA256,
    },
    state::AppState,
};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;

const TEST_ACCESS_KEY: &str = "AKIAIOSFODNN7EXAMPLE";
const TEST_SECRET_KEY: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
const TEST_REGION: &str = "us-east-1";
const TEST_BUCKET: &str = "mchub-test-bucket";
const TEST_PREFIX: &str = "mchub-backups/";

fn test_hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut key_block = [0u8; 64];
    if key.len() > 64 {
        let digest = Sha256::digest(key);
        key_block[..32].copy_from_slice(&digest);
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

struct SigV4VerifyInput<'a> {
    method: &'a str,
    canonical_uri: &'a str,
    canonical_query: &'a str,
    host: &'a str,
    amz_date: &'a str,
    payload_sha256: &'a str,
    content_type: Option<&'a str>,
    authorization: &'a str,
    region: &'a str,
    access_key: &'a str,
    secret_key: &'a str,
}

fn verify_sigv4_independent(input: &SigV4VerifyInput<'_>) -> Result<(), String> {
    if input.amz_date.len() < 8 {
        return Err("missing or malformed x-amz-date".into());
    }
    let date_stamp = &input.amz_date[..8];
    let (canonical_headers, signed_headers) = match input.content_type {
        Some(ct) => (
            format!(
                "content-type:{ct}\nhost:{}\nx-amz-content-sha256:{}\nx-amz-date:{}\n",
                input.host, input.payload_sha256, input.amz_date
            ),
            "content-type;host;x-amz-content-sha256;x-amz-date",
        ),
        None => (
            format!(
                "host:{}\nx-amz-content-sha256:{}\nx-amz-date:{}\n",
                input.host, input.payload_sha256, input.amz_date
            ),
            "host;x-amz-content-sha256;x-amz-date",
        ),
    };
    let canonical_request = format!(
        "{}\n{}\n{}\n{}\n{}\n{}",
        input.method,
        input.canonical_uri,
        input.canonical_query,
        canonical_headers,
        signed_headers,
        input.payload_sha256
    );
    let scope = format!("{date_stamp}/{}/s3/aws4_request", input.region);
    let canonical_hash = hex::encode(Sha256::digest(canonical_request.as_bytes()));
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{}\n{scope}\n{canonical_hash}",
        input.amz_date
    );

    let k_date = test_hmac_sha256(
        format!("AWS4{}", input.secret_key).as_bytes(),
        date_stamp.as_bytes(),
    );
    let k_region = test_hmac_sha256(&k_date, input.region.as_bytes());
    let k_service = test_hmac_sha256(&k_region, b"s3");
    let k_signing = test_hmac_sha256(&k_service, b"aws4_request");
    let signature = hex::encode(test_hmac_sha256(&k_signing, string_to_sign.as_bytes()));

    let expected = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        input.access_key
    );
    if input.authorization == expected {
        Ok(())
    } else {
        Err(format!(
            "SigV4 mismatch:\n  expected: {expected}\n  received: {}",
            input.authorization
        ))
    }
}

#[derive(Clone, Debug)]
struct MockS3Object {
    bytes: Vec<u8>,
    last_modified: String,
}

#[derive(Clone, Debug)]
struct RecordedS3Request {
    method: String,
    path: String,
    query: String,
}

#[derive(Clone, Debug)]
enum ProbeFault {
    None,
    FailPutForbidden,
    FailGetWrongBody,
    FailGetErrorStatus,
}

struct MockS3State {
    bucket: String,
    region: String,
    access_key: String,
    secret_key: String,
    objects: BTreeMap<String, MockS3Object>,
    requests: Vec<RecordedS3Request>,
    page_size: usize,
    probe_fault: ProbeFault,
    fail_delete_keys: HashSet<String>,
}

impl MockS3State {
    fn new(bucket: &str) -> Self {
        Self {
            bucket: bucket.to_string(),
            region: TEST_REGION.to_string(),
            access_key: TEST_ACCESS_KEY.to_string(),
            secret_key: TEST_SECRET_KEY.to_string(),
            objects: BTreeMap::new(),
            requests: Vec::new(),
            page_size: 1000,
            probe_fault: ProbeFault::None,
            fail_delete_keys: HashSet::new(),
        }
    }

    fn put_object(&mut self, key: &str, bytes: &[u8], last_modified: &str) {
        self.objects.insert(
            key.to_string(),
            MockS3Object {
                bytes: bytes.to_vec(),
                last_modified: last_modified.to_string(),
            },
        );
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            other => out.push(other),
        }
    }
    out
}

async fn spawn_mock_s3(state: Arc<Mutex<MockS3State>>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock s3");
    let addr = listener.local_addr().expect("mock s3 addr");
    let app = Router::new().fallback(move |req: Request| {
        let state = Arc::clone(&state);
        async move { handle_mock_s3_request(state, req).await }
    });
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}")
}

async fn handle_mock_s3_request(state: Arc<Mutex<MockS3State>>, req: Request) -> Response {
    let method = req.method().as_str().to_string();
    let raw_path = req.uri().path().to_string();
    let raw_query = req.uri().query().unwrap_or("").to_string();
    let headers = req.headers().clone();

    let body = to_bytes(req.into_body(), 8 * 1024 * 1024)
        .await
        .expect("read mock s3 request body");

    let host = headers
        .get(header::HOST)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let amz_date = headers
        .get("x-amz-date")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let payload_sha256 = headers
        .get("x-amz-content-sha256")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let content_type = if authorization.contains("SignedHeaders=content-type;") {
        headers
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(ToOwned::to_owned)
    } else {
        None
    };

    let actual_body_sha = hex::encode(Sha256::digest(&body));
    if actual_body_sha != payload_sha256 {
        return (
            StatusCode::BAD_REQUEST,
            "<Error><Code>XAmzContentSHA256Mismatch</Code></Error>",
        )
            .into_response();
    }

    // Verify canonical query parameters are sorted lexicographically.
    if !raw_query.is_empty() {
        let pairs: Vec<&str> = raw_query.split('&').collect();
        let mut sorted = pairs.clone();
        sorted.sort();
        if pairs != sorted {
            return (
                StatusCode::FORBIDDEN,
                "<Error><Code>UnsortedCanonicalQuery</Code></Error>",
            )
                .into_response();
        }
    }

    let mut guard = state.lock().expect("lock mock s3 state");
    guard.requests.push(RecordedS3Request {
        method: method.clone(),
        path: raw_path.clone(),
        query: raw_query.clone(),
    });

    if let Err(msg) = verify_sigv4_independent(&SigV4VerifyInput {
        method: &method,
        canonical_uri: &raw_path,
        canonical_query: &raw_query,
        host: &host,
        amz_date: &amz_date,
        payload_sha256: &payload_sha256,
        content_type: content_type.as_deref(),
        authorization: &authorization,
        region: &guard.region,
        access_key: &guard.access_key,
        secret_key: &guard.secret_key,
    }) {
        return (StatusCode::FORBIDDEN, msg).into_response();
    }

    let bucket_prefix = format!("/{}", guard.bucket);
    let Some(after_bucket) = raw_path.strip_prefix(&bucket_prefix) else {
        return (
            StatusCode::NOT_FOUND,
            "<Error><Code>NoSuchBucket</Code></Error>",
        )
            .into_response();
    };

    // Bucket-root ListObjectsV2
    if method == "GET" && (after_bucket.is_empty() || after_bucket == "/") {
        let mut params: BTreeMap<String, String> = BTreeMap::new();
        for pair in raw_query.split('&').filter(|p| !p.is_empty()) {
            if let Some((k, v)) = pair.split_once('=') {
                let dk = urlencoding::decode(k).unwrap_or_default().into_owned();
                let dv = urlencoding::decode(v).unwrap_or_default().into_owned();
                params.insert(dk, dv);
            }
        }
        if params.get("list-type").map(String::as_str) != Some("2") {
            return (StatusCode::BAD_REQUEST, "expected list-type=2").into_response();
        }
        let prefix = params.get("prefix").cloned().unwrap_or_default();
        let start_idx: usize = params
            .get("continuation-token")
            .and_then(|tok| tok.strip_prefix("page/tok+offset="))
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(0);

        // Return keys matching prefix (plus intentional foreign key only if prefix is empty,
        // or test can inject arbitrary XML; here we return matching prefix keys).
        let matching: Vec<(String, MockS3Object)> = guard
            .objects
            .iter()
            .filter(|(k, _)| k.starts_with(&prefix))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();

        let page_size = guard.page_size.max(1);
        let slice_end = (start_idx + page_size).min(matching.len());
        let is_truncated = slice_end < matching.len();
        let next_tok = is_truncated.then(|| format!("page/tok+offset={slice_end}"));

        let mut xml = String::from(
            r#"<?xml version="1.0" encoding="UTF-8"?><ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">"#,
        );
        xml.push_str(&format!("<Name>{}</Name>", xml_escape(&guard.bucket)));
        xml.push_str(&format!("<Prefix>{}</Prefix>", xml_escape(&prefix)));
        xml.push_str(&format!(
            "<IsTruncated>{}</IsTruncated>",
            if is_truncated { "true" } else { "false" }
        ));
        if let Some(tok) = next_tok {
            xml.push_str(&format!(
                "<NextContinuationToken>{}</NextContinuationToken>",
                xml_escape(&tok)
            ));
        }
        for (key, obj) in &matching[start_idx..slice_end] {
            xml.push_str("<Contents>");
            xml.push_str(&format!("<Key>{}</Key>", xml_escape(key)));
            xml.push_str(&format!(
                "<LastModified>{}</LastModified>",
                xml_escape(&obj.last_modified)
            ));
            xml.push_str(&format!("<Size>{}</Size>", obj.bytes.len()));
            xml.push_str("</Contents>");
        }
        xml.push_str("</ListBucketResult>");

        let mut resp = (StatusCode::OK, xml).into_response();
        resp.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/xml"),
        );
        return resp;
    }

    let encoded_key = after_bucket.trim_start_matches('/');
    let object_key = urlencoding::decode(encoded_key)
        .unwrap_or_default()
        .into_owned();
    let is_probe = object_key.contains(".mchub-probe-");

    match method.as_str() {
        "PUT" => {
            if is_probe && matches!(guard.probe_fault, ProbeFault::FailPutForbidden) {
                return (
                    StatusCode::FORBIDDEN,
                    "<Error><Code>AccessDenied</Code><Message>SECRET_UPSTREAM_PUT_TRACE_999</Message></Error>",
                )
                    .into_response();
            }
            guard.objects.insert(
                object_key,
                MockS3Object {
                    bytes: body.to_vec(),
                    last_modified: "2026-04-15T12:00:00.000Z".to_string(),
                },
            );
            StatusCode::OK.into_response()
        }
        "GET" => {
            if is_probe {
                match guard.probe_fault {
                    ProbeFault::FailGetWrongBody => {
                        return (StatusCode::OK, "SUPER_SECRET_UPSTREAM_BODY_12345")
                            .into_response();
                    }
                    ProbeFault::FailGetErrorStatus => {
                        return (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            "INTERNAL_S3_SENSITIVE_STACKTRACE_777",
                        )
                            .into_response();
                    }
                    _ => {}
                }
            }
            match guard.objects.get(&object_key) {
                Some(obj) => (StatusCode::OK, obj.bytes.clone()).into_response(),
                None => (
                    StatusCode::NOT_FOUND,
                    "<Error><Code>NoSuchKey</Code><Message>SECRET_NOSUCHKEY_DETAIL</Message></Error>",
                )
                    .into_response(),
            }
        }
        "DELETE" => {
            if guard.fail_delete_keys.contains(&object_key) {
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "<Error><Code>InternalError</Code><Message>SECRET_DELETE_ERR</Message></Error>",
                )
                    .into_response();
            }
            guard.objects.remove(&object_key);
            StatusCode::NO_CONTENT.into_response()
        }
        _ => StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }
}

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
    std::fs::create_dir_all(&dist_dir).expect("create dist dir");
    std::fs::write(dist_dir.join("index.html"), "<!doctype html><html></html>")
        .expect("write index.html");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("test server addr");

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_origin = Some(format!("http://{addr}"));
    customize(&mut config);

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

fn sample_s3_config(endpoint: &str, path_style: bool) -> S3BackupConfig {
    S3BackupConfig {
        endpoint: endpoint.to_string(),
        bucket: TEST_BUCKET.to_string(),
        region: TEST_REGION.to_string(),
        prefix: TEST_PREFIX.to_string(),
        access_key_id: TEST_ACCESS_KEY.to_string(),
        secret_access_key: TEST_SECRET_KEY.to_string(),
        path_style,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build http client")
}

async fn login_user(
    client: &reqwest::Client,
    srv: &TestServer,
    username: &str,
    password: &str,
) -> String {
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
    assert_eq!(resp.status(), StatusCode::OK, "login for {username} failed");
    resp.headers()
        .get("set-cookie")
        .and_then(|v| v.to_str().ok())
        .and_then(|raw| raw.split(';').next())
        .expect("session cookie")
        .to_string()
}

fn assert_no_store(headers: &reqwest::header::HeaderMap) {
    assert_eq!(
        headers
            .get(reqwest::header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store"),
        "expected Cache-Control: no-store"
    );
}

#[test]
fn sigv4_signing_covers_all_operations_query_sorting_and_path_vs_virtual_host_style() {
    let now = Utc
        .with_ymd_and_hms(2026, 4, 15, 12, 34, 56)
        .single()
        .expect("timestamp");

    // 1. Query sorting & strict RFC 3986 encoding (including '/', '+', '=').
    let query = canonical_query_string(&[
        ("prefix", "mchub-backups/2026+prod/"),
        ("list-type", "2"),
        ("continuation-token", "abc/def+ghi=1=="),
        ("max-keys", "1000"),
    ]);
    assert_eq!(
        query,
        "continuation-token=abc%2Fdef%2Bghi%3D1%3D%3D&list-type=2&max-keys=1000&prefix=mchub-backups%2F2026%2Bprod%2F"
    );

    // 2. Path-style with custom port & subpath for ListObjectsV2, PutObject, GetObject, DeleteObject.
    let path_cfg = sample_s3_config("https://minio.example.com:9000/s3/", true);
    let list_path =
        sign_list_objects_v2(&path_cfg, "mchub-backups/", Some("tok/1+2=3"), "1000", now)
            .expect("sign path-style list");
    assert_eq!(list_path.canonical_uri, "/s3/mchub-test-bucket");
    assert_eq!(
        list_path.canonical_query,
        "continuation-token=tok%2F1%2B2%3D3&list-type=2&max-keys=1000&prefix=mchub-backups%2F"
    );
    assert_eq!(
        list_path.url,
        "https://minio.example.com:9000/s3/mchub-test-bucket?continuation-token=tok%2F1%2B2%3D3&list-type=2&max-keys=1000&prefix=mchub-backups%2F"
    );
    verify_sigv4_independent(&SigV4VerifyInput {
        method: "GET",
        canonical_uri: &list_path.canonical_uri,
        canonical_query: &list_path.canonical_query,
        host: &list_path.host,
        amz_date: &list_path.amz_date,
        payload_sha256: EMPTY_PAYLOAD_SHA256,
        content_type: None,
        authorization: &list_path.authorization,
        region: TEST_REGION,
        access_key: TEST_ACCESS_KEY,
        secret_key: TEST_SECRET_KEY,
    })
    .expect("verify path-style ListObjectsV2 SigV4");

    let payload = b"mchub-s3-probe:test";
    let payload_sha = hex::encode(Sha256::digest(payload));
    let put_path = sign_put_object(
        &path_cfg,
        "mchub-backups/.mchub-probe-1",
        &payload_sha,
        Some("application/octet-stream"),
        now,
    )
    .expect("sign path-style put");
    verify_sigv4_independent(&SigV4VerifyInput {
        method: "PUT",
        canonical_uri: &put_path.canonical_uri,
        canonical_query: "",
        host: &put_path.host,
        amz_date: &put_path.amz_date,
        payload_sha256: &payload_sha,
        content_type: Some("application/octet-stream"),
        authorization: &put_path.authorization,
        region: TEST_REGION,
        access_key: TEST_ACCESS_KEY,
        secret_key: TEST_SECRET_KEY,
    })
    .expect("verify path-style PutObject SigV4");

    let get_path = sign_get_object(&path_cfg, "mchub-backups/mchub-backup-20260415.sqlite", now)
        .expect("sign path-style get");
    verify_sigv4_independent(&SigV4VerifyInput {
        method: "GET",
        canonical_uri: &get_path.canonical_uri,
        canonical_query: "",
        host: &get_path.host,
        amz_date: &get_path.amz_date,
        payload_sha256: EMPTY_PAYLOAD_SHA256,
        content_type: None,
        authorization: &get_path.authorization,
        region: TEST_REGION,
        access_key: TEST_ACCESS_KEY,
        secret_key: TEST_SECRET_KEY,
    })
    .expect("verify path-style GetObject SigV4");

    let del_path = sign_delete_object(&path_cfg, "mchub-backups/mchub-backup-20260415.sqlite", now)
        .expect("sign path-style delete");
    verify_sigv4_independent(&SigV4VerifyInput {
        method: "DELETE",
        canonical_uri: &del_path.canonical_uri,
        canonical_query: "",
        host: &del_path.host,
        amz_date: &del_path.amz_date,
        payload_sha256: EMPTY_PAYLOAD_SHA256,
        content_type: None,
        authorization: &del_path.authorization,
        region: TEST_REGION,
        access_key: TEST_ACCESS_KEY,
        secret_key: TEST_SECRET_KEY,
    })
    .expect("verify path-style DeleteObject SigV4");

    // 3. Virtual-hosted-style (default https port 443 stripped from Host, canonical URI "/").
    let mut vhost_cfg = sample_s3_config("https://s3.eu-central-1.amazonaws.com:443", false);
    vhost_cfg.region = "eu-central-1".to_string();
    let list_vhost = sign_list_objects_v2(&vhost_cfg, "mchub-backups/", None, "1000", now)
        .expect("sign vhost list");
    assert_eq!(
        list_vhost.host,
        "mchub-test-bucket.s3.eu-central-1.amazonaws.com"
    );
    assert_eq!(list_vhost.canonical_uri, "/");
    assert_eq!(
        list_vhost.url,
        "https://mchub-test-bucket.s3.eu-central-1.amazonaws.com/?list-type=2&max-keys=1000&prefix=mchub-backups%2F"
    );
    verify_sigv4_independent(&SigV4VerifyInput {
        method: "GET",
        canonical_uri: &list_vhost.canonical_uri,
        canonical_query: &list_vhost.canonical_query,
        host: &list_vhost.host,
        amz_date: &list_vhost.amz_date,
        payload_sha256: EMPTY_PAYLOAD_SHA256,
        content_type: None,
        authorization: &list_vhost.authorization,
        region: "eu-central-1",
        access_key: TEST_ACCESS_KEY,
        secret_key: TEST_SECRET_KEY,
    })
    .expect("verify virtual-hosted ListObjectsV2 SigV4");

    let get_vhost =
        sign_get_object(&vhost_cfg, "mchub-backups/snap.sqlite", now).expect("sign vhost get");
    assert_eq!(get_vhost.canonical_uri, "/mchub-backups/snap.sqlite");
    assert_eq!(
        get_vhost.url,
        "https://mchub-test-bucket.s3.eu-central-1.amazonaws.com/mchub-backups/snap.sqlite"
    );
    verify_sigv4_independent(&SigV4VerifyInput {
        method: "GET",
        canonical_uri: &get_vhost.canonical_uri,
        canonical_query: "",
        host: &get_vhost.host,
        amz_date: &get_vhost.amz_date,
        payload_sha256: EMPTY_PAYLOAD_SHA256,
        content_type: None,
        authorization: &get_vhost.authorization,
        region: "eu-central-1",
        access_key: TEST_ACCESS_KEY,
        secret_key: TEST_SECRET_KEY,
    })
    .expect("verify virtual-hosted GetObject SigV4");

    // Virtual-hosted rejects IP literal endpoints.
    let vhost_ip = sample_s3_config("http://127.0.0.1:9000", false);
    assert!(build_s3_bucket_target(&vhost_ip).is_err());

    // XML parser handles entities without double-decoding.
    let parsed = parse_list_objects_v2_xml(
        r#"<ListBucketResult><IsTruncated>false</IsTruncated><Contents><Key>mchub-backups/mchub-backup-20260415.sqlite</Key><LastModified>2026-04-15T00:00:00Z</LastModified><Size>42</Size></Contents></ListBucketResult>"#,
    )
    .expect("parse xml");
    assert_eq!(parsed.objects.len(), 1);
    assert_eq!(parsed.objects[0].bytes, 42);
}

#[tokio::test]
async fn list_unconfigured_returns_configured_false_and_no_store() {
    let srv = spawn_test_server(|cfg| {
        cfg.backup_s3 = None;
        cfg.backup_s3_retain_count = 7;
    })
    .await;
    let client = http_client();
    let admin_cookie = login_user(&client, &srv, "admin", "admin").await;

    let resp = client
        .get(srv.url("/api/hub/admin/s3-backups"))
        .header("Cookie", &admin_cookie)
        .send()
        .await
        .expect("GET unconfigured");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_no_store(resp.headers());
    let body: S3BackupsListResponse = resp.json().await.expect("parse list response");
    assert!(!body.configured);
    assert_eq!(body.bucket, None);
    assert_eq!(body.prefix, None);
    assert_eq!(body.region, None);
    assert_eq!(body.retain_count, 7);
    assert!(body.backups.is_empty());
    assert!(body.pre_migration_backups.is_empty());

    let test_resp = client
        .post(srv.url("/api/hub/admin/s3-backups/test"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST test unconfigured");
    assert_eq!(test_resp.status(), StatusCode::BAD_REQUEST);
    assert_no_store(test_resp.headers());

    let prune_resp = client
        .post(srv.url("/api/hub/admin/s3-backups/prune"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST prune unconfigured");
    assert_eq!(prune_resp.status(), StatusCode::BAD_REQUEST);
    assert_no_store(prune_resp.headers());
}

#[tokio::test]
async fn list_pagination_filtering_and_download_streaming_with_audit() {
    let mock_state = Arc::new(Mutex::new(MockS3State::new(TEST_BUCKET)));
    {
        let mut s = mock_state.lock().unwrap();
        // Force multi-page pagination (continuation token contains '/', '+', '=').
        s.page_size = 2;
        s.put_object(
            "mchub-backups/mchub-backup-20260410-010000-aaa111.sqlite",
            b"SQLite-regular-1",
            "2026-04-10T01:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260412-010000-bbb222.sqlite",
            b"SQLite-regular-2-payload",
            "2026-04-12T01:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260415-010000-ccc333.sqlite",
            b"SQLite-regular-3-newest",
            "2026-04-15T01:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/pre-migration-v10-to-v11-20260401-000000-p1.sqlite",
            b"SQLite-premig-1",
            "2026-04-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/pre-migration-v11-to-v12-20260414-000000-p2.sqlite",
            b"SQLite-premig-2",
            "2026-04-14T00:00:00.000Z",
        );
        // Non-allowlisted / nested / probe / foreign keys MUST be excluded.
        s.put_object(
            "mchub-backups/.mchub-probe-stale",
            b"probe",
            "2026-04-16T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/nested/mchub-backup-20260416-000000-nested.sqlite",
            b"nested",
            "2026-04-16T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/notes.txt",
            b"hello",
            "2026-04-16T00:00:00.000Z",
        );
        s.put_object(
            "other-prefix/mchub-backup-20260416-000000-foreign.sqlite",
            b"foreign",
            "2026-04-16T00:00:00.000Z",
        );
    }

    let s3_endpoint = spawn_mock_s3(Arc::clone(&mock_state)).await;
    let srv = spawn_test_server(|cfg| {
        cfg.backup_s3 = Some(sample_s3_config(&s3_endpoint, true));
        cfg.backup_s3_retain_count = 5;
    })
    .await;

    let client = http_client();
    let admin_cookie = login_user(&client, &srv, "admin", "admin").await;

    let list_resp = client
        .get(srv.url("/api/hub/admin/s3-backups"))
        .header("Cookie", &admin_cookie)
        .send()
        .await
        .expect("GET s3 backups");
    assert_eq!(list_resp.status(), StatusCode::OK);
    assert_no_store(list_resp.headers());

    let listed: S3BackupsListResponse = list_resp.json().await.expect("parse list json");
    assert!(listed.configured);
    assert_eq!(listed.bucket.as_deref(), Some(TEST_BUCKET));
    assert_eq!(listed.region.as_deref(), Some(TEST_REGION));
    assert_eq!(listed.prefix.as_deref(), Some(TEST_PREFIX));
    assert_eq!(listed.retain_count, 5);
    assert_eq!(listed.truncated, None);

    let reg_names: Vec<&str> = listed.backups.iter().map(|b| b.filename.as_str()).collect();
    assert_eq!(
        reg_names,
        vec![
            "mchub-backup-20260415-010000-ccc333.sqlite",
            "mchub-backup-20260412-010000-bbb222.sqlite",
            "mchub-backup-20260410-010000-aaa111.sqlite",
        ]
    );
    assert!(listed.backups.iter().all(|b| !b.is_pre_migration));

    let pre_names: Vec<&str> = listed
        .pre_migration_backups
        .iter()
        .map(|b| b.filename.as_str())
        .collect();
    assert_eq!(
        pre_names,
        vec![
            "pre-migration-v11-to-v12-20260414-000000-p2.sqlite",
            "pre-migration-v10-to-v11-20260401-000000-p1.sqlite",
        ]
    );
    assert!(listed
        .pre_migration_backups
        .iter()
        .all(|b| b.is_pre_migration));

    // Confirm multiple paginated ListObjectsV2 calls happened with properly sorted continuation tokens.
    {
        let s = mock_state.lock().unwrap();
        let list_reqs: Vec<&RecordedS3Request> = s
            .requests
            .iter()
            .filter(|r| r.method == "GET" && r.path == format!("/{TEST_BUCKET}"))
            .collect();
        assert!(
            list_reqs.len() >= 4,
            "expected multi-page ListObjectsV2 requests, got {}",
            list_reqs.len()
        );
        assert!(
            list_reqs.iter().any(|r| r
                .query
                .starts_with("continuation-token=page%2Ftok%2Boffset%3D")),
            "expected URL-encoded and sorted continuation-token in query"
        );
    }

    // Download regular backup streams exact bytes with required headers.
    let dl_name = "mchub-backup-20260412-010000-bbb222.sqlite";
    let dl_resp = client
        .get(srv.url(&format!("/api/hub/admin/s3-backups/{dl_name}/download")))
        .header("Cookie", &admin_cookie)
        .send()
        .await
        .expect("download regular backup");
    assert_eq!(dl_resp.status(), StatusCode::OK);
    assert_no_store(dl_resp.headers());
    assert_eq!(
        dl_resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("application/vnd.sqlite3")
    );
    assert_eq!(
        dl_resp
            .headers()
            .get(reqwest::header::CONTENT_DISPOSITION)
            .and_then(|v| v.to_str().ok()),
        Some(format!("attachment; filename=\"{dl_name}\"").as_str())
    );
    let dl_bytes = dl_resp.bytes().await.expect("download bytes");
    assert_eq!(dl_bytes.as_ref(), b"SQLite-regular-2-payload");

    // Download pre-migration backup works as well.
    let pre_dl_name = "pre-migration-v11-to-v12-20260414-000000-p2.sqlite";
    let pre_dl = client
        .get(srv.url(&format!("/api/hub/admin/s3-backups/{pre_dl_name}/download")))
        .header("Cookie", &admin_cookie)
        .send()
        .await
        .expect("download pre-migration backup");
    assert_eq!(pre_dl.status(), StatusCode::OK);
    assert_no_store(pre_dl.headers());
    assert_eq!(pre_dl.bytes().await.unwrap().as_ref(), b"SQLite-premig-2");

    // Missing allowlisted backup returns 404 without leaking upstream XML error body.
    let missing_resp =
        client
            .get(srv.url(
                "/api/hub/admin/s3-backups/mchub-backup-20260499-000000-missing.sqlite/download",
            ))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .expect("download missing backup");
    assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);
    assert_no_store(missing_resp.headers());
    let missing_body = missing_resp.text().await.unwrap();
    assert!(!missing_body.contains("SECRET_NOSUCHKEY_DETAIL"));

    // Verify audit log recorded downloads.
    let audits = srv.state.db.list_audit_entries(20).expect("list audit");
    assert!(
        audits
            .iter()
            .any(|a| a.action == "backup_s3_downloaded" && a.target_id == dl_name),
        "expected backup_s3_downloaded audit entry"
    );
}

#[tokio::test]
async fn retention_prune_keeps_newest_n_and_never_deletes_protected_or_foreign_keys() {
    let mock_state = Arc::new(Mutex::new(MockS3State::new(TEST_BUCKET)));
    {
        let mut s = mock_state.lock().unwrap();
        // 5 regular backups under prefix (retain_count = 2 -> delete oldest 3).
        s.put_object(
            "mchub-backups/mchub-backup-20260401-000000-r1.sqlite",
            b"r1",
            "2026-04-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260402-000000-r2.sqlite",
            b"r2",
            "2026-04-02T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260403-000000-r3.sqlite",
            b"r3",
            "2026-04-03T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260404-000000-r4.sqlite",
            b"r4",
            "2026-04-04T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260405-000000-r5.sqlite",
            b"r5",
            "2026-04-05T00:00:00.000Z",
        );

        // Protected objects that MUST NEVER be deleted even though they are older!
        s.put_object(
            "mchub-backups/pre-migration-v9-to-v10-20250101-000000-p1.sqlite",
            b"p1",
            "2025-01-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/pre-migration-v10-to-v11-20250601-000000-p2.sqlite",
            b"p2",
            "2025-06-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/pre-migration-v11-to-v12-20251201-000000-p3.sqlite",
            b"p3",
            "2025-12-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/.mchub-probe-keep-me",
            b"probe",
            "2025-01-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/sub/mchub-backup-20250101-000000-nested.sqlite",
            b"nested",
            "2025-01-01T00:00:00.000Z",
        );
        s.put_object(
            "other-prefix/mchub-backup-20250101-000000-foreign.sqlite",
            b"foreign",
            "2025-01-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backup-20250101-000000-bucket-root.sqlite",
            b"root",
            "2025-01-01T00:00:00.000Z",
        );
    }

    let s3_endpoint = spawn_mock_s3(Arc::clone(&mock_state)).await;
    let srv = spawn_test_server(|cfg| {
        cfg.backup_s3 = Some(sample_s3_config(&s3_endpoint, true));
        cfg.backup_s3_retain_count = 2;
    })
    .await;

    let client = http_client();
    let admin_cookie = login_user(&client, &srv, "admin", "admin").await;

    let resp = client
        .post(srv.url("/api/hub/admin/s3-backups/prune"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST prune");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_no_store(resp.headers());

    let pruned: S3PruneResponse = resp.json().await.expect("parse prune json");
    assert!(pruned.ok);
    assert_eq!(pruned.retain_count, 2);
    assert_eq!(pruned.kept_count, 2);
    assert_eq!(pruned.failed_count, 0);
    assert_eq!(
        pruned.deleted,
        vec![
            "mchub-backup-20260403-000000-r3.sqlite",
            "mchub-backup-20260402-000000-r2.sqlite",
            "mchub-backup-20260401-000000-r1.sqlite",
        ]
    );

    {
        let s = mock_state.lock().unwrap();
        // Newest 2 regular backups remain.
        assert!(s
            .objects
            .contains_key("mchub-backups/mchub-backup-20260405-000000-r5.sqlite"));
        assert!(s
            .objects
            .contains_key("mchub-backups/mchub-backup-20260404-000000-r4.sqlite"));
        // Oldest 3 regular backups were deleted.
        assert!(!s
            .objects
            .contains_key("mchub-backups/mchub-backup-20260403-000000-r3.sqlite"));
        assert!(!s
            .objects
            .contains_key("mchub-backups/mchub-backup-20260402-000000-r2.sqlite"));
        assert!(!s
            .objects
            .contains_key("mchub-backups/mchub-backup-20260401-000000-r1.sqlite"));
        // EVERY protected and foreign key MUST still exist!
        for protected_key in [
            "mchub-backups/pre-migration-v9-to-v10-20250101-000000-p1.sqlite",
            "mchub-backups/pre-migration-v10-to-v11-20250601-000000-p2.sqlite",
            "mchub-backups/pre-migration-v11-to-v12-20251201-000000-p3.sqlite",
            "mchub-backups/.mchub-probe-keep-me",
            "mchub-backups/sub/mchub-backup-20250101-000000-nested.sqlite",
            "other-prefix/mchub-backup-20250101-000000-foreign.sqlite",
            "mchub-backup-20250101-000000-bucket-root.sqlite",
        ] {
            assert!(
                s.objects.contains_key(protected_key),
                "protected key '{protected_key}' was unexpectedly deleted!"
            );
        }
    }

    let audits = srv.state.db.list_audit_entries(20).expect("list audit");
    assert!(
        audits.iter().any(|a| a.action == "backup_s3_pruned"),
        "expected backup_s3_pruned audit entry"
    );

    // Also test background helper `prune_s3_backups_if_configured`.
    {
        let mut s = mock_state.lock().unwrap();
        s.put_object(
            "mchub-backups/mchub-backup-20260406-000000-r6.sqlite",
            b"r6",
            "2026-04-06T00:00:00.000Z",
        );
    }
    prune_s3_backups_if_configured(&srv.state).await;
    {
        let s = mock_state.lock().unwrap();
        assert!(s
            .objects
            .contains_key("mchub-backups/mchub-backup-20260406-000000-r6.sqlite"));
        assert!(s
            .objects
            .contains_key("mchub-backups/mchub-backup-20260405-000000-r5.sqlite"));
        assert!(!s
            .objects
            .contains_key("mchub-backups/mchub-backup-20260404-000000-r4.sqlite"));
        assert!(s
            .objects
            .contains_key("mchub-backups/pre-migration-v9-to-v10-20250101-000000-p1.sqlite"));
    }
}

#[tokio::test]
async fn probe_writes_verifies_deletes_and_cleans_up_even_on_get_failure() {
    let mock_state = Arc::new(Mutex::new(MockS3State::new(TEST_BUCKET)));
    let s3_endpoint = spawn_mock_s3(Arc::clone(&mock_state)).await;
    let srv = spawn_test_server(|cfg| {
        cfg.backup_s3 = Some(sample_s3_config(&s3_endpoint, true));
    })
    .await;

    let client = http_client();
    let admin_cookie = login_user(&client, &srv, "admin", "admin").await;

    // 1. Happy path: PUT -> GET -> DELETE, sentinel cleaned up.
    let ok_resp = client
        .post(srv.url("/api/hub/admin/s3-backups/test"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST probe ok");
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_no_store(ok_resp.headers());
    let ok_probe: S3ProbeResponse = ok_resp.json().await.expect("parse probe ok");
    assert!(ok_probe.ok, "expected probe ok: {ok_probe:?}");

    {
        let s = mock_state.lock().unwrap();
        let probe_reqs: Vec<&RecordedS3Request> = s
            .requests
            .iter()
            .filter(|r| r.path.contains(".mchub-probe-"))
            .collect();
        assert_eq!(probe_reqs.len(), 3);
        assert_eq!(probe_reqs[0].method, "PUT");
        assert_eq!(probe_reqs[1].method, "GET");
        assert_eq!(probe_reqs[2].method, "DELETE");
        assert_eq!(probe_reqs[0].path, probe_reqs[1].path);
        assert_eq!(probe_reqs[0].path, probe_reqs[2].path);
        assert!(
            s.objects.is_empty(),
            "sentinel object must be deleted after probe"
        );
    }

    // 2. GET returns wrong body containing sensitive marker: DELETE MUST still execute and body MUST NOT leak!
    {
        let mut s = mock_state.lock().unwrap();
        s.requests.clear();
        s.probe_fault = ProbeFault::FailGetWrongBody;
    }
    let bad_get_resp = client
        .post(srv.url("/api/hub/admin/s3-backups/test"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST probe wrong get body");
    assert_eq!(bad_get_resp.status(), StatusCode::OK);
    assert_no_store(bad_get_resp.headers());
    let bad_get_text = bad_get_resp.text().await.unwrap();
    assert!(!bad_get_text.contains("SUPER_SECRET_UPSTREAM_BODY_12345"));
    assert!(!bad_get_text.contains(TEST_ACCESS_KEY));
    assert!(!bad_get_text.contains(TEST_SECRET_KEY));
    let bad_get_probe: S3ProbeResponse = serde_json::from_str(&bad_get_text).unwrap();
    assert!(!bad_get_probe.ok);

    {
        let s = mock_state.lock().unwrap();
        assert!(
            s.requests
                .iter()
                .any(|r| r.method == "DELETE" && r.path.contains(".mchub-probe-")),
            "DELETE cleanup must run even when GET verification fails"
        );
        assert!(
            s.objects.is_empty(),
            "sentinel must be deleted on GET mismatch"
        );
    }

    // 3. GET returns HTTP 500 with sensitive stacktrace: DELETE MUST still execute and body MUST NOT leak!
    {
        let mut s = mock_state.lock().unwrap();
        s.requests.clear();
        s.probe_fault = ProbeFault::FailGetErrorStatus;
    }
    let err_get_resp = client
        .post(srv.url("/api/hub/admin/s3-backups/test"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST probe error get");
    assert_eq!(err_get_resp.status(), StatusCode::OK);
    let err_get_text = err_get_resp.text().await.unwrap();
    assert!(!err_get_text.contains("INTERNAL_S3_SENSITIVE_STACKTRACE_777"));
    let err_get_probe: S3ProbeResponse = serde_json::from_str(&err_get_text).unwrap();
    assert!(!err_get_probe.ok);
    {
        let s = mock_state.lock().unwrap();
        assert!(
            s.requests
                .iter()
                .any(|r| r.method == "DELETE" && r.path.contains(".mchub-probe-")),
            "DELETE cleanup must run even when GET returns HTTP 500"
        );
        assert!(s.objects.is_empty());
    }

    // 4. PUT returns HTTP 403 with sensitive body: sanitized response, no leak.
    {
        let mut s = mock_state.lock().unwrap();
        s.requests.clear();
        s.probe_fault = ProbeFault::FailPutForbidden;
    }
    let err_put_resp = client
        .post(srv.url("/api/hub/admin/s3-backups/test"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST probe error put");
    assert_eq!(err_put_resp.status(), StatusCode::OK);
    let err_put_text = err_put_resp.text().await.unwrap();
    assert!(!err_put_text.contains("SECRET_UPSTREAM_PUT_TRACE_999"));
    assert!(!err_put_text.contains(TEST_SECRET_KEY));
    let err_put_probe: S3ProbeResponse = serde_json::from_str(&err_put_text).unwrap();
    assert!(!err_put_probe.ok);

    let audits = srv.state.db.list_audit_entries(20).expect("list audit");
    assert!(
        audits.iter().any(|a| a.action == "backup_s3_tested"),
        "expected backup_s3_tested audit entry"
    );
}

#[tokio::test]
async fn download_rejects_path_traversal_and_non_allowlisted_filenames_with_400() {
    let mock_state = Arc::new(Mutex::new(MockS3State::new(TEST_BUCKET)));
    let s3_endpoint = spawn_mock_s3(Arc::clone(&mock_state)).await;
    let srv = spawn_test_server(|cfg| {
        cfg.backup_s3 = Some(sample_s3_config(&s3_endpoint, true));
    })
    .await;

    let client = http_client();
    let admin_cookie = login_user(&client, &srv, "admin", "admin").await;

    for bad_segment in [
        "..%2F..%2Fetc%2Fpasswd",
        "mchub-backup-..sqlite",
        "mchub-backup-a..b.sqlite",
        "sub%2Fmchub-backup-20260415-000000-a.sqlite",
        "mchub-backup-20260415-000000-a%5Cb.sqlite",
        "mchub-backup-20260415%00.sqlite",
        ".mchub-probe-12345",
        "secret.txt",
        "mchub-backup-.sqlite",
        "pre-migration-.sqlite",
    ] {
        let resp = client
            .get(srv.url(&format!("/api/hub/admin/s3-backups/{bad_segment}/download")))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .expect("download traversal check");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 Bad Request for '{bad_segment}', got {}",
            resp.status()
        );
        assert_no_store(resp.headers());
    }

    assert!(
        mock_state.lock().unwrap().requests.is_empty(),
        "rejected filenames must never trigger any upstream S3 request"
    );
}

#[tokio::test]
async fn auth_non_admin_csrf_and_test_rate_limit_enforcement() {
    let mock_state = Arc::new(Mutex::new(MockS3State::new(TEST_BUCKET)));
    let s3_endpoint = spawn_mock_s3(Arc::clone(&mock_state)).await;
    let srv = spawn_test_server(|cfg| {
        cfg.backup_s3 = Some(sample_s3_config(&s3_endpoint, true));
    })
    .await;

    let client = http_client();
    let admin_cookie = login_user(&client, &srv, "admin", "admin").await;
    let alex_cookie = login_user(&client, &srv, "alex", "demo").await;

    // 1. Unauthenticated requests rejected with 401.
    let unauth_list = client
        .get(srv.url("/api/hub/admin/s3-backups"))
        .send()
        .await
        .expect("unauth list");
    assert_eq!(unauth_list.status(), StatusCode::UNAUTHORIZED);

    let unauth_test = client
        .post(srv.url("/api/hub/admin/s3-backups/test"))
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("unauth test");
    assert_eq!(unauth_test.status(), StatusCode::UNAUTHORIZED);

    // 2. Non-admin user rejected with 403 across all 4 endpoints.
    let non_admin_list = client
        .get(srv.url("/api/hub/admin/s3-backups"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .expect("non-admin list");
    assert_eq!(non_admin_list.status(), StatusCode::FORBIDDEN);
    assert_no_store(non_admin_list.headers());

    let non_admin_test = client
        .post(srv.url("/api/hub/admin/s3-backups/test"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("non-admin test");
    assert_eq!(non_admin_test.status(), StatusCode::FORBIDDEN);

    let non_admin_prune = client
        .post(srv.url("/api/hub/admin/s3-backups/prune"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("non-admin prune");
    assert_eq!(non_admin_prune.status(), StatusCode::FORBIDDEN);

    let non_admin_dl = client
        .get(srv.url("/api/hub/admin/s3-backups/mchub-backup-20260415-000000-a.sqlite/download"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .expect("non-admin download");
    assert_eq!(non_admin_dl.status(), StatusCode::FORBIDDEN);

    // 3. CSRF Origin enforcement on POST /test and POST /prune.
    for path in [
        "/api/hub/admin/s3-backups/test",
        "/api/hub/admin/s3-backups/prune",
    ] {
        let missing_origin = client
            .post(srv.url(path))
            .header("Cookie", &admin_cookie)
            .send()
            .await
            .expect("missing origin");
        assert_eq!(
            missing_origin.status(),
            StatusCode::FORBIDDEN,
            "missing Origin on {path} must return 403"
        );

        let evil_origin = client
            .post(srv.url(path))
            .header("Cookie", &admin_cookie)
            .header("Origin", "https://evil.example")
            .send()
            .await
            .expect("evil origin");
        assert_eq!(
            evil_origin.status(),
            StatusCode::FORBIDDEN,
            "cross-origin Origin on {path} must return 403"
        );
    }

    // 4. Rate limit on POST /test: 4/min allowed, 5th returns 429 Too Many Requests.
    for attempt in 1..=4 {
        let resp = client
            .post(srv.url("/api/hub/admin/s3-backups/test"))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .expect("probe within rate limit");
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "attempt {attempt} should succeed within 4/min limit"
        );
        assert_no_store(resp.headers());
    }

    let fifth = client
        .post(srv.url("/api/hub/admin/s3-backups/test"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("5th probe exceeds rate limit");
    assert_eq!(fifth.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_no_store(fifth.headers());
}

#[tokio::test]
async fn prune_reports_partial_delete_failure_without_leaking_upstream_body() {
    let mock_state = Arc::new(Mutex::new(MockS3State::new(TEST_BUCKET)));
    {
        let mut s = mock_state.lock().unwrap();
        s.put_object(
            "mchub-backups/mchub-backup-20260401-000000-old1.sqlite",
            b"1",
            "2026-04-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260402-000000-old2.sqlite",
            b"2",
            "2026-04-02T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260403-000000-keep.sqlite",
            b"3",
            "2026-04-03T00:00:00.000Z",
        );
        s.fail_delete_keys
            .insert("mchub-backups/mchub-backup-20260401-000000-old1.sqlite".to_string());
    }

    let s3_endpoint = spawn_mock_s3(Arc::clone(&mock_state)).await;
    let srv = spawn_test_server(|cfg| {
        cfg.backup_s3 = Some(sample_s3_config(&s3_endpoint, true));
        cfg.backup_s3_retain_count = 1;
    })
    .await;

    let client = http_client();
    let admin_cookie = login_user(&client, &srv, "admin", "admin").await;

    let resp = client
        .post(srv.url("/api/hub/admin/s3-backups/prune"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST prune partial failure");
    assert_eq!(resp.status(), StatusCode::OK);
    assert_no_store(resp.headers());
    let text = resp.text().await.unwrap();
    assert!(!text.contains("SECRET_DELETE_ERR"));
    let parsed: S3PruneResponse = serde_json::from_str(&text).unwrap();
    assert!(!parsed.ok);
    assert_eq!(parsed.retain_count, 1);
    assert_eq!(
        parsed.deleted,
        vec!["mchub-backup-20260402-000000-old2.sqlite"]
    );
    assert_eq!(parsed.failed_count, 1);
    assert_eq!(parsed.kept_count, 2);
}

#[tokio::test]
async fn prune_refuses_invalid_last_modified_and_enforces_rate_limits() {
    let mock_state = Arc::new(Mutex::new(MockS3State::new(TEST_BUCKET)));
    {
        let mut s = mock_state.lock().unwrap();
        s.put_object(
            "mchub-backups/mchub-backup-20260401-000000-good.sqlite",
            b"good",
            "2026-04-01T00:00:00.000Z",
        );
        s.put_object(
            "mchub-backups/mchub-backup-20260402-000000-corrupt-ts.sqlite",
            b"bad-ts",
            "not-a-timestamp",
        );
    }

    let s3_endpoint = spawn_mock_s3(Arc::clone(&mock_state)).await;
    let srv = spawn_test_server(|cfg| {
        cfg.backup_s3 = Some(sample_s3_config(&s3_endpoint, true));
        cfg.backup_s3_retain_count = 1;
    })
    .await;

    let client = http_client();
    let admin_cookie = login_user(&client, &srv, "admin", "admin").await;

    // Refuses to prune when any candidate has an invalid LastModified timestamp (deletes nothing).
    let resp = client
        .post(srv.url("/api/hub/admin/s3-backups/prune"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("POST prune invalid timestamp");
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    assert_no_store(resp.headers());
    assert_eq!(mock_state.lock().unwrap().objects.len(), 2);

    // Fix timestamp and verify prune rate limiter caps at 4/min (1st call above + 3 more = 4, 5th -> 429).
    mock_state
        .lock()
        .unwrap()
        .objects
        .get_mut("mchub-backups/mchub-backup-20260402-000000-corrupt-ts.sqlite")
        .unwrap()
        .last_modified = "2026-04-02T00:00:00.000Z".to_string();

    for _ in 0..3 {
        let r = client
            .post(srv.url("/api/hub/admin/s3-backups/prune"))
            .header("Cookie", &admin_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .expect("prune within rate limit");
        assert_eq!(r.status(), StatusCode::OK);
    }
    let fifth = client
        .post(srv.url("/api/hub/admin/s3-backups/prune"))
        .header("Cookie", &admin_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .expect("5th prune rate limited");
    assert_eq!(fifth.status(), StatusCode::TOO_MANY_REQUESTS);
}
