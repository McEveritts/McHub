use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::IntoResponse;
use axum::routing::{any, delete, get, post};
use axum::{Json, Router};
use futures::StreamExt;
use mchub_models::{
    requests_paths, seerr_perm, ApiErrorResponse, CreateMediaRequestBody, DiscoverSection,
    LoginRequest, MediaRequestStatus, NotificationKind, NotificationsResponse, RequestAvailability,
    RequestBootstrapResponse, RequestDeleteResponse, RequestMediaKind, RequestSeasonsSelection,
    RequestSummary, RequestTitleDetail, RequestableTitle, RequestsDiscoverHome, RequestsFilter,
    RequestsListResponse, RequestsPagedTitles, SeerrAuthType, SeerrConnectRequest, SeerrStatus,
    SessionResponse, WsServerEvent, MAX_TMDB_IMAGE_BYTES,
};
use mchub_server::build_router;
use mchub_server::config::Config;
use mchub_server::crypto::Crypto;
use mchub_server::state::AppState;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

struct TestServer {
    addr: SocketAddr,
    origin: String,
    state: Arc<AppState>,
    _temp: TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("http://{}{}", self.addr, path)
    }
}

async fn spawn_server<F>(demo_mode: bool, customize: F) -> TestServer
where
    F: FnOnce(&mut Config),
{
    let temp = TempDir::new().expect("create tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&dist_dir).expect("create dist dir");
    std::fs::write(
        dist_dir.join("index.html"),
        "<!doctype html><html><head><title>McHub</title></head><body></body></html>",
    )
    .expect("write index.html");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test server");
    let addr = listener.local_addr().expect("local addr");
    let origin = format!("http://{addr}");

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_url = origin.clone();
    config.public_origin = Some(origin.clone());
    config.demo_mode = demo_mode;
    customize(&mut config);

    let state = AppState::new(config).expect("init AppState");
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve test server");
    });

    TestServer {
        addr,
        origin,
        state,
        _temp: temp,
    }
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("reqwest client")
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
    let cookie = resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|s| s.split(';').next())
        .find(|pair| pair.trim_start().starts_with("mchub_session="))
        .expect("mchub_session cookie")
        .trim()
        .to_string();
    let session: SessionResponse = resp.json().await.expect("parse SessionResponse");
    (cookie, session)
}

async fn spawn_mock_jellyfin(valid_watch_ids: Vec<String>) -> String {
    let valid_ids = Arc::new(valid_watch_ids);
    let ids_clone = Arc::clone(&valid_ids);

    let app = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|Json(body): Json<serde_json::Value>| async move {
                let uname = body["Username"].as_str().unwrap_or("sam").to_string();
                let is_admin = uname.eq_ignore_ascii_case("admin");
                let uid = if is_admin {
                    "jf-admin-1".to_string()
                } else {
                    format!("jf-{}", uname.to_ascii_lowercase())
                };
                Json(serde_json::json!({
                    "AccessToken": format!("jf-token-{uname}"),
                    "User": {
                        "Id": uid,
                        "Name": uname,
                        "Policy": {
                            "IsAdministrator": is_admin,
                            "IsDisabled": false
                        }
                    }
                }))
            }),
        )
        .route(
            "/Users/Me",
            get(|headers: HeaderMap| async move {
                let auth = headers
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                let is_admin = auth.contains("jf-token-admin");
                Json(serde_json::json!({
                    "Id": if is_admin { "jf-admin-1" } else { "jf-sam" },
                    "Name": if is_admin { "admin" } else { "sam" },
                    "Policy": {
                        "IsAdministrator": is_admin,
                        "IsDisabled": false
                    }
                }))
            }),
        )
        .route(
            "/Items/{id}",
            get(move |Path(id): Path<String>| {
                let ids = Arc::clone(&ids_clone);
                async move {
                    if ids.iter().any(|allowed| allowed == &id) {
                        Json(serde_json::json!({
                            "Id": id,
                            "Name": "Available Title",
                            "Type": "Movie"
                        }))
                        .into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                }
            }),
        );

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock jellyfin");
    let addr = listener.local_addr().expect("mock jf addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve mock jellyfin");
    });
    format!("http://{addr}")
}

fn assert_strict_csp_headers(resp: &reqwest::Response, context: &str) {
    assert_eq!(
        resp.headers()
            .get(header::X_FRAME_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("DENY"),
        "{context}: expected X-Frame-Options: DENY"
    );
    let csp = resp
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_else(|| panic!("{context}: missing Content-Security-Policy header"));
    assert!(
        csp.contains("frame-src 'none'"),
        "{context}: CSP must contain frame-src 'none', got: {csp}"
    );
    assert!(
        csp.contains("frame-ancestors 'none'"),
        "{context}: CSP must contain frame-ancestors 'none', got: {csp}"
    );
    assert!(
        !csp.contains("'unsafe-inline'"),
        "{context}: CSP must not contain 'unsafe-inline', got: {csp}"
    );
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
        .expect("connect ws");
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for Ready WS event"),
            msg = ws_stream.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(txt))) => {
                        let ev: WsServerEvent = serde_json::from_str(&txt).expect("parse Ready");
                        assert!(matches!(ev, WsServerEvent::Ready { .. }), "expected Ready, got {ev:?}");
                        break;
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected ws frame before Ready: {other:?}"),
                }
            }
        }
    }
    ws_stream
}

async fn wait_for_ws_event<S, F>(stream: &mut S, mut pred: F) -> WsServerEvent
where
    S: futures::Stream<Item = Result<WsMsg, tokio_tungstenite::tungstenite::Error>> + Unpin,
    F: FnMut(&WsServerEvent) -> bool,
{
    let deadline = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for matching WebSocket event"),
            msg = stream.next() => {
                match msg {
                    Some(Ok(WsMsg::Text(txt))) => {
                        let ev: WsServerEvent = serde_json::from_str(&txt)
                            .unwrap_or_else(|e| panic!("invalid WsServerEvent '{txt}': {e}"));
                        if pred(&ev) {
                            return ev;
                        }
                    }
                    Some(Ok(WsMsg::Ping(_))) | Some(Ok(WsMsg::Pong(_))) => continue,
                    other => panic!("unexpected WebSocket frame while waiting: {other:?}"),
                }
            }
        }
    }
}

// ============================================================================
// Test 1: Route parity + Demo Mode end-to-end
// ============================================================================

#[tokio::test]
async fn route_parity_and_demo_mode_end_to_end() {
    let srv = spawn_server(true, |_| {}).await;
    let client = http_client();
    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;

    // 1. Bootstrap
    let boot_resp = client
        .get(srv.url(requests_paths::bootstrap()))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET bootstrap");
    assert_eq!(boot_resp.status(), StatusCode::OK);
    assert_strict_csp_headers(&boot_resp, "demo bootstrap");
    let boot: RequestBootstrapResponse = boot_resp.json().await.expect("parse bootstrap");
    assert!(boot.status.connected);
    assert!(boot.status.demo_mode);
    assert!(boot.capabilities.can_request_movie);
    assert!(boot.capabilities.can_request_tv);
    assert!(boot.capabilities.can_request_4k_movie);
    assert!(!boot.capabilities.can_manage_requests);
    assert!(boot.features.movie_4k_enabled);
    assert!(boot.quota.is_some());

    // 2. Discover Home (all 5 curated shelves)
    let home: RequestsDiscoverHome = client
        .get(srv.url(requests_paths::discover_home()))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET discover_home")
        .json()
        .await
        .expect("parse discover_home");
    assert!(!home.trending.is_empty(), "demo trending shelf non-empty");
    assert!(
        !home.popular_movies.is_empty(),
        "demo popular_movies shelf non-empty"
    );
    assert!(
        !home.popular_tv.is_empty(),
        "demo popular_tv shelf non-empty"
    );
    assert!(
        !home.upcoming_movies.is_empty(),
        "demo upcoming_movies shelf non-empty"
    );
    assert!(
        !home.upcoming_tv.is_empty(),
        "demo upcoming_tv shelf non-empty"
    );

    // 3. Discover Section (PopularMovies page 1)
    let pop_movies: RequestsPagedTitles = client
        .get(srv.url(&requests_paths::discover_section(
            DiscoverSection::PopularMovies,
            1,
        )))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET popular_movies")
        .json()
        .await
        .expect("parse popular_movies");
    assert_eq!(pop_movies.page, 1);
    assert!(!pop_movies.results.is_empty());

    // 4. Search ("severance")
    let search_res: RequestsPagedTitles = client
        .get(srv.url(&requests_paths::search("severance", 1)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET search severance")
        .json()
        .await
        .expect("parse search");
    let severance = search_res
        .results
        .iter()
        .find(|t| {
            t.media_type == RequestMediaKind::Tv
                && t.title.to_ascii_lowercase().contains("severance")
        })
        .expect("demo search must return Severance TV show");

    // 5. Title Detail: Movie & TV (verify watch_item_id on available demo titles)
    let all_titles: Vec<&RequestableTitle> = home
        .trending
        .iter()
        .chain(home.popular_movies.iter())
        .chain(home.popular_tv.iter())
        .chain(home.upcoming_movies.iter())
        .chain(home.upcoming_tv.iter())
        .collect();

    let available_movie = all_titles
        .iter()
        .copied()
        .find(|t| {
            t.media_type == RequestMediaKind::Movie
                && t.availability == RequestAvailability::Available
        })
        .expect("demo catalog must include an available movie");

    let movie_detail: RequestTitleDetail = client
        .get(srv.url(&requests_paths::title_detail(
            RequestMediaKind::Movie,
            available_movie.tmdb_id,
        )))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET available movie detail")
        .json()
        .await
        .expect("parse movie detail");
    assert_eq!(movie_detail.tmdb_id, available_movie.tmdb_id);
    assert!(
        movie_detail.watch_item_id.is_some(),
        "available demo movie must expose watch_item_id"
    );

    let tv_detail: RequestTitleDetail = client
        .get(srv.url(&requests_paths::title_detail(
            RequestMediaKind::Tv,
            severance.tmdb_id,
        )))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET Severance detail")
        .json()
        .await
        .expect("parse Severance detail");
    assert_eq!(tv_detail.tmdb_id, severance.tmdb_id);
    assert!(
        tv_detail.watch_item_id.is_some(),
        "available demo TV show Severance must expose watch_item_id"
    );
    assert!(!tv_detail.seasons.is_empty(), "TV detail must list seasons");

    // 6. Demo TMDB image proxy (SVG + CORP: same-origin + nosniff)
    let img_path = movie_detail
        .poster_url
        .clone()
        .unwrap_or_else(|| requests_paths::image("w342", "demo_poster.jpg"));
    let img_resp = client
        .get(srv.url(&img_path))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET demo image");
    assert_eq!(img_resp.status(), StatusCode::OK);
    let img_ct = img_resp
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    assert!(
        img_ct.contains("image/svg+xml"),
        "demo image must return SVG, got Content-Type: {img_ct}"
    );
    assert_eq!(
        img_resp
            .headers()
            .get("cross-origin-resource-policy")
            .and_then(|v| v.to_str().ok()),
        Some("same-origin")
    );
    assert_eq!(
        img_resp
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    let svg_body = img_resp.text().await.expect("read svg");
    assert!(svg_body.contains("<svg"), "expected SVG markup");

    // 7. Create a standard movie request AND a 4K movie request
    let target_movie = all_titles
        .iter()
        .copied()
        .find(|t| {
            t.media_type == RequestMediaKind::Movie
                && t.availability == RequestAvailability::Unknown
                && t.availability_4k == RequestAvailability::Unknown
        })
        .expect("demo catalog must include a requestable movie");

    let std_movie_resp = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Movie,
            tmdb_id: target_movie.tmdb_id,
            seasons: None,
            is_4k: false,
        })
        .send()
        .await
        .expect("POST standard movie request");
    assert!(
        std_movie_resp.status() == StatusCode::OK || std_movie_resp.status() == StatusCode::CREATED,
        "expected 200/201 for standard movie request, got {}",
        std_movie_resp.status()
    );
    let std_movie_req: RequestSummary = std_movie_resp
        .json()
        .await
        .expect("parse standard movie summary");
    assert_eq!(std_movie_req.tmdb_id, target_movie.tmdb_id);
    assert!(!std_movie_req.is_4k);

    let movie_4k_resp = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Movie,
            tmdb_id: target_movie.tmdb_id,
            seasons: None,
            is_4k: true,
        })
        .send()
        .await
        .expect("POST 4K movie request");
    assert!(
        movie_4k_resp.status() == StatusCode::OK || movie_4k_resp.status() == StatusCode::CREATED,
        "expected 200/201 for 4K movie request, got {}",
        movie_4k_resp.status()
    );
    let movie_4k_req: RequestSummary = movie_4k_resp.json().await.expect("parse 4K movie summary");
    assert_eq!(movie_4k_req.tmdb_id, target_movie.tmdb_id);
    assert!(movie_4k_req.is_4k);

    // 8. Duplicate standard movie request returns 409 seerr_already_requested
    let dup_resp = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Movie,
            tmdb_id: target_movie.tmdb_id,
            seasons: None,
            is_4k: false,
        })
        .send()
        .await
        .expect("POST duplicate movie request");
    assert_eq!(dup_resp.status(), StatusCode::CONFLICT);
    let dup_err: ApiErrorResponse = dup_resp.json().await.expect("parse duplicate error");
    assert_eq!(dup_err.code, "seerr_already_requested");

    // 9. Create a TV season request on an unrequested demo season
    let mut picked_tv: Option<(u64, u32)> = None;
    for candidate in all_titles
        .iter()
        .copied()
        .filter(|t| t.media_type == RequestMediaKind::Tv)
    {
        let detail: RequestTitleDetail = client
            .get(srv.url(&requests_paths::title_detail(
                RequestMediaKind::Tv,
                candidate.tmdb_id,
            )))
            .header(header::COOKIE, &alex_cookie)
            .send()
            .await
            .expect("GET tv candidate detail")
            .json()
            .await
            .expect("parse tv candidate detail");
        if let Some(season) = detail.seasons.iter().find(|s| {
            s.season_number >= 1 && !s.requested && s.availability == RequestAvailability::Unknown
        }) {
            picked_tv = Some((candidate.tmdb_id, season.season_number));
            break;
        }
    }
    let (tv_tmdb_id, tv_season_num) =
        picked_tv.expect("demo catalog must include a TV show with a requestable season");

    let tv_req_resp = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Tv,
            tmdb_id: tv_tmdb_id,
            seasons: Some(RequestSeasonsSelection::Numbers(vec![tv_season_num])),
            is_4k: false,
        })
        .send()
        .await
        .expect("POST TV season request");
    assert!(
        tv_req_resp.status() == StatusCode::OK || tv_req_resp.status() == StatusCode::CREATED,
        "expected 200/201 for TV season request, got {}",
        tv_req_resp.status()
    );
    let tv_req: RequestSummary = tv_req_resp.json().await.expect("parse TV request summary");
    assert_eq!(tv_req.tmdb_id, tv_tmdb_id);
    assert!(tv_req.seasons.contains(&tv_season_num));

    // 10. All created requests show up in GET /api/hub/requests/mine
    let mine: RequestsListResponse = client
        .get(srv.url(&requests_paths::my_requests(RequestsFilter::All, 1)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET my_requests")
        .json()
        .await
        .expect("parse my_requests");
    assert!(mine.results.iter().any(|r| r.id == std_movie_req.id));
    assert!(mine.results.iter().any(|r| r.id == movie_4k_req.id));
    assert!(mine.results.iter().any(|r| r.id == tv_req.id));

    // 11. Cancel own pending request via DELETE /api/hub/requests/{id}
    let cancel_resp = client
        .delete(srv.url(&requests_paths::delete_request(std_movie_req.id)))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("DELETE own pending request");
    assert_eq!(cancel_resp.status(), StatusCode::OK);
    let cancel_body: RequestDeleteResponse = cancel_resp.json().await.expect("parse delete resp");
    assert!(cancel_body.ok);

    let mine_after: RequestsListResponse = client
        .get(srv.url(&requests_paths::my_requests(RequestsFilter::All, 1)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET my_requests after cancel")
        .json()
        .await
        .expect("parse my_requests after cancel");
    assert!(
        !mine_after.results.iter().any(|r| r.id == std_movie_req.id),
        "cancelled request must no longer appear in /mine"
    );

    // 12. Member alex cannot access admin /queue (403 seerr_forbidden)
    let alex_queue = client
        .get(srv.url(&requests_paths::queue(RequestsFilter::All, 1)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET alex /queue");
    assert_eq!(alex_queue.status(), StatusCode::FORBIDDEN);
    let alex_q_err: ApiErrorResponse = alex_queue.json().await.expect("parse 403 error");
    assert_eq!(alex_q_err.code, "seerr_forbidden");

    // 13. Login as admin/admin: inspect queue, approve, decline, retry, delete
    let (admin_cookie, _) = login_user(&client, &srv, "admin", "admin").await;
    let queue_resp = client
        .get(srv.url(&requests_paths::queue(RequestsFilter::All, 1)))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("GET admin /queue");
    assert_eq!(queue_resp.status(), StatusCode::OK);
    let queue: RequestsListResponse = queue_resp.json().await.expect("parse admin queue");
    assert!(
        queue.results.iter().any(|r| r.id == tv_req.id),
        "admin queue must show alex's pending TV request"
    );
    assert!(
        queue.results.iter().any(|r| r.id == movie_4k_req.id),
        "admin queue must show alex's pending 4K movie request"
    );

    let approved: RequestSummary = client
        .post(srv.url(&requests_paths::approve_request(tv_req.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("POST approve")
        .json()
        .await
        .expect("parse approved");
    assert_eq!(approved.status, MediaRequestStatus::Approved);

    let declined: RequestSummary = client
        .post(srv.url(&requests_paths::decline_request(movie_4k_req.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("POST decline")
        .json()
        .await
        .expect("parse declined");
    assert_eq!(declined.status, MediaRequestStatus::Declined);

    // Retry: prefer a seeded Failed request if present, otherwise retry the approved request.
    let retry_target_id = queue
        .results
        .iter()
        .find(|r| r.status == MediaRequestStatus::Failed)
        .map(|r| r.id)
        .unwrap_or(tv_req.id);
    let retry_resp = client
        .post(srv.url(&requests_paths::retry_request(retry_target_id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("POST retry");
    assert_eq!(retry_resp.status(), StatusCode::OK);
    let retried: RequestSummary = retry_resp.json().await.expect("parse retried");
    assert_eq!(retried.id, retry_target_id);

    let del_resp = client
        .delete(srv.url(&requests_paths::delete_request(movie_4k_req.id)))
        .header(header::COOKIE, &admin_cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("admin DELETE request");
    assert_eq!(del_resp.status(), StatusCode::OK);
    let del_body: RequestDeleteResponse = del_resp.json().await.expect("parse admin delete");
    assert!(del_body.ok);
}

// ============================================================================
// Test 2: Live Mock Seerr v3 Full Lifecycle + 4K + Cookie Rotation + XSRF-TOKEN
// ============================================================================

#[derive(Clone)]
struct MockSeerrRecord {
    id: u64,
    media_type: String,
    tmdb_id: u64,
    is_4k: bool,
    seasons: Vec<u32>,
    status: i64,
}

type RecordedXsrfLog = Arc<Mutex<Vec<(String, Option<String>)>>>;

#[derive(Clone)]
struct MockSeerrV3State {
    leaked_mchub_cookie: Arc<AtomicBool>,
    recorded_cookies: Arc<Mutex<Vec<(String, String)>>>,
    recorded_xsrf: RecordedXsrfLog,
    recorded_search_queries: Arc<Mutex<Vec<String>>>,
    force_csrf_reject_once: Arc<AtomicBool>,
    csrf_primed_after_reject: Arc<AtomicBool>,
    current_xsrf: Arc<Mutex<String>>,
    movie_detail_hits: Arc<AtomicUsize>,
    tv_detail_hits: Arc<AtomicUsize>,
    logout_called: Arc<AtomicBool>,
    next_request_id: Arc<AtomicU64>,
    requests: Arc<Mutex<Vec<MockSeerrRecord>>>,
}

impl MockSeerrV3State {
    fn new() -> Self {
        Self {
            leaked_mchub_cookie: Arc::new(AtomicBool::new(false)),
            recorded_cookies: Arc::new(Mutex::new(Vec::new())),
            recorded_xsrf: Arc::new(Mutex::new(Vec::new())),
            recorded_search_queries: Arc::new(Mutex::new(Vec::new())),
            force_csrf_reject_once: Arc::new(AtomicBool::new(true)),
            csrf_primed_after_reject: Arc::new(AtomicBool::new(false)),
            current_xsrf: Arc::new(Mutex::new("xsrf_v1".to_string())),
            movie_detail_hits: Arc::new(AtomicUsize::new(0)),
            tv_detail_hits: Arc::new(AtomicUsize::new(0)),
            logout_called: Arc::new(AtomicBool::new(false)),
            next_request_id: Arc::new(AtomicU64::new(100)),
            requests: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn inspect_cookie(&self, path: &str, headers: &HeaderMap) -> String {
        let cookie = headers
            .get(header::COOKIE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if cookie.contains("mchub_session") {
            self.leaked_mchub_cookie.store(true, Ordering::SeqCst);
        }
        self.recorded_cookies
            .lock()
            .unwrap()
            .push((path.to_string(), cookie.clone()));
        cookie
    }

    fn check_mutation_xsrf(
        &self,
        path: &str,
        headers: &HeaderMap,
        allow_forced_reject: bool,
    ) -> Result<(), axum::response::Response> {
        let xsrf = headers
            .get("x-xsrf-token")
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        self.recorded_xsrf
            .lock()
            .unwrap()
            .push((path.to_string(), xsrf.clone()));

        let expected = self.current_xsrf.lock().unwrap().clone();
        if xsrf.as_deref() != Some(expected.as_str()) {
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "message": "Invalid CSRF token" })),
            )
                .into_response());
        }

        if allow_forced_reject && self.force_csrf_reject_once.swap(false, Ordering::SeqCst) {
            *self.current_xsrf.lock().unwrap() = "xsrf_v2".to_string();
            return Err((
                StatusCode::FORBIDDEN,
                Json(serde_json::json!({ "message": "Invalid CSRF token" })),
            )
                .into_response());
        }

        if expected == "xsrf_v2" {
            self.csrf_primed_after_reject.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    fn record_to_json(rec: &MockSeerrRecord) -> serde_json::Value {
        // Real Seerr v3 /api/v1/request omits title & posterPath on `media` so McHub hydrates
        // them server-side from /api/v1/movie/{id} and /api/v1/tv/{id}.
        serde_json::json!({
            "id": rec.id,
            "status": rec.status,
            "type": rec.media_type,
            "is4k": rec.is_4k,
            "createdAt": "2026-04-01T12:00:00.000Z",
            "updatedAt": "2026-04-01T12:05:00.000Z",
            "media": {
                "id": rec.id + 500,
                "tmdbId": rec.tmdb_id,
                "mediaType": rec.media_type,
                "status": if rec.status == 2 { 3 } else { 2 },
                "status4k": if rec.is_4k { 2 } else { 1 }
            },
            "seasons": rec.seasons.iter().map(|s| serde_json::json!({
                "seasonNumber": s,
                "status": rec.status
            })).collect::<Vec<_>>(),
            "requestedBy": {
                "id": 42,
                "jellyfinUsername": "sam",
                "displayName": "Sam",
                "email": "sam@example.com",
                "jellyfinUserId": "jf-sam"
            }
        })
    }
}

async fn spawn_mock_seerr_v3() -> (String, MockSeerrV3State) {
    let st = MockSeerrV3State::new();
    let full_perms = seerr_perm::ADMIN;

    let app = Router::new()
        .route(
            "/api/v1/auth/jellyfin",
            post(move || async move {
                let mut resp = Json(serde_json::json!({
                    "id": 42,
                    "jellyfinUsername": "sam",
                    "displayName": "Sam",
                    "email": "sam@example.com",
                    "jellyfinUserId": "jf-sam",
                    "permissions": full_perms
                }))
                .into_response();
                let headers = resp.headers_mut();
                headers.append(
                    header::SET_COOKIE,
                    HeaderValue::from_static("connect.sid=sid_v1; Path=/; HttpOnly"),
                );
                headers.append(
                    header::SET_COOKIE,
                    HeaderValue::from_static("XSRF-TOKEN=xsrf_v1; Path=/"),
                );
                resp
            }),
        )
        .route(
            "/api/v1/auth/logout",
            post(|State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let _ = st.inspect_cookie("/api/v1/auth/logout", &headers);
                st.logout_called.store(true, Ordering::SeqCst);
                Json(serde_json::json!({ "status": "ok" }))
            }),
        )
        .route(
            "/api/v1/status",
            get(|| async {
                Json(serde_json::json!({
                    "version": "3.1.0",
                    "commitTag": "v3.1.0",
                    "updateAvailable": false,
                    "commitsBehind": 0
                }))
            }),
        )
        .route(
            "/api/v1/settings/public",
            get(|| async {
                Json(serde_json::json!({
                    "initialized": true,
                    "applicationTitle": "MockSeerr",
                    "movie4kEnabled": true,
                    "series4kEnabled": true,
                    "partialRequestsEnabled": true,
                    "enableSpecialEpisodes": false
                }))
            }),
        )
        .route(
            "/api/v1/auth/me",
            get(move |State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let cookie = st.inspect_cookie("/api/v1/auth/me", &headers);
                if !cookie.contains("connect.sid=") {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                let expected_xsrf = st.current_xsrf.lock().unwrap().clone();
                let mut resp = Json(serde_json::json!({
                    "id": 42,
                    "jellyfinUsername": "sam",
                    "displayName": "Sam",
                    "email": "sam@example.com",
                    "jellyfinUserId": "jf-sam",
                    "permissions": full_perms
                }))
                .into_response();
                let h = resp.headers_mut();
                if expected_xsrf == "xsrf_v2" {
                    h.append(
                        header::SET_COOKIE,
                        HeaderValue::from_static("connect.sid=sid_v3; Path=/; HttpOnly"),
                    );
                    h.append(
                        header::SET_COOKIE,
                        HeaderValue::from_static("XSRF-TOKEN=xsrf_v2; Path=/"),
                    );
                } else if cookie.contains("connect.sid=sid_v1") {
                    h.append(
                        header::SET_COOKIE,
                        HeaderValue::from_static("connect.sid=sid_v2; Path=/; HttpOnly"),
                    );
                }
                resp
            }),
        )
        .route(
            "/api/v1/user/{id}/quota",
            get(|State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let cookie = st.inspect_cookie("/api/v1/user/quota", &headers);
                if !cookie.contains("connect.sid=") {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(serde_json::json!({
                    "movie": { "days": 7, "limit": 10, "used": 1, "remaining": 9, "restricted": false },
                    "tv": { "days": 7, "limit": 5, "used": 0, "remaining": 5, "restricted": false }
                }))
                .into_response()
            }),
        )
        .route(
            "/api/v1/discover/trending",
            get(|State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let cookie = st.inspect_cookie("/api/v1/discover/trending", &headers);
                if !cookie.contains("connect.sid=sid_v2") && !cookie.contains("connect.sid=sid_v3") {
                    return (StatusCode::UNAUTHORIZED, "expected rotated sid").into_response();
                }
                Json(serde_json::json!({
                    "page": 1,
                    "totalPages": 1,
                    "totalResults": 2,
                    "results": [
                        {
                            "id": 693134,
                            "mediaType": "movie",
                            "title": "Dune: Part Two",
                            "overview": "Paul Atreides unites with Chani and the Fremen.",
                            "releaseDate": "2024-02-27",
                            "voteAverage": 8.4,
                            "posterPath": "/dune2_poster.jpg",
                            "backdropPath": "/dune2_bg.jpg",
                            "mediaInfo": {
                                "status": 5,
                                "status4k": 1,
                                "jellyfinMediaId": "jf-item-dune2",
                                "jellyfinMediaId4k": "jf-item-dune2-4k"
                            }
                        },
                        {
                            "id": 95396,
                            "mediaType": "tv",
                            "name": "Severance",
                            "overview": "Mark leads a team of office workers whose memories have been surgically divided.",
                            "firstAirDate": "2022-02-17",
                            "voteAverage": 8.6,
                            "posterPath": "/severance_poster.jpg"
                        }
                    ]
                }))
                .into_response()
            }),
        )
        .route(
            "/api/v1/discover/movies",
            get(|State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let _ = st.inspect_cookie("/api/v1/discover/movies", &headers);
                Json(serde_json::json!({
                    "page": 1,
                    "totalPages": 1,
                    "totalResults": 1,
                    "results": [{
                        "id": 550,
                        "mediaType": "movie",
                        "title": "Fight Club",
                        "releaseDate": "1999-10-15",
                        "posterPath": "/fightclub.jpg"
                    }]
                }))
            }),
        )
        .route(
            "/api/v1/discover/tv",
            get(|State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let _ = st.inspect_cookie("/api/v1/discover/tv", &headers);
                Json(serde_json::json!({
                    "page": 1,
                    "totalPages": 1,
                    "totalResults": 1,
                    "results": [{
                        "id": 95396,
                        "mediaType": "tv",
                        "name": "Severance",
                        "firstAirDate": "2022-02-17",
                        "posterPath": "/severance_poster.jpg"
                    }]
                }))
            }),
        )
        .route(
            "/api/v1/discover/movies/upcoming",
            get(|State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let _ = st.inspect_cookie("/api/v1/discover/movies/upcoming", &headers);
                Json(serde_json::json!({
                    "page": 1,
                    "totalPages": 1,
                    "totalResults": 1,
                    "results": [{
                        "id": 777001,
                        "mediaType": "movie",
                        "title": "Project Hail Mary",
                        "releaseDate": "2026-03-20",
                        "posterPath": "/phm_poster.jpg"
                    }]
                }))
            }),
        )
        .route(
            "/api/v1/discover/tv/upcoming",
            get(|State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let _ = st.inspect_cookie("/api/v1/discover/tv/upcoming", &headers);
                Json(serde_json::json!({
                    "page": 1,
                    "totalPages": 1,
                    "totalResults": 1,
                    "results": [{
                        "id": 125988,
                        "mediaType": "tv",
                        "name": "Silo",
                        "firstAirDate": "2023-05-04",
                        "posterPath": "/silo_poster.jpg"
                    }]
                }))
            }),
        )
        .route(
            "/api/v1/search",
            get(
                |State(st): State<MockSeerrV3State>, headers: HeaderMap, uri: Uri| async move {
                    let _ = st.inspect_cookie("/api/v1/search", &headers);
                    let raw_query = uri.query().unwrap_or("").to_string();
                    st.recorded_search_queries.lock().unwrap().push(raw_query);
                    Json(serde_json::json!({
                        "page": 1,
                        "totalPages": 1,
                        "totalResults": 1,
                        "results": [{
                            "id": 693134,
                            "mediaType": "movie",
                            "title": "Dune: Part Two",
                            "releaseDate": "2024-02-27",
                            "posterPath": "/dune2_poster.jpg"
                        }]
                    }))
                },
            ),
        )
        .route(
            "/api/v1/movie/{id}",
            get(
                |State(st): State<MockSeerrV3State>, headers: HeaderMap, Path(id): Path<u64>| async move {
                    let _ = st.inspect_cookie("/api/v1/movie", &headers);
                    st.movie_detail_hits.fetch_add(1, Ordering::SeqCst);
                    match id {
                        693134 => Json(serde_json::json!({
                            "id": 693134,
                            "title": "Dune: Part Two",
                            "tagline": "Long live the fighters.",
                            "overview": "Paul Atreides unites with Chani and the Fremen.",
                            "releaseDate": "2024-02-27",
                            "runtime": 166,
                            "status": "Released",
                            "voteAverage": 8.4,
                            "genres": [{ "id": 878, "name": "Science Fiction" }],
                            "posterPath": "/dune2_poster.jpg",
                            "backdropPath": "/dune2_bg.jpg",
                            "credits": {
                                "cast": [{ "id": 1, "name": "Timothee Chalamet", "character": "Paul Atreides", "profilePath": "/tc.jpg" }]
                            },
                            "relatedVideos": [{ "site": "YouTube", "type": "Trailer", "key": "Way9Dexny3w" }],
                            "mediaInfo": {
                                "status": 5,
                                "status4k": 5,
                                "jellyfinMediaId": "jf-item-dune2",
                                "jellyfinMediaId4k": "jf-item-dune2-4k"
                            }
                        }))
                        .into_response(),
                        777001 => Json(serde_json::json!({
                            "id": 777001,
                            "title": "Project Hail Mary",
                            "overview": "Ryland Grace wakes up alone on a spacecraft.",
                            "releaseDate": "2026-03-20",
                            "runtime": 148,
                            "posterPath": "/phm_poster.jpg",
                            "mediaInfo": {
                                "status": 1,
                                "status4k": 5,
                                "jellyfinMediaId4k": "jf-only-4k-never-link"
                            }
                        }))
                        .into_response(),
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .route(
            "/api/v1/tv/{id}",
            get(
                |State(st): State<MockSeerrV3State>, headers: HeaderMap, Path(id): Path<u64>| async move {
                    let _ = st.inspect_cookie("/api/v1/tv", &headers);
                    st.tv_detail_hits.fetch_add(1, Ordering::SeqCst);
                    if id == 95396 {
                        Json(serde_json::json!({
                            "id": 95396,
                            "name": "Severance",
                            "overview": "Mark leads a team of office workers.",
                            "firstAirDate": "2022-02-17",
                            "numberOfSeasons": 2,
                            "numberOfEpisodes": 19,
                            "posterPath": "/severance_poster.jpg",
                            "backdropPath": "/severance_bg.jpg",
                            "seasons": [
                                { "seasonNumber": 1, "name": "Season 1", "episodeCount": 9, "airDate": "2022-02-18" },
                                { "seasonNumber": 2, "name": "Season 2", "episodeCount": 10, "airDate": "2025-01-17" }
                            ],
                            "mediaInfo": {
                                "status": 4,
                                "seasons": [
                                    { "seasonNumber": 1, "status": 5, "status4k": 1 },
                                    { "seasonNumber": 2, "status": 1, "status4k": 1 }
                                ]
                            }
                        }))
                        .into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                },
            ),
        )
        .route(
            "/api/v1/request/count",
            get(|State(st): State<MockSeerrV3State>, headers: HeaderMap| async move {
                let _ = st.inspect_cookie("/api/v1/request/count", &headers);
                let list = st.requests.lock().unwrap();
                let total = list.len() as u64;
                let pending = list.iter().filter(|r| r.status == 1).count() as u64;
                let approved = list.iter().filter(|r| r.status == 2).count() as u64;
                let declined = list.iter().filter(|r| r.status == 3).count() as u64;
                Json(serde_json::json!({
                    "total": total,
                    "pending": pending,
                    "approved": approved,
                    "processing": 0,
                    "available": 0,
                    "declined": declined,
                    "failed": 0,
                    "completed": 0
                }))
            }),
        )
        .route(
            "/api/v1/request",
            get(
                |State(st): State<MockSeerrV3State>,
                 headers: HeaderMap,
                 Query(params): Query<HashMap<String, String>>| async move {
                    let _ = st.inspect_cookie("/api/v1/request", &headers);
                    let filter = params.get("filter").map(String::as_str).unwrap_or("all");
                    let list = st.requests.lock().unwrap();
                    let results: Vec<serde_json::Value> = list
                        .iter()
                        .filter(|r| match filter {
                            "pending" => r.status == 1,
                            "approved" => r.status == 2,
                            "declined" => r.status == 3,
                            _ => true,
                        })
                        .map(MockSeerrV3State::record_to_json)
                        .collect();
                    let total = results.len() as u64;
                    Json(serde_json::json!({
                        "pageInfo": {
                            "pages": 1,
                            "pageSize": 20,
                            "results": total,
                            "page": 1
                        },
                        "results": results
                    }))
                },
            )
            .post(
                |State(st): State<MockSeerrV3State>,
                 headers: HeaderMap,
                 Json(body): Json<serde_json::Value>| async move {
                    let cookie = st.inspect_cookie("POST /api/v1/request", &headers);
                    if !cookie.contains("connect.sid=") {
                        return StatusCode::UNAUTHORIZED.into_response();
                    }
                    if let Err(resp) = st.check_mutation_xsrf("POST /api/v1/request", &headers, true)
                    {
                        return resp;
                    }
                    let media_type = body["mediaType"]
                        .as_str()
                        .unwrap_or("movie")
                        .to_string();
                    let tmdb_id = body["mediaId"].as_u64().unwrap_or(0);
                    let is_4k = body["is4k"].as_bool().unwrap_or(false);
                    let seasons: Vec<u32> = body
                        .get("seasons")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|x| x.as_u64().map(|n| n as u32))
                                .collect()
                        })
                        .unwrap_or_default();

                    let id = st.next_request_id.fetch_add(1, Ordering::SeqCst);
                    let rec = MockSeerrRecord {
                        id,
                        media_type,
                        tmdb_id,
                        is_4k,
                        seasons,
                        status: 1,
                    };
                    let out = MockSeerrV3State::record_to_json(&rec);
                    st.requests.lock().unwrap().push(rec);
                    (StatusCode::CREATED, Json(out)).into_response()
                },
            ),
        )
        .route(
            "/api/v1/request/{id}/approve",
            post(
                |State(st): State<MockSeerrV3State>,
                 headers: HeaderMap,
                 Path(id): Path<u64>| async move {
                    let _ = st.inspect_cookie("POST /api/v1/request/approve", &headers);
                    if let Err(resp) =
                        st.check_mutation_xsrf("POST /api/v1/request/approve", &headers, false)
                    {
                        return resp;
                    }
                    let mut list = st.requests.lock().unwrap();
                    let Some(rec) = list.iter_mut().find(|r| r.id == id) else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    rec.status = 2;
                    Json(MockSeerrV3State::record_to_json(rec)).into_response()
                },
            ),
        )
        .route(
            "/api/v1/request/{id}/decline",
            post(
                |State(st): State<MockSeerrV3State>,
                 headers: HeaderMap,
                 Path(id): Path<u64>| async move {
                    let _ = st.inspect_cookie("POST /api/v1/request/decline", &headers);
                    if let Err(resp) =
                        st.check_mutation_xsrf("POST /api/v1/request/decline", &headers, false)
                    {
                        return resp;
                    }
                    let mut list = st.requests.lock().unwrap();
                    let Some(rec) = list.iter_mut().find(|r| r.id == id) else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    rec.status = 3;
                    Json(MockSeerrV3State::record_to_json(rec)).into_response()
                },
            ),
        )
        .route(
            "/api/v1/request/{id}/retry",
            post(
                |State(st): State<MockSeerrV3State>,
                 headers: HeaderMap,
                 Path(id): Path<u64>| async move {
                    let _ = st.inspect_cookie("POST /api/v1/request/retry", &headers);
                    if let Err(resp) =
                        st.check_mutation_xsrf("POST /api/v1/request/retry", &headers, false)
                    {
                        return resp;
                    }
                    let mut list = st.requests.lock().unwrap();
                    let Some(rec) = list.iter_mut().find(|r| r.id == id) else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    rec.status = 2;
                    Json(MockSeerrV3State::record_to_json(rec)).into_response()
                },
            ),
        )
        .route(
            "/api/v1/request/{id}",
            delete(
                |State(st): State<MockSeerrV3State>,
                 headers: HeaderMap,
                 Path(id): Path<u64>| async move {
                    let _ = st.inspect_cookie("DELETE /api/v1/request", &headers);
                    if let Err(resp) =
                        st.check_mutation_xsrf("DELETE /api/v1/request", &headers, false)
                    {
                        return resp;
                    }
                    let mut list = st.requests.lock().unwrap();
                    let before = list.len();
                    list.retain(|r| r.id != id);
                    if list.len() == before {
                        StatusCode::NOT_FOUND.into_response()
                    } else {
                        StatusCode::NO_CONTENT.into_response()
                    }
                },
            ),
        )
        .with_state(st.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock seerr v3");
    let addr = listener.local_addr().expect("mock seerr v3 addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve mock seerr v3");
    });
    (format!("http://{addr}"), st)
}

#[tokio::test]
async fn live_mock_seerr_v3_full_lifecycle_4k_cookie_rotation_and_xsrf() {
    let jf_url = spawn_mock_jellyfin(vec!["jf-item-dune2".to_string()]).await;
    let (seerr_url, mock) = spawn_mock_seerr_v3().await;

    let srv = spawn_server(false, |c| {
        c.jellyfin_url = Some(jf_url);
        c.jellyseerr_url = Some(seerr_url);
    })
    .await;
    let client = http_client();

    // 1. Login triggers Jellyfin auth + Seerr SSO (sid_v1, xsrf_v1)
    let (cookie, session) = login_user(&client, &srv, "sam", "pw").await;
    assert!(session.seerr.connected);

    // 2. Bootstrap calls /api/v1/auth/me (rotating sid_v1 -> sid_v2), /status, /settings/public, /quota, /request/count
    let boot: RequestBootstrapResponse = client
        .get(srv.url(requests_paths::bootstrap()))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET bootstrap")
        .json()
        .await
        .expect("parse bootstrap");
    assert_eq!(boot.seerr_user_id, Some(42));
    assert_eq!(boot.features.version.as_deref(), Some("3.1.0"));
    assert!(boot.features.movie_4k_enabled);
    assert!(boot.features.series_4k_enabled);
    assert!(boot.features.partial_requests_enabled);
    assert!(boot.capabilities.is_admin);
    assert!(boot.capabilities.can_request_4k_movie);
    assert!(boot.capabilities.can_manage_requests);
    assert_eq!(boot.quota.as_ref().and_then(|q| q.movie.limit), Some(10));

    // 3. Discover Home verifies rotated sid_v2 was persisted & sent
    let home: RequestsDiscoverHome = client
        .get(srv.url(requests_paths::discover_home()))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET discover_home")
        .json()
        .await
        .expect("parse discover_home");
    assert_eq!(home.trending.len(), 2);
    assert_eq!(home.popular_movies.len(), 1);
    assert_eq!(home.popular_tv.len(), 1);
    assert_eq!(home.upcoming_movies.len(), 1);
    assert_eq!(home.upcoming_tv.len(), 1);

    // 4. Search asserts %20 space encoding (NOT +!) on upstream /api/v1/search
    let search_resp: RequestsPagedTitles = client
        .get(srv.url(&requests_paths::search("dune%20part%20two", 1)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET search")
        .json()
        .await
        .expect("parse search");
    assert_eq!(search_resp.results.len(), 1);
    let raw_queries = mock.recorded_search_queries.lock().unwrap().clone();
    assert!(
        raw_queries
            .iter()
            .any(|q| q.contains("query=dune%20part%20two") && !q.contains('+')),
        "Seerr search must percent-encode spaces as %20, not +; recorded: {raw_queries:?}"
    );

    // 5. Title detail verifies Jellyfin watch_item_id and that jellyfinMediaId4k is NEVER auto-linked
    let dune_detail: RequestTitleDetail = client
        .get(srv.url(&requests_paths::title_detail(
            RequestMediaKind::Movie,
            693134,
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET dune detail")
        .json()
        .await
        .expect("parse dune detail");
    assert_eq!(dune_detail.watch_item_id.as_deref(), Some("jf-item-dune2"));
    assert_eq!(
        dune_detail.trailer_url.as_deref(),
        Some("https://www.youtube.com/watch?v=Way9Dexny3w")
    );

    let phm_detail: RequestTitleDetail = client
        .get(srv.url(&requests_paths::title_detail(
            RequestMediaKind::Movie,
            777001,
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET phm detail")
        .json()
        .await
        .expect("parse phm detail");
    assert!(
        phm_detail.watch_item_id.is_none(),
        "jellyfinMediaId4k must never be auto-linked as watch_item_id"
    );

    // 6. First mutation triggers 1-shot CSRF 403 prime retry (xsrf_v1 -> /auth/me -> sid_v3 + xsrf_v2 -> retry succeeds!)
    let std_movie_resp = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Movie,
            tmdb_id: 777001,
            seasons: None,
            is_4k: false,
        })
        .send()
        .await
        .expect("POST std movie request");
    assert!(
        std_movie_resp.status() == StatusCode::OK || std_movie_resp.status() == StatusCode::CREATED,
        "1-shot CSRF prime retry should succeed, got {}",
        std_movie_resp.status()
    );
    let std_req: RequestSummary = std_movie_resp.json().await.expect("parse std_req");
    assert!(!std_req.is_4k);
    assert!(
        mock.csrf_primed_after_reject.load(Ordering::SeqCst),
        "expected 1-shot CSRF prime retry to re-issue mutation with fresh X-XSRF-TOKEN"
    );

    // 7. Create 4K movie request and TV season request using rotated sid_v3 + xsrf_v2
    let movie_4k_req: RequestSummary = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Movie,
            tmdb_id: 777001,
            seasons: None,
            is_4k: true,
        })
        .send()
        .await
        .expect("POST 4K movie request")
        .json()
        .await
        .expect("parse 4K movie request");
    assert!(movie_4k_req.is_4k);

    let tv_req: RequestSummary = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Tv,
            tmdb_id: 95396,
            seasons: Some(RequestSeasonsSelection::Numbers(vec![2])),
            is_4k: false,
        })
        .send()
        .await
        .expect("POST TV season request")
        .json()
        .await
        .expect("parse TV season request");
    assert_eq!(tv_req.seasons, vec![2]);

    // 8. GET /api/hub/requests/mine hydrates titles & posters from /api/v1/movie/{id} and /api/v1/tv/{id}
    //    Invalidate the static title cache first so /mine must call upstream movie & TV endpoints.
    srv.state
        .requests
        .invalidate_title(RequestMediaKind::Movie, 777001);
    srv.state
        .requests
        .invalidate_title(RequestMediaKind::Tv, 95396);
    let movie_hits_before = mock.movie_detail_hits.load(Ordering::SeqCst);
    let tv_hits_before = mock.tv_detail_hits.load(Ordering::SeqCst);
    let mine: RequestsListResponse = client
        .get(srv.url(&requests_paths::my_requests(RequestsFilter::All, 1)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET mine")
        .json()
        .await
        .expect("parse mine");
    assert_eq!(mine.results.len(), 3);
    let hydrated_movie = mine
        .results
        .iter()
        .find(|r| r.id == std_req.id)
        .expect("movie in mine");
    assert_eq!(hydrated_movie.title, "Project Hail Mary");
    assert!(
        hydrated_movie.poster_url.as_deref().is_some_and(|u| u
            .starts_with("/api/hub/requests/image/")
            && u.ends_with("/phm_poster.jpg")),
        "expected server-hydrated movie poster_url, got {:?}",
        hydrated_movie.poster_url
    );
    let hydrated_tv = mine
        .results
        .iter()
        .find(|r| r.id == tv_req.id)
        .expect("tv in mine");
    assert_eq!(hydrated_tv.title, "Severance");
    assert!(
        hydrated_tv
            .poster_url
            .as_deref()
            .is_some_and(|u| u.starts_with("/api/hub/requests/image/")
                && u.ends_with("/severance_poster.jpg")),
        "expected server-hydrated TV poster_url, got {:?}",
        hydrated_tv.poster_url
    );
    assert!(
        mock.movie_detail_hits.load(Ordering::SeqCst) > movie_hits_before,
        "GET /mine must hydrate movie metadata from /api/v1/movie/{{id}}"
    );
    assert!(
        mock.tv_detail_hits.load(Ordering::SeqCst) > tv_hits_before,
        "GET /mine must hydrate TV metadata from /api/v1/tv/{{id}}"
    );

    // 9. Approve, decline, and delete requests (all echoing X-XSRF-TOKEN)
    let approved: RequestSummary = client
        .post(srv.url(&requests_paths::approve_request(tv_req.id)))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("POST approve")
        .json()
        .await
        .expect("parse approve");
    assert_eq!(approved.status, MediaRequestStatus::Approved);

    let declined: RequestSummary = client
        .post(srv.url(&requests_paths::decline_request(movie_4k_req.id)))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("POST decline")
        .json()
        .await
        .expect("parse decline");
    assert_eq!(declined.status, MediaRequestStatus::Declined);

    let del_resp = client
        .delete(srv.url(&requests_paths::delete_request(std_req.id)))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("DELETE request");
    assert_eq!(del_resp.status(), StatusCode::OK);

    // 10. Disconnect calls upstream POST /api/v1/auth/logout
    let disc_resp = client
        .post(srv.url("/api/hub/seerr/disconnect"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .send()
        .await
        .expect("POST disconnect");
    assert_eq!(disc_resp.status(), StatusCode::OK);
    assert!(
        mock.logout_called.load(Ordering::SeqCst),
        "disconnect must invoke upstream POST /api/v1/auth/logout"
    );

    // 11. Security invariants across the entire run
    assert!(
        !mock.leaked_mchub_cookie.load(Ordering::SeqCst),
        "McHub must NEVER send mchub_session cookie upstream to Seerr"
    );
    let recorded_cookies = mock.recorded_cookies.lock().unwrap().clone();
    assert!(
        recorded_cookies
            .iter()
            .any(|(p, c)| p == "/api/v1/discover/trending" && c.contains("connect.sid=sid_v2")),
        "rotated sid_v2 must be persisted and sent on subsequent requests"
    );
    assert!(
        recorded_cookies
            .iter()
            .any(|(p, c)| p == "DELETE /api/v1/request" && c.contains("connect.sid=sid_v3")),
        "rotated sid_v3 after CSRF prime must be persisted and sent on subsequent requests"
    );
    let recorded_xsrf = mock.recorded_xsrf.lock().unwrap().clone();
    assert!(
        recorded_xsrf
            .iter()
            .any(|(p, t)| p == "POST /api/v1/request" && t.as_deref() == Some("xsrf_v1")),
        "initial mutation must echo xsrf_v1"
    );
    assert!(
        recorded_xsrf
            .iter()
            .any(|(p, t)| p == "DELETE /api/v1/request" && t.as_deref() == Some("xsrf_v2")),
        "subsequent mutations must echo refreshed xsrf_v2"
    );
}

// ============================================================================
// Test 3: 401 Expiry vs 403 Permission Disambiguation (Never Logs Out of McHub)
// ============================================================================

#[derive(Clone)]
struct DisambiguationMockState {
    discover_status: Arc<AtomicU16>,
    me_status: Arc<AtomicU16>,
    create_status: Arc<AtomicU16>,
    create_message: Arc<Mutex<String>>,
}

async fn spawn_disambiguation_seerr() -> (String, DisambiguationMockState) {
    let st = DisambiguationMockState {
        discover_status: Arc::new(AtomicU16::new(200)),
        me_status: Arc::new(AtomicU16::new(200)),
        create_status: Arc::new(AtomicU16::new(201)),
        create_message: Arc::new(Mutex::new(String::new())),
    };

    let app = Router::new()
        .route(
            "/api/v1/auth/jellyfin",
            post(|| async {
                let mut resp = Json(serde_json::json!({
                    "id": 42,
                    "jellyfinUsername": "sam",
                    "email": "sam@example.com",
                    "permissions": seerr_perm::REQUEST
                }))
                .into_response();
                resp.headers_mut().append(
                    header::SET_COOKIE,
                    HeaderValue::from_static("connect.sid=disambig_sid; Path=/; HttpOnly"),
                );
                resp.headers_mut().append(
                    header::SET_COOKIE,
                    HeaderValue::from_static("XSRF-TOKEN=disambig_xsrf; Path=/"),
                );
                resp
            }),
        )
        .route(
            "/api/v1/auth/me",
            get(|State(st): State<DisambiguationMockState>| async move {
                let code = st.me_status.load(Ordering::SeqCst);
                if code != 200 {
                    return (
                        StatusCode::from_u16(code).unwrap_or(StatusCode::UNAUTHORIZED),
                        Json(serde_json::json!({ "message": "Session expired" })),
                    )
                        .into_response();
                }
                Json(serde_json::json!({
                    "id": 42,
                    "jellyfinUsername": "sam",
                    "email": "sam@example.com",
                    "permissions": seerr_perm::REQUEST
                }))
                .into_response()
            }),
        )
        .route(
            "/api/v1/discover/trending",
            get(|State(st): State<DisambiguationMockState>| async move {
                let code = st.discover_status.load(Ordering::SeqCst);
                if code != 200 {
                    return (
                        StatusCode::from_u16(code).unwrap_or(StatusCode::UNAUTHORIZED),
                        Json(serde_json::json!({ "message": "Unauthorized" })),
                    )
                        .into_response();
                }
                Json(serde_json::json!({
                    "page": 1,
                    "totalPages": 1,
                    "totalResults": 0,
                    "results": []
                }))
                .into_response()
            }),
        )
        .route(
            "/api/v1/request",
            post(|State(st): State<DisambiguationMockState>| async move {
                let code = st.create_status.load(Ordering::SeqCst);
                let msg = st.create_message.lock().unwrap().clone();
                if code != 201 && code != 200 {
                    return (
                        StatusCode::from_u16(code).unwrap_or(StatusCode::FORBIDDEN),
                        Json(serde_json::json!({ "message": msg })),
                    )
                        .into_response();
                }
                (
                    StatusCode::CREATED,
                    Json(serde_json::json!({
                        "id": 1,
                        "status": 1,
                        "type": "movie",
                        "is4k": false,
                        "media": { "tmdbId": 550, "mediaType": "movie", "status": 2 }
                    })),
                )
                    .into_response()
            }),
        )
        .with_state(st.clone());

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind disambiguation mock");
    let addr = listener.local_addr().expect("disambig addr");
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("serve disambiguation mock");
    });
    (format!("http://{addr}"), st)
}

#[tokio::test]
async fn seerr_401_expiry_vs_403_permission_disambiguation_never_logs_out_mchub() {
    let jf_url = spawn_mock_jellyfin(vec![]).await;
    let (seerr_url, mock) = spawn_disambiguation_seerr().await;

    let srv = spawn_server(false, |c| {
        c.jellyfin_url = Some(jf_url.clone());
        c.jellyseerr_url = Some(seerr_url);
    })
    .await;
    let client = http_client();
    let (cookie, session) = login_user(&client, &srv, "sam", "pw").await;
    assert!(session.seerr.connected);

    // 1. Upstream 401 on /api/v1/discover/trending -> HTTP 428 seerr_session_expired,
    //    Seerr cookies cleared, McHub /api/hub/auth/me STILL 200!
    mock.discover_status.store(401, Ordering::SeqCst);
    let exp_resp = client
        .get(srv.url(&requests_paths::discover_section(
            DiscoverSection::Trending,
            1,
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET trending with upstream 401");
    assert_eq!(exp_resp.status(), StatusCode::PRECONDITION_REQUIRED);
    let exp_err: ApiErrorResponse = exp_resp.json().await.expect("parse 428 error");
    assert_eq!(exp_err.code, "seerr_session_expired");

    let status_after_401: SeerrStatus = client
        .get(srv.url("/api/hub/seerr/status"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET seerr status after 401")
        .json()
        .await
        .expect("parse seerr status");
    assert!(
        !status_after_401.connected,
        "expired Seerr cookies must be cleared"
    );

    let me_still_ok = client
        .get(srv.url("/api/hub/auth/me"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET /api/hub/auth/me");
    assert_eq!(
        me_still_ok.status(),
        StatusCode::OK,
        "Seerr 401 must NEVER log the user out of McHub"
    );

    // Reconnect Seerr for the 403 disambiguation checks
    mock.discover_status.store(200, Ordering::SeqCst);
    mock.me_status.store(200, Ordering::SeqCst);
    let reconnect = client
        .post(srv.url("/api/hub/seerr/connect"))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SeerrConnectRequest {
            username: "sam".to_string(),
            password: "pw".to_string(),
            auth_type: SeerrAuthType::Jellyfin,
        })
        .send()
        .await
        .expect("reconnect seerr");
    assert_eq!(reconnect.status(), StatusCode::OK);

    // 2. Upstream 403 on action while /api/v1/auth/me STILL returns 200 -> 403 seerr_forbidden,
    //    AND Seerr cookies are PRESERVED!
    mock.create_status.store(403, Ordering::SeqCst);
    *mock.create_message.lock().unwrap() = "You do not have permission to request 4K".to_string();
    let forbid_resp = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Movie,
            tmdb_id: 550,
            seasons: None,
            is_4k: true,
        })
        .send()
        .await
        .expect("POST forbidden request");
    assert_eq!(forbid_resp.status(), StatusCode::FORBIDDEN);
    let forbid_err: ApiErrorResponse = forbid_resp.json().await.expect("parse 403 forbidden");
    assert_eq!(forbid_err.code, "seerr_forbidden");

    let status_preserved: SeerrStatus = client
        .get(srv.url("/api/hub/seerr/status"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("GET seerr status after permission 403")
        .json()
        .await
        .expect("parse status");
    assert!(
        status_preserved.connected,
        "permission 403 must PRESERVE the user's Seerr cookies"
    );

    // 3. Upstream 403 with quota error -> 403 seerr_quota_exceeded (cookies still preserved)
    *mock.create_message.lock().unwrap() = "Movie request quota limit exceeded".to_string();
    let quota_resp = client
        .post(srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Movie,
            tmdb_id: 550,
            seasons: None,
            is_4k: false,
        })
        .send()
        .await
        .expect("POST quota exceeded request");
    assert_eq!(quota_resp.status(), StatusCode::FORBIDDEN);
    let quota_err: ApiErrorResponse = quota_resp.json().await.expect("parse quota error");
    assert_eq!(quota_err.code, "seerr_quota_exceeded");

    // 4. Upstream 403 on action AND /api/v1/auth/me ALSO returns 401 (or 403) ->
    //    clears Seerr cookies and returns HTTP 428 seerr_session_expired (McHub session stays 200!)
    for probe_code in [401u16, 403u16] {
        // Ensure connected before each probe case
        mock.me_status.store(200, Ordering::SeqCst);
        let rc = client
            .post(srv.url("/api/hub/seerr/connect"))
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&SeerrConnectRequest {
                username: "sam".to_string(),
                password: "pw".to_string(),
                auth_type: SeerrAuthType::Jellyfin,
            })
            .send()
            .await
            .expect("reconnect for expired-403 probe");
        assert_eq!(rc.status(), StatusCode::OK);

        mock.create_status.store(403, Ordering::SeqCst);
        *mock.create_message.lock().unwrap() = "Forbidden".to_string();
        mock.me_status.store(probe_code, Ordering::SeqCst);

        let expired_403 = client
            .post(srv.url(requests_paths::create_request()))
            .header(header::COOKIE, &cookie)
            .header(header::ORIGIN, &srv.origin)
            .json(&CreateMediaRequestBody {
                media_type: RequestMediaKind::Movie,
                tmdb_id: 550,
                seasons: None,
                is_4k: false,
            })
            .send()
            .await
            .expect("POST action 403 + /auth/me rejected");
        assert_eq!(
            expired_403.status(),
            StatusCode::PRECONDITION_REQUIRED,
            "403 action + /auth/me {probe_code} must return 428"
        );
        let err_body: ApiErrorResponse = expired_403.json().await.expect("parse 428");
        assert_eq!(err_body.code, "seerr_session_expired");

        let st_cleared: SeerrStatus = client
            .get(srv.url("/api/hub/seerr/status"))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .expect("GET seerr status after 403+probe")
            .json()
            .await
            .expect("parse status");
        assert!(!st_cleared.connected, "cookies must be cleared");

        let mchub_me = client
            .get(srv.url("/api/hub/auth/me"))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .expect("GET /api/hub/auth/me");
        assert_eq!(mchub_me.status(), StatusCode::OK);
    }

    // 5. Internal JELLYSEERR_URL NEVER leaks in error bodies when Seerr is unreachable
    let srv_down = spawn_server(false, |c| {
        c.jellyfin_url = Some(jf_url);
        c.jellyseerr_url = Some("http://127.0.0.1:1/internal-secret-seerr-upstream".to_string());
    })
    .await;
    let (cookie_down, _) = login_user(&client, &srv_down, "sam", "pw").await;
    let raw_tok = cookie_down.strip_prefix("mchub_session=").unwrap();
    let tok_hash = Crypto::hash_token(raw_tok);
    let enc = srv_down
        .state
        .crypto
        .encrypt_str("connect.sid=seeded")
        .unwrap();
    srv_down
        .state
        .db
        .update_session_seerr(&tok_hash, Some(&enc), Some("sam"), None, None)
        .unwrap();

    let down_resp = client
        .get(srv_down.url(&requests_paths::discover_section(
            DiscoverSection::Trending,
            1,
        )))
        .header(header::COOKIE, &cookie_down)
        .send()
        .await
        .expect("GET trending against unreachable seerr");
    assert_eq!(down_resp.status(), StatusCode::BAD_GATEWAY);
    let down_text = down_resp.text().await.expect("read down body");
    assert!(
        !down_text.contains("internal-secret-seerr-upstream") && !down_text.contains("127.0.0.1:1"),
        "internal JELLYSEERR_URL must never leak in error body: {down_text}"
    );
}

// ============================================================================
// Test 4: TMDB Image Proxy Hardening
// ============================================================================

#[tokio::test]
async fn tmdb_image_proxy_hardening() {
    // Minimal valid JPEG SOI + APP0 header + EOI bytes
    const VALID_JPEG: &[u8] = &[
        0xFF, 0xD8, 0xFF, 0xE0, 0x00, 0x10, b'J', b'F', b'I', b'F', 0x00, 0x01, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x01, 0x00, 0x00, 0xFF, 0xD9,
    ];

    let mock_upstream = Router::new().route(
        "/imageproxy/tmdb/t/p/{size}/{file}",
        get(|Path((_size, file)): Path<(String, String)>| async move {
            match file.as_str() {
                "valid_poster.jpg" => (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "image/jpeg")],
                    VALID_JPEG.to_vec(),
                )
                    .into_response(),
                "svg_payload.jpg" => (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "image/svg+xml")],
                    b"<svg xmlns=\"http://www.w3.org/2000/svg\"><script>alert(1)</script></svg>"
                        .to_vec(),
                )
                    .into_response(),
                "fake_jpeg_html.jpg" => (
                    StatusCode::OK,
                    [(header::CONTENT_TYPE, "image/jpeg")],
                    b"<html><body><script>alert(1)</script></body></html>".to_vec(),
                )
                    .into_response(),
                "oversized.jpg" => {
                    let mut huge = vec![0xFF, 0xD8, 0xFF, 0xE0];
                    huge.resize(MAX_TMDB_IMAGE_BYTES + 16 * 1024, 0x00);
                    (StatusCode::OK, [(header::CONTENT_TYPE, "image/jpeg")], huge).into_response()
                }
                _ => StatusCode::NOT_FOUND.into_response(),
            }
        }),
    );

    let img_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind mock image upstream");
    let img_addr = img_listener.local_addr().expect("mock img addr");
    tokio::spawn(async move {
        axum::serve(img_listener, mock_upstream)
            .await
            .expect("serve mock image upstream");
    });

    let jf_url = spawn_mock_jellyfin(vec![]).await;
    let srv = spawn_server(false, |c| {
        c.jellyfin_url = Some(jf_url);
        c.jellyseerr_url = Some(format!("http://{img_addr}"));
        c.requests_image_via_seerr = true;
    })
    .await;
    let client = http_client();

    // 1. Unauthenticated request returns 401
    let unauth = client
        .get(srv.url(&requests_paths::image("w342", "valid_poster.jpg")))
        .send()
        .await
        .expect("unauth image request");
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let (cookie, _) = login_user(&client, &srv, "sam", "pw").await;

    // 2. Invalid sizes return 400
    for bad_size in ["original", "..%2fw342", "w999"] {
        let resp = client
            .get(srv.url(&format!(
                "/api/hub/requests/image/{bad_size}/valid_poster.jpg"
            )))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .expect("invalid size request");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "size '{bad_size}' must return 400"
        );
    }

    // 3. Invalid filenames return 400
    for bad_file in [
        "..%2fetc.jpg",
        "logo.svg",
        "a%2eb.jpg",
        "a%252eb.jpg",
        "a%2fb.jpg",
        "evil.html",
    ] {
        let resp = client
            .get(srv.url(&format!("/api/hub/requests/image/w342/{bad_file}")))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .expect("invalid filename request");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "filename '{bad_file}' must return 400"
        );
    }

    // 4. Valid JPEG magic bytes return 200 with strict hardening headers
    let ok_resp = client
        .get(srv.url(&requests_paths::image("w342", "valid_poster.jpg")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("valid JPEG request");
    assert_eq!(ok_resp.status(), StatusCode::OK);
    assert_eq!(
        ok_resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("image/jpeg")
    );
    assert_eq!(
        ok_resp
            .headers()
            .get("cross-origin-resource-policy")
            .and_then(|v| v.to_str().ok()),
        Some("same-origin")
    );
    assert_eq!(
        ok_resp
            .headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .and_then(|v| v.to_str().ok()),
        Some("nosniff")
    );
    assert_eq!(
        ok_resp
            .headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("private, max-age=604800, immutable")
    );
    let body_bytes = ok_resp.bytes().await.expect("read valid JPEG bytes");
    assert_eq!(body_bytes.as_ref(), VALID_JPEG);

    // 5. SVG payload and fake image/jpeg header with HTML body are REJECTED (502)
    for hostile_file in ["svg_payload.jpg", "fake_jpeg_html.jpg"] {
        let resp = client
            .get(srv.url(&requests_paths::image("w342", hostile_file)))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .expect("hostile image request");
        assert_eq!(
            resp.status(),
            StatusCode::BAD_GATEWAY,
            "hostile image '{hostile_file}' must be rejected with 502"
        );
    }

    // 6. Payload > 4 MiB is REJECTED (413)
    let huge_resp = client
        .get(srv.url(&requests_paths::image("w342", "oversized.jpg")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .expect("oversized image request");
    assert_eq!(
        huge_resp.status(),
        StatusCode::PAYLOAD_TOO_LARGE,
        "image > 4 MiB must be rejected with 413"
    );
}

// ============================================================================
// Test 5: Webhook seerr_user_links + Deep Link + No Display-Name Collision
// ============================================================================

#[tokio::test]
async fn seerr_webhook_uses_seerr_user_links_deep_link_and_avoids_display_name_collision() {
    let mock_seerr = Router::new()
        .route(
            "/api/v1/auth/jellyfin",
            post(|Json(body): Json<serde_json::Value>| async move {
                let uname = body["username"].as_str().unwrap_or("");
                if !uname.eq_ignore_ascii_case("alex") {
                    return (
                        StatusCode::UNAUTHORIZED,
                        Json(serde_json::json!({ "message": "Invalid credentials" })),
                    )
                        .into_response();
                }
                let mut resp = Json(serde_json::json!({
                    "id": 77,
                    "jellyfinUsername": "alex",
                    "email": "alex.linked@example.com"
                }))
                .into_response();
                resp.headers_mut().insert(
                    header::SET_COOKIE,
                    HeaderValue::from_static("connect.sid=alex_link_sid; Path=/; HttpOnly"),
                );
                resp
            }),
        )
        .route(
            "/api/v1/auth/me",
            get(|headers: HeaderMap| async move {
                let cookie = headers
                    .get(header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if !cookie.contains("connect.sid=alex_link_sid") {
                    return StatusCode::UNAUTHORIZED.into_response();
                }
                Json(serde_json::json!({
                    "id": 77,
                    "jellyfinUsername": "alex",
                    "displayName": "Alex Linked",
                    "email": "alex.linked@example.com",
                    "jellyfinUserId": "demo-alex",
                    "permissions": seerr_perm::REQUEST
                }))
                .into_response()
            }),
        );

    let seerr_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind webhook mock seerr");
    let seerr_addr = seerr_listener.local_addr().expect("webhook seerr addr");
    tokio::spawn(async move {
        axum::serve(seerr_listener, mock_seerr)
            .await
            .expect("serve webhook mock seerr");
    });

    let srv = spawn_server(true, |c| {
        c.jellyseerr_url = Some(format!("http://{seerr_addr}"));
        c.seerr_webhook_secret = Some("seerr-hook-secret-xyz".to_string());
    })
    .await;
    let client = http_client();

    let (alex_cookie, _) = login_user(&client, &srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &srv, "sam", "demo").await;

    // Connect alex to mock Seerr -> populates seerr_user_links (seerr_user_id=77, username="alex", email="alex.linked@example.com")
    let conn_resp = client
        .post(srv.url("/api/hub/seerr/connect"))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &srv.origin)
        .json(&SeerrConnectRequest {
            username: "alex".to_string(),
            password: "demo".to_string(),
            auth_type: SeerrAuthType::Jellyfin,
        })
        .send()
        .await
        .expect("connect alex seerr");
    assert_eq!(conn_resp.status(), StatusCode::OK);

    // Confirm seerr_user_links was populated for demo-alex (and NOT for demo-sam)
    assert_eq!(
        srv.state
            .db
            .find_user_id_by_seerr_link(Some(77), None, None)
            .expect("lookup seerr link")
            .as_deref(),
        Some("demo-alex"),
        "connect must populate seerr_user_links for alex"
    );

    let mut alex_ws = connect_ws(&srv, &alex_cookie).await;

    // 1. Send signed Seerr webhook with media { media_type: "movie", tmdbId: "693134" } and
    //    request { request_id: "7", requestedBy_username: "alex" }
    let hook_resp = client
        .post(srv.url("/api/hub/webhooks/seerr"))
        .header("X-McHub-Secret", "seerr-hook-secret-xyz")
        .json(&serde_json::json!({
            "notification_type": "MEDIA_AVAILABLE",
            "subject": "Dune: Part Two is now available",
            "message": "Ready to watch on Jellyfin",
            "media": {
                "media_type": "movie",
                "tmdbId": "693134"
            },
            "request": {
                "request_id": "7",
                "requestedBy_username": "alex"
            }
        }))
        .send()
        .await
        .expect("POST seerr webhook");
    assert_eq!(hook_resp.status(), StatusCode::OK);

    // Verify alex receives WS notification with deep link /requests/movie/693134
    let ev = wait_for_ws_event(&mut alex_ws, |e| {
        matches!(
            e,
            WsServerEvent::NotificationCreated { notification }
                if notification.kind == NotificationKind::SeerrAvailable
                    && notification.link_path == "/requests/movie/693134"
        )
    })
    .await;
    assert!(matches!(ev, WsServerEvent::NotificationCreated { .. }));

    // Also verify persisted notification for alex
    let alex_notifs: NotificationsResponse = client
        .get(srv.url("/api/hub/notifications"))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET alex notifications")
        .json()
        .await
        .expect("parse alex notifications");
    assert!(
        alex_notifs.notifications.iter().any(|n| {
            n.kind == NotificationKind::SeerrAvailable && n.link_path == "/requests/movie/693134"
        }),
        "alex must receive Seerr notification deep-linked to /requests/movie/693134"
    );

    // 2. Webhook targeting only a display name ("Sam Chen" instead of username "sam") must NOT
    //    mis-deliver to sam via display-name collision.
    let display_collision_resp = client
        .post(srv.url("/api/hub/webhooks/seerr"))
        .header("X-McHub-Secret", "seerr-hook-secret-xyz")
        .json(&serde_json::json!({
            "notification_type": "MEDIA_APPROVED",
            "subject": "Severance approved",
            "media": {
                "media_type": "tv",
                "tmdbId": "95396"
            },
            "request": {
                "request_id": "8",
                "requestedBy_username": "Sam Chen"
            }
        }))
        .send()
        .await
        .expect("POST display-name webhook");
    assert_eq!(display_collision_resp.status(), StatusCode::OK);

    let sam_notifs: NotificationsResponse = client
        .get(srv.url("/api/hub/notifications"))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("GET sam notifications")
        .json()
        .await
        .expect("parse sam notifications");
    assert!(
        !sam_notifs
            .notifications
            .iter()
            .any(|n| n.link_path == "/requests/tv/95396"),
        "webhook must not match users by display_name collision"
    );
}

// ============================================================================
// Test 6: Proxy Teardown & Strict CSP Regression
// ============================================================================

#[tokio::test]
async fn proxy_teardown_and_strict_csp_regression() {
    let unexpected_hits = Arc::new(AtomicUsize::new(0));
    let hits_root = Arc::clone(&unexpected_hits);
    let hits_any = Arc::clone(&unexpected_hits);

    let mock_seerr = Router::new()
        .route(
            "/api/v1/auth/jellyfin",
            post(|| async {
                let mut resp = Json(serde_json::json!({
                    "id": 1,
                    "jellyfinUsername": "alex",
                    "email": "alex@example.com"
                }))
                .into_response();
                resp.headers_mut().insert(
                    header::SET_COOKIE,
                    HeaderValue::from_static("connect.sid=teardown_sid; Path=/; HttpOnly"),
                );
                resp
            }),
        )
        .route(
            "/api/v1/auth/me",
            get(|| async {
                Json(serde_json::json!({
                    "id": 1,
                    "jellyfinUsername": "alex",
                    "email": "alex@example.com",
                    "permissions": seerr_perm::REQUEST
                }))
            }),
        )
        .route(
            "/",
            any(move || {
                let hits = Arc::clone(&hits_root);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, "unexpected root hit")
                }
            }),
        )
        .route(
            "/{*path}",
            any(move || {
                let hits = Arc::clone(&hits_any);
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    (StatusCode::OK, "unexpected subpath hit")
                }
            }),
        );

    let seerr_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind teardown mock seerr");
    let seerr_addr = seerr_listener.local_addr().expect("teardown seerr addr");
    tokio::spawn(async move {
        axum::serve(seerr_listener, mock_seerr)
            .await
            .expect("serve teardown mock seerr");
    });

    let srv = spawn_server(true, |c| {
        c.jellyseerr_url = Some(format!("http://{seerr_addr}"));
    })
    .await;
    let client = http_client();
    let (cookie, _) = login_user(&client, &srv, "alex", "demo").await;

    let removed_routes = [
        "/seerr-proxy/",
        "/seerr-proxy/discover",
        "/_next/static/chunk.js",
        "/api/v1/settings/main",
        "/imageproxy/foo",
        "/avatarproxy/bar",
        "/images/x.png",
    ];

    for path in removed_routes {
        // Authenticated probe
        let resp = client
            .get(srv.url(path))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap_or_else(|e| panic!("GET {path} failed: {e}"));
        assert_strict_csp_headers(&resp, &format!("authenticated {path}"));
        let body = resp.text().await.expect("read body");
        assert!(
            !body.contains("unexpected root hit") && !body.contains("unexpected subpath hit"),
            "removed route {path} must not proxy to Seerr"
        );

        // Unauthenticated probe
        let unauth_resp = client
            .get(srv.url(path))
            .send()
            .await
            .unwrap_or_else(|e| panic!("unauth GET {path} failed: {e}"));
        assert_strict_csp_headers(&unauth_resp, &format!("unauthenticated {path}"));
    }

    assert_eq!(
        unexpected_hits.load(Ordering::SeqCst),
        0,
        "mock Seerr must receive ZERO hits for any removed reverse-proxy or passthrough route"
    );
}

// ============================================================================
// Test 7: Title Detail Requester Privacy Filtering (S-01 / S-02 / S-03)
// ============================================================================

#[tokio::test]
async fn title_detail_filters_other_users_requests_for_non_managers_in_demo_and_live_seerr() {
    let client = http_client();

    // ---- Part A: Demo Mode (Severance 95396 has Sam's seeded request 107; Alex adds S3) ----
    let demo_srv = spawn_server(true, |_| {}).await;
    let (alex_cookie, _) = login_user(&client, &demo_srv, "alex", "demo").await;
    let (sam_cookie, _) = login_user(&client, &demo_srv, "sam", "demo").await;
    let (admin_cookie, _) = login_user(&client, &demo_srv, "admin", "admin").await;

    // Before Alex submits a request, Severance (95396) only has Sam's seeded request 107.
    // Non-manager Alex must see ZERO rows from Sam.
    let alex_before: RequestTitleDetail = client
        .get(demo_srv.url(&requests_paths::title_detail(RequestMediaKind::Tv, 95396)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET Severance detail as alex before request")
        .json()
        .await
        .expect("parse alex_before detail");
    assert!(
        alex_before.requests.is_empty(),
        "non-manager alex must not see sam's seeded Severance request; got {:?}",
        alex_before.requests
    );

    // Alex submits a standard Season 3 request on Severance (95396) so BOTH alex and sam have requests.
    let alex_create_resp = client
        .post(demo_srv.url(requests_paths::create_request()))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &demo_srv.origin)
        .json(&CreateMediaRequestBody {
            media_type: RequestMediaKind::Tv,
            tmdb_id: 95396,
            seasons: Some(RequestSeasonsSelection::Numbers(vec![3])),
            is_4k: false,
        })
        .send()
        .await
        .expect("POST alex Severance S3 request");
    assert_eq!(alex_create_resp.status(), StatusCode::CREATED);
    let alex_req: RequestSummary = alex_create_resp
        .json()
        .await
        .expect("parse alex Severance S3 request");

    // Non-manager Alex sees ONLY Alex's own request and ZERO rows from Sam.
    let alex_detail: RequestTitleDetail = client
        .get(demo_srv.url(&requests_paths::title_detail(RequestMediaKind::Tv, 95396)))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .expect("GET Severance detail as alex")
        .json()
        .await
        .expect("parse alex Severance detail");
    assert_eq!(
        alex_detail.requests.len(),
        1,
        "alex must see only own request on Severance"
    );
    assert_eq!(alex_detail.requests[0].id, alex_req.id);
    assert_eq!(
        alex_detail.requests[0].requested_by_user_id.as_deref(),
        Some("demo-alex")
    );
    assert!(
        alex_detail
            .requests
            .iter()
            .all(|r| r.requested_by_user_id.as_deref() == Some("demo-alex") && r.id != 107),
        "alex must see zero rows belonging to sam"
    );

    // Non-manager Sam sees ONLY Sam's own seeded request (107) and ZERO rows from Alex.
    let sam_detail: RequestTitleDetail = client
        .get(demo_srv.url(&requests_paths::title_detail(RequestMediaKind::Tv, 95396)))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .expect("GET Severance detail as sam")
        .json()
        .await
        .expect("parse sam Severance detail");
    assert_eq!(
        sam_detail.requests.len(),
        1,
        "sam must see only own seeded request on Severance"
    );
    assert_eq!(sam_detail.requests[0].id, 107);
    assert_eq!(
        sam_detail.requests[0].requested_by_user_id.as_deref(),
        Some("demo-sam")
    );

    // Manager Admin fetches the exact same URL and sees BOTH Alex's and Sam's requests.
    let admin_detail: RequestTitleDetail = client
        .get(demo_srv.url(&requests_paths::title_detail(RequestMediaKind::Tv, 95396)))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .expect("GET Severance detail as admin")
        .json()
        .await
        .expect("parse admin Severance detail");
    assert!(
        admin_detail
            .requests
            .iter()
            .any(|r| r.id == alex_req.id && r.requested_by_user_id.as_deref() == Some("demo-alex")),
        "admin must see alex's Severance request"
    );
    assert!(
        admin_detail
            .requests
            .iter()
            .any(|r| r.id == 107 && r.requested_by_user_id.as_deref() == Some("demo-sam")),
        "admin must see sam's Severance request"
    );

    // ---- Part B: Live Mock Seerr (user 77 non-manager vs user 99 other member vs user 1 admin) ----
    let jf_url = spawn_mock_jellyfin(vec![]).await;
    let mock_seerr = Router::new()
        .route(
            "/api/v1/auth/jellyfin",
            post(|Json(body): Json<serde_json::Value>| async move {
                let uname = body["username"].as_str().unwrap_or("");
                let is_admin = uname.eq_ignore_ascii_case("admin");
                let (id, sid, perms, jf_id, display) = if is_admin {
                    (
                        1u64,
                        "connect.sid=priv_admin_sid; Path=/; HttpOnly",
                        seerr_perm::ADMIN,
                        "jf-admin-1",
                        "Admin",
                    )
                } else {
                    (
                        77u64,
                        "connect.sid=priv_member77_sid; Path=/; HttpOnly",
                        seerr_perm::REQUEST,
                        "jf-sam",
                        "Sam",
                    )
                };
                let mut resp = Json(serde_json::json!({
                    "id": id,
                    "jellyfinUsername": uname,
                    "displayName": display,
                    "email": format!("{uname}@example.com"),
                    "jellyfinUserId": jf_id,
                    "permissions": perms
                }))
                .into_response();
                resp.headers_mut()
                    .append(header::SET_COOKIE, HeaderValue::from_static(sid));
                resp
            }),
        )
        .route(
            "/api/v1/auth/me",
            get(|headers: HeaderMap| async move {
                let cookie = headers
                    .get(header::COOKIE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("");
                if cookie.contains("priv_admin_sid") {
                    Json(serde_json::json!({
                        "id": 1,
                        "jellyfinUsername": "admin",
                        "displayName": "Admin",
                        "email": "admin@example.com",
                        "jellyfinUserId": "jf-admin-1",
                        "permissions": seerr_perm::ADMIN
                    }))
                    .into_response()
                } else if cookie.contains("priv_member77_sid") {
                    Json(serde_json::json!({
                        "id": 77,
                        "jellyfinUsername": "sam",
                        "displayName": "Sam",
                        "email": "sam@example.com",
                        "jellyfinUserId": "jf-sam",
                        "permissions": seerr_perm::REQUEST
                    }))
                    .into_response()
                } else {
                    StatusCode::UNAUTHORIZED.into_response()
                }
            }),
        )
        .route(
            "/api/v1/movie/550",
            get(|| async {
                Json(serde_json::json!({
                    "id": 550,
                    "title": "Fight Club",
                    "releaseDate": "1999-10-15",
                    "posterPath": "/fightclub.jpg",
                    "mediaInfo": {
                        "status": 3,
                        "status4k": 2,
                        "requests": [
                            {
                                "id": 501,
                                "status": 2,
                                "type": "movie",
                                "is4k": false,
                                "createdAt": "2026-04-01T10:00:00.000Z",
                                "requestedBy": {
                                    "id": 77,
                                    "jellyfinUsername": "sam",
                                    "displayName": "Sam",
                                    "jellyfinUserId": "jf-sam"
                                }
                            },
                            {
                                "id": 502,
                                "status": 1,
                                "type": "movie",
                                "is4k": true,
                                "createdAt": "2026-04-01T11:00:00.000Z",
                                "requestedBy": {
                                    "id": 99,
                                    "jellyfinUsername": "secret_user",
                                    "displayName": "Secret User",
                                    "jellyfinUserId": "jf-secret"
                                }
                            }
                        ]
                    }
                }))
            }),
        )
        .route(
            "/api/v1/tv/95396",
            get(|| async {
                Json(serde_json::json!({
                    "id": 95396,
                    "name": "Severance",
                    "firstAirDate": "2022-02-17",
                    "posterPath": "/severance_poster.jpg",
                    "seasons": [
                        { "seasonNumber": 1, "name": "Season 1", "episodeCount": 9 },
                        { "seasonNumber": 2, "name": "Season 2", "episodeCount": 10 }
                    ],
                    "mediaInfo": {
                        "status": 2,
                        "seasons": [
                            { "seasonNumber": 1, "status": 2, "status4k": 1 },
                            { "seasonNumber": 2, "status": 2, "status4k": 1 }
                        ],
                        "requests": [
                            {
                                "id": 601,
                                "status": 1,
                                "type": "tv",
                                "is4k": false,
                                "createdAt": "2026-04-01T10:00:00.000Z",
                                "seasons": [{ "seasonNumber": 1, "status": 1 }],
                                "requestedBy": {
                                    "id": 77,
                                    "jellyfinUsername": "sam",
                                    "displayName": "Sam",
                                    "jellyfinUserId": "jf-sam"
                                }
                            },
                            {
                                "id": 602,
                                "status": 1,
                                "type": "tv",
                                "is4k": false,
                                "createdAt": "2026-04-01T11:00:00.000Z",
                                "seasons": [{ "seasonNumber": 2, "status": 1 }],
                                "requestedBy": {
                                    "id": 99,
                                    "jellyfinUsername": "secret_user",
                                    "displayName": "Secret User",
                                    "jellyfinUserId": "jf-secret"
                                }
                            }
                        ]
                    }
                }))
            }),
        );

    let seerr_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind privacy mock seerr");
    let seerr_addr = seerr_listener.local_addr().expect("privacy seerr addr");
    tokio::spawn(async move {
        axum::serve(seerr_listener, mock_seerr)
            .await
            .expect("serve privacy mock seerr");
    });

    let live_srv = spawn_server(false, |c| {
        c.jellyfin_url = Some(jf_url);
        c.jellyseerr_url = Some(format!("http://{seerr_addr}"));
    })
    .await;

    // Seed user 99 into SQLite so requester hydration exercises batch lookup for both users.
    live_srv
        .state
        .db
        .upsert_user("jf-secret", "secret_user", "Secret User", false, None)
        .expect("seed secret user");

    let (member_cookie, member_session) = login_user(&client, &live_srv, "sam", "pw").await;
    assert!(member_session.seerr.connected);
    let (live_admin_cookie, live_admin_session) =
        login_user(&client, &live_srv, "admin", "pw").await;
    assert!(live_admin_session.seerr.connected);

    // Non-manager user 77 on movie detail sees ONLY request 501 (not user 99's request 502).
    let member_movie: RequestTitleDetail = client
        .get(live_srv.url(&requests_paths::title_detail(RequestMediaKind::Movie, 550)))
        .header(header::COOKIE, &member_cookie)
        .send()
        .await
        .expect("GET live movie detail as non-manager 77")
        .json()
        .await
        .expect("parse live movie detail");
    assert_eq!(member_movie.requests.len(), 1);
    assert_eq!(member_movie.requests[0].id, 501);
    assert_eq!(
        member_movie.requests[0].requested_by_user_id.as_deref(),
        Some("jf-sam")
    );
    assert!(member_movie
        .requests
        .iter()
        .all(|r| r.id != 502 && r.requested_by_user_id.as_deref() != Some("jf-secret")));

    // Non-manager user 77 on TV detail sees ONLY request 601 (not user 99's request 602),
    // while season 2 still anonymously reports `requested == true`.
    let member_tv: RequestTitleDetail = client
        .get(live_srv.url(&requests_paths::title_detail(RequestMediaKind::Tv, 95396)))
        .header(header::COOKIE, &member_cookie)
        .send()
        .await
        .expect("GET live TV detail as non-manager 77")
        .json()
        .await
        .expect("parse live TV detail");
    assert_eq!(member_tv.requests.len(), 1);
    assert_eq!(member_tv.requests[0].id, 601);
    assert!(member_tv
        .requests
        .iter()
        .all(|r| r.id != 602 && r.requested_by_user_id.as_deref() != Some("jf-secret")));
    let season2 = member_tv
        .seasons
        .iter()
        .find(|s| s.season_number == 2)
        .expect("season 2 present");
    assert!(
        season2.requested,
        "anonymous season availability must still reflect user 99's pending season request"
    );

    // Manager admin sees BOTH user 77's and user 99's requests on movie and TV detail,
    // with both McHub user IDs batch-hydrated from SQLite.
    let admin_movie: RequestTitleDetail = client
        .get(live_srv.url(&requests_paths::title_detail(RequestMediaKind::Movie, 550)))
        .header(header::COOKIE, &live_admin_cookie)
        .send()
        .await
        .expect("GET live movie detail as admin")
        .json()
        .await
        .expect("parse live admin movie detail");
    assert_eq!(admin_movie.requests.len(), 2);
    assert!(admin_movie
        .requests
        .iter()
        .any(|r| r.id == 501 && r.requested_by_user_id.as_deref() == Some("jf-sam")));
    assert!(admin_movie
        .requests
        .iter()
        .any(|r| r.id == 502 && r.requested_by_user_id.as_deref() == Some("jf-secret")));

    let admin_tv: RequestTitleDetail = client
        .get(live_srv.url(&requests_paths::title_detail(RequestMediaKind::Tv, 95396)))
        .header(header::COOKIE, &live_admin_cookie)
        .send()
        .await
        .expect("GET live TV detail as admin")
        .json()
        .await
        .expect("parse live admin TV detail");
    assert_eq!(admin_tv.requests.len(), 2);
    assert!(admin_tv
        .requests
        .iter()
        .any(|r| r.id == 601 && r.requested_by_user_id.as_deref() == Some("jf-sam")));
    assert!(admin_tv
        .requests
        .iter()
        .any(|r| r.id == 602 && r.requested_by_user_id.as_deref() == Some("jf-secret")));
}
