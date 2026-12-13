use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use mchub_models::{
    player_paths, ApiErrorResponse, PlayerItemResponse, RemoteActionResponse, RemoteCommandRequest,
    RemotePlayRequest, RemoteSessionsResponse, RemoteSubtitleDownloadRequest,
    RemoteSubtitleDownloadResponse, RemoteSubtitleSearchResponse,
};
use mchub_server::{build_router, config::Config, state::AppState};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;

const FORBIDDEN_API_KEY: &str = "forbidden-service-api-key-never-use";
const ALICE_UID: &str = "667d0952f48841058982a6d122c5f108";
const ALICE_UID_DASHED_UPPER: &str = "667D0952-F488-4105-8982-A6D122C5F108";
const BOB_UID: &str = "77777777777777777777777777777777";
const SUBMGR_UID: &str = "55555555555555555555555555555555";
const ADMIN_UID: &str = "88888888888888888888888888888888";

const ALICE_TOKEN: &str = "mock-jf-token-alice-1111";
const BOB_TOKEN: &str = "mock-jf-token-bob-2222";
const SUBMGR_TOKEN: &str = "mock-jf-token-submgr-3333";
const ADMIN_TOKEN: &str = "mock-jf-token-admin-4444";

const ITEM_MOVIE: &str = "b778646b861175bb94a71cdc9bb5561f";
const ITEM_EMPTY_SUBS: &str = "11111111111111111111111111111112";
const ITEM_NO_CONTENT_SUBS: &str = "11111111111111111111111111111113";
const ITEM_FORBIDDEN_SUBS: &str = "11111111111111111111111111111114";
const ITEM_NOT_FOUND: &str = "11111111111111111111111111111115";

#[derive(Debug, Clone)]
struct RecordedCall {
    method: String,
    path_and_query: String,
    auth_header: Option<String>,
}

#[derive(Default)]
struct MockJellyfinState {
    calls: Vec<RecordedCall>,
    api_key_leaks: Vec<String>,
    missing_user_token: Vec<String>,
}

fn record_and_verify_auth(
    state: &Arc<Mutex<MockJellyfinState>>,
    method: &str,
    headers: &HeaderMap,
    uri: &Uri,
) -> Option<String> {
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let path_and_query = uri
        .path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| uri.path().to_string());

    let mut guard = state.lock().unwrap();
    if path_and_query.contains(FORBIDDEN_API_KEY)
        || auth_header
            .as_deref()
            .is_some_and(|h| h.contains(FORBIDDEN_API_KEY))
        || headers
            .get("X-Emby-Token")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|h| h.contains(FORBIDDEN_API_KEY))
    {
        guard
            .api_key_leaks
            .push(format!("{method} {path_and_query}"));
    }

    let has_user_token = auth_header.as_deref().is_some_and(|h| {
        h.starts_with("MediaBrowser ")
            && (h.contains(ALICE_TOKEN)
                || h.contains(BOB_TOKEN)
                || h.contains(SUBMGR_TOKEN)
                || h.contains(ADMIN_TOKEN))
    });
    if !has_user_token {
        guard
            .missing_user_token
            .push(format!("{method} {path_and_query}"));
    }

    guard.calls.push(RecordedCall {
        method: method.to_string(),
        path_and_query,
        auth_header: auth_header.clone(),
    });
    auth_header
}

fn mock_sessions_fixture() -> serde_json::Value {
    serde_json::json!([
        {
            "Id": "alice-tv-living",
            "UserId": ALICE_UID_DASHED_UPPER,
            "Client": "Jellyfin Android TV",
            "DeviceName": "Living Room TV",
            "DeviceId": "android-tv-living-1",
            "SupportsRemoteControl": true,
            "SupportsMediaControl": true,
            "PlayableMediaTypes": ["Video", "Audio"],
            "NowPlayingItem": {
                "Id": ITEM_MOVIE,
                "Name": "Woe's Hollow",
                "SeriesName": "Severance",
                "Type": "Episode",
                "ParentIndexNumber": 2,
                "IndexNumber": 4,
                "RunTimeTicks": 32400000000_i64
            },
            "PlayState": {
                "PositionTicks": 1200000000_i64,
                "IsPaused": false,
                "CanSeek": true
            }
        },
        {
            "Id": "alice-mchub-client",
            "UserId": ALICE_UID,
            "Client": "McHub",
            "DeviceName": "Firefox",
            "DeviceId": "browser-1",
            "SupportsRemoteControl": true,
            "PlayableMediaTypes": ["Video"]
        },
        {
            "Id": "alice-mchub-web-client",
            "UserId": ALICE_UID,
            "Client": "McHub Web",
            "DeviceName": "Chrome",
            "DeviceId": "browser-2",
            "SupportsRemoteControl": true,
            "PlayableMediaTypes": ["Video"]
        },
        {
            "Id": "alice-mchub-device-name",
            "UserId": ALICE_UID,
            "Client": "Custom Client",
            "DeviceName": "McHub Web",
            "DeviceId": "browser-3",
            "SupportsRemoteControl": true,
            "PlayableMediaTypes": ["Video"]
        },
        {
            "Id": "alice-mchub-device-prefix",
            "UserId": ALICE_UID,
            "Client": "Custom Client",
            "DeviceName": "Safari Tablet",
            "DeviceId": "MCHUB-safari-77",
            "SupportsRemoteControl": true,
            "PlayableMediaTypes": ["Video"]
        },
        {
            "Id": "alice-no-remote",
            "UserId": ALICE_UID,
            "Client": "Infuse",
            "DeviceName": "Apple TV",
            "DeviceId": "apple-tv-1",
            "SupportsRemoteControl": false,
            "PlayableMediaTypes": ["Video"]
        },
        {
            "Id": "../unsafe-session",
            "UserId": ALICE_UID,
            "Client": "Jellyfin TV",
            "DeviceName": "Unsafe",
            "DeviceId": "unsafe-1",
            "SupportsRemoteControl": true,
            "PlayableMediaTypes": ["Video"]
        },
        {
            "Id": "bob-tv-bedroom",
            "UserId": BOB_UID,
            "Client": "Jellyfin Android TV",
            "DeviceName": "Bedroom TV",
            "DeviceId": "android-tv-bed-2",
            "SupportsRemoteControl": true,
            "PlayableMediaTypes": ["Video"]
        },
        {
            "Id": "admin-tv-den",
            "UserId": ADMIN_UID,
            "Client": "Jellyfin Roku",
            "DeviceName": "Den TV",
            "DeviceId": "roku-den-1",
            "SupportsRemoteControl": true,
            "Capabilities": {
                "PlayableMediaTypes": ["Video"]
            }
        }
    ])
}

async fn spawn_mock_jellyfin() -> (String, Arc<Mutex<MockJellyfinState>>) {
    let st = Arc::new(Mutex::new(MockJellyfinState::default()));

    let app = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|Json(body): Json<serde_json::Value>| async move {
                let uname = body["Username"].as_str().unwrap_or("alice");
                let (uid, token, is_admin) = match uname {
                    "bob" => (BOB_UID, BOB_TOKEN, false),
                    "submgr" => (SUBMGR_UID, SUBMGR_TOKEN, false),
                    "admin" => (ADMIN_UID, ADMIN_TOKEN, true),
                    _ => (ALICE_UID, ALICE_TOKEN, false),
                };
                Json(serde_json::json!({
                    "AccessToken": token,
                    "User": {
                        "Id": uid,
                        "Name": uname,
                        "Policy": { "IsAdministrator": is_admin, "IsDisabled": false }
                    }
                }))
            }),
        )
        .route(
            "/Users/Me",
            get(
                |State(st): State<Arc<Mutex<MockJellyfinState>>>, h: HeaderMap, u: Uri| async move {
                    let auth = record_and_verify_auth(&st, "GET", &h, &u).unwrap_or_default();
                    if auth.contains(ADMIN_TOKEN) {
                        // Deliberately omit Configuration to verify policy mapping without Configuration.
                        Json(serde_json::json!({
                            "Id": ADMIN_UID,
                            "Name": "admin",
                            "Policy": {
                                "IsAdministrator": true,
                                "EnableSubtitleManagement": false,
                                "IsDisabled": false
                            }
                        }))
                    } else if auth.contains(SUBMGR_TOKEN) {
                        Json(serde_json::json!({
                            "Id": SUBMGR_UID,
                            "Name": "submgr",
                            "Configuration": {
                                "PlayDefaultAudioTrack": true,
                                "SubtitleMode": "Default"
                            },
                            "Policy": {
                                "IsAdministrator": false,
                                "EnableSubtitleManagement": true,
                                "IsDisabled": false
                            }
                        }))
                    } else if auth.contains(BOB_TOKEN) {
                        Json(serde_json::json!({
                            "Id": BOB_UID,
                            "Name": "bob",
                            "Configuration": { "PlayDefaultAudioTrack": true },
                            "Policy": {
                                "IsAdministrator": false,
                                "EnableSubtitleManagement": false,
                                "IsDisabled": false
                            }
                        }))
                    } else {
                        Json(serde_json::json!({
                            "Id": ALICE_UID,
                            "Name": "alice",
                            "Configuration": {
                                "PlayDefaultAudioTrack": true,
                                "SubtitleLanguagePreference": "eng",
                                "SubtitleMode": "Default"
                            },
                            "Policy": {
                                "IsAdministrator": false,
                                "EnableSubtitleManagement": false,
                                "IsDisabled": false
                            }
                        }))
                    }
                },
            ),
        )
        .route(
            "/Items/{id}",
            get(
                |State(st): State<Arc<Mutex<MockJellyfinState>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    record_and_verify_auth(&st, "GET", &h, &u);
                    if id == ITEM_MOVIE {
                        Json(serde_json::json!({
                            "Id": ITEM_MOVIE,
                            "Name": "Direct Play Movie",
                            "Type": "Movie",
                            "ProductionYear": 2024,
                            "RunTimeTicks": 6000000000_i64,
                            "MediaSources": [{ "Id": ITEM_MOVIE, "Name": "Default" }]
                        }))
                        .into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                },
            ),
        )
        .route(
            "/MediaSegments/{id}",
            get(
                |State(st): State<Arc<Mutex<MockJellyfinState>>>, h: HeaderMap, u: Uri| async move {
                    record_and_verify_auth(&st, "GET", &h, &u);
                    Json(serde_json::json!({ "Items": [] }))
                },
            ),
        )
        .route(
            "/Sessions",
            get(
                |State(st): State<Arc<Mutex<MockJellyfinState>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(q): Query<HashMap<String, String>>| async move {
                    record_and_verify_auth(&st, "GET", &h, &u);
                    assert!(q.contains_key("controllableByUserId"));
                    assert_eq!(
                        q.get("activeWithinSeconds").map(String::as_str),
                        Some("960")
                    );
                    // Return ALL users' sessions (just like Jellyfin does for an admin token)
                    // to verify McHub strictly filters to caller's own UserId!
                    Json(mock_sessions_fixture())
                },
            ),
        )
        .route(
            "/Sessions/{sid}/Playing",
            post(
                |State(st): State<Arc<Mutex<MockJellyfinState>>>, h: HeaderMap, u: Uri| async move {
                    record_and_verify_auth(&st, "POST", &h, &u);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/Sessions/{sid}/Playing/{cmd}",
            post(
                |State(st): State<Arc<Mutex<MockJellyfinState>>>, h: HeaderMap, u: Uri| async move {
                    record_and_verify_auth(&st, "POST", &h, &u);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/Items/{item_id}/RemoteSearch/Subtitles/{tail}",
            get(
                |State(st): State<Arc<Mutex<MockJellyfinState>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path((item_id, lang)): Path<(String, String)>| async move {
                    record_and_verify_auth(&st, "GET", &h, &u);
                    match item_id.as_str() {
                        ITEM_EMPTY_SUBS => Json(serde_json::json!([])).into_response(),
                        ITEM_NO_CONTENT_SUBS => StatusCode::NO_CONTENT.into_response(),
                        ITEM_FORBIDDEN_SUBS => StatusCode::FORBIDDEN.into_response(),
                        ITEM_NOT_FOUND => StatusCode::NOT_FOUND.into_response(),
                        _ => Json(serde_json::json!([
                            {
                                "Id": "../escape-attempt",
                                "Name": "Malicious Candidate",
                                "ThreeLetterISOLanguageName": lang,
                                "Format": "srt"
                            },
                            {
                                "Id": "bad/slash",
                                "Name": "Slash Candidate",
                                "ThreeLetterISOLanguageName": lang,
                                "Format": "srt"
                            },
                            {
                                "Id": "has space",
                                "Name": "Space Candidate",
                                "ThreeLetterISOLanguageName": lang,
                                "Format": "srt"
                            },
                            {
                                "Id": "os_sub.12345-eng",
                                "Name": "Direct.Play.2024.1080p.WEB-DL",
                                "ThreeLetterISOLanguageName": lang,
                                "Format": "srt",
                                "ProviderName": "OpenSubtitles",
                                "CommunityRating": 9.3,
                                "DownloadCount": 1450,
                                "IsHashMatch": true,
                                "Forced": false,
                                "HearingImpaired": true
                            },
                            {
                                "Id": "subdb-9988",
                                "Name": "Clean Release",
                                "ThreeLetterISOLanguageName": lang,
                                "Format": "ass",
                                "ProviderName": "SubDB",
                                "CommunityRating": null,
                                "DownloadCount": null,
                                "IsHashMatch": null,
                                "Forced": true,
                                "HearingImpaired": null
                            }
                        ]))
                        .into_response(),
                    }
                },
            )
            .post(
                |State(st): State<Arc<Mutex<MockJellyfinState>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path((item_id, _sub_id)): Path<(String, String)>| async move {
                    record_and_verify_auth(&st, "POST", &h, &u);
                    match item_id.as_str() {
                        ITEM_FORBIDDEN_SUBS => StatusCode::FORBIDDEN,
                        ITEM_NOT_FOUND => StatusCode::NOT_FOUND,
                        _ => StatusCode::NO_CONTENT,
                    }
                },
            ),
        )
        .with_state(Arc::clone(&st));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), st)
}

struct TestHub {
    origin: String,
    _temp: tempfile::TempDir,
}

impl TestHub {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

async fn spawn_hub(demo_mode: bool, jf_url: Option<String>) -> TestHub {
    let temp = tempfile::tempdir().unwrap();
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&dist_dir).unwrap();
    std::fs::write(dist_dir.join("index.html"), "<!doctype html>").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let mut cfg = Config::default_for_tests(addr, data_dir, dist_dir);
    cfg.public_origin = Some(origin.clone());
    cfg.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    cfg.demo_mode = demo_mode;
    cfg.jellyfin_url = jf_url;
    // Set an API key so tests prove remote/subtitle handlers NEVER use it.
    if !demo_mode {
        cfg.jellyfin_api_key = Some(FORBIDDEN_API_KEY.to_string());
    }

    let state = AppState::new(cfg).unwrap();
    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    TestHub {
        origin,
        _temp: temp,
    }
}

async fn login_cookie(hub: &TestHub, client: &reqwest::Client, user: &str, pw: &str) -> String {
    let resp = client
        .post(hub.url("/api/hub/auth/login"))
        .header(header::ORIGIN, &hub.origin)
        .json(&serde_json::json!({ "username": user, "password": pw }))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    resp.headers()
        .get(header::SET_COOKIE)
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string()
}

fn assert_no_auth_violations(st: &Arc<Mutex<MockJellyfinState>>) {
    let guard = st.lock().unwrap();
    assert!(
        guard.api_key_leaks.is_empty(),
        "JELLYFIN_API_KEY was leaked to upstream: {:?}",
        guard.api_key_leaks
    );
    assert!(
        guard.missing_user_token.is_empty(),
        "Upstream request missed caller user token: {:?}",
        guard.missing_user_token
    );
}

#[tokio::test]
async fn remote_sessions_filtering_and_cross_user_hijack_blocked() {
    let (jf_url, mock_state) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();

    // Unauthenticated call is rejected with 401.
    let unauth = client
        .get(hub.url(player_paths::remote_sessions()))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let alice_cookie = login_cookie(&hub, &client, "alice", "pw").await;
    let admin_cookie = login_cookie(&hub, &client, "admin", "pw").await;

    // Alice only sees her own controllable non-McHub TV session (with dashed uppercase UUID matched).
    let alice_resp: RemoteSessionsResponse = client
        .get(hub.url(player_paths::remote_sessions()))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(alice_resp.sessions.len(), 1);
    let tv = &alice_resp.sessions[0];
    assert_eq!(tv.session_id, "alice-tv-living");
    assert_eq!(tv.device_name, "Living Room TV");
    assert_eq!(tv.client_name, "Jellyfin Android TV");
    let np = tv.now_playing.as_ref().expect("now_playing present");
    assert_eq!(np.title, "Woe's Hollow");
    assert_eq!(np.subtitle.as_deref(), Some("Severance · S02E04"));
    assert_eq!(np.position_ticks, 1_200_000_000);
    assert!(!np.is_paused);
    assert!(np.can_seek);

    // Admin only sees their own Den TV — NEVER Alice's or Bob's TVs even though upstream returned them.
    let admin_resp: RemoteSessionsResponse = client
        .get(hub.url(player_paths::remote_sessions()))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(admin_resp.sessions.len(), 1);
    assert_eq!(admin_resp.sessions[0].session_id, "admin-tv-den");
    assert_eq!(admin_resp.sessions[0].playable_media_types, vec!["Video"]);

    // Cross-user hijack: Admin cannot play or send commands to Alice's or Bob's TV (HTTP 404).
    for target_sid in ["alice-tv-living", "bob-tv-bedroom"] {
        let play_res = client
            .post(hub.url(&player_paths::remote_play(target_sid)))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &hub.origin)
            .json(&RemotePlayRequest {
                item_id: ITEM_MOVIE.into(),
                start_position_ticks: None,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(play_res.status(), StatusCode::NOT_FOUND);
        let err: ApiErrorResponse = play_res.json().await.unwrap();
        assert_eq!(err.code, "not_found");

        let cmd_res = client
            .post(hub.url(&player_paths::remote_command(target_sid)))
            .header(header::COOKIE, &admin_cookie)
            .header(header::ORIGIN, &hub.origin)
            .json(&RemoteCommandRequest::Pause)
            .send()
            .await
            .unwrap();
        assert_eq!(cmd_res.status(), StatusCode::NOT_FOUND);
        let err: ApiErrorResponse = cmd_res.json().await.unwrap();
        assert_eq!(err.code, "not_found");
    }

    // McHub web sessions & non-remote-controllable sessions cannot be targeted either (HTTP 404).
    for excluded_sid in [
        "alice-mchub-client",
        "alice-mchub-web-client",
        "alice-mchub-device-name",
        "alice-mchub-device-prefix",
        "alice-no-remote",
        "bob-tv-bedroom",
    ] {
        let play_res = client
            .post(hub.url(&player_paths::remote_play(excluded_sid)))
            .header(header::COOKIE, &alice_cookie)
            .header(header::ORIGIN, &hub.origin)
            .json(&RemotePlayRequest {
                item_id: ITEM_MOVIE.into(),
                start_position_ticks: None,
            })
            .send()
            .await
            .unwrap();
        assert_eq!(
            play_res.status(),
            StatusCode::NOT_FOUND,
            "expected 404 for excluded session {excluded_sid}"
        );

        let cmd_res = client
            .post(hub.url(&player_paths::remote_command(excluded_sid)))
            .header(header::COOKIE, &alice_cookie)
            .header(header::ORIGIN, &hub.origin)
            .json(&RemoteCommandRequest::Stop)
            .send()
            .await
            .unwrap();
        assert_eq!(
            cmd_res.status(),
            StatusCode::NOT_FOUND,
            "expected 404 for excluded session command {excluded_sid}"
        );
    }

    // Invalid session_id / item_id syntax is rejected with 400.
    let long_sid = "s".repeat(129);
    for bad_sid in ["a..b", "bad%20sid", "bad%2fsid", long_sid.as_str()] {
        let res = client
            .post(hub.url(&player_paths::remote_command(bad_sid)))
            .header(header::COOKIE, &alice_cookie)
            .header(header::ORIGIN, &hub.origin)
            .json(&RemoteCommandRequest::Pause)
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for invalid session_id {bad_sid}"
        );
    }
    let bad_item_res = client
        .post(hub.url(&player_paths::remote_play("alice-tv-living")))
        .header(header::COOKIE, &alice_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemotePlayRequest {
            item_id: "../etc/passwd".into(),
            start_position_ticks: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(bad_item_res.status(), StatusCode::BAD_REQUEST);

    // Zero upstream POST /Sessions/.../Playing* calls were dispatched for any rejected request!
    {
        let guard = mock_state.lock().unwrap();
        let posts: Vec<_> = guard.calls.iter().filter(|c| c.method == "POST").collect();
        assert!(
            posts.is_empty(),
            "unexpected upstream POST calls on blocked requests: {posts:?}"
        );
    }
    assert_no_auth_violations(&mock_state);
}

#[tokio::test]
async fn remote_play_and_commands_dispatch_exact_urls_and_enforce_csrf() {
    let (jf_url, mock_state) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let alice_cookie = login_cookie(&hub, &client, "alice", "pw").await;

    // CSRF checks: missing Origin/Referer and cross-origin rejected with 403.
    let no_origin_play = client
        .post(hub.url(&player_paths::remote_play("alice-tv-living")))
        .header(header::COOKIE, &alice_cookie)
        .json(&RemotePlayRequest {
            item_id: ITEM_MOVIE.into(),
            start_position_ticks: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(no_origin_play.status(), StatusCode::FORBIDDEN);

    let evil_origin_cmd = client
        .post(hub.url(&player_paths::remote_command("alice-tv-living")))
        .header(header::COOKIE, &alice_cookie)
        .header(header::ORIGIN, "https://evil.example")
        .json(&RemoteCommandRequest::Pause)
        .send()
        .await
        .unwrap();
    assert_eq!(evil_origin_cmd.status(), StatusCode::FORBIDDEN);

    // Oversized body (> 4 KiB) rejected with 413.
    let huge_body = format!(r#"{{"item_id":"{}"}}"#, "a".repeat(5000));
    let too_large = client
        .post(hub.url(&player_paths::remote_play("alice-tv-living")))
        .header(header::COOKIE, &alice_cookie)
        .header(header::ORIGIN, &hub.origin)
        .header(header::CONTENT_TYPE, "application/json")
        .body(huge_body)
        .send()
        .await
        .unwrap();
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // Negative ticks rejected with 400 on both play and seek.
    let neg_play = client
        .post(hub.url(&player_paths::remote_play("alice-tv-living")))
        .header(header::COOKIE, &alice_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemotePlayRequest {
            item_id: ITEM_MOVIE.into(),
            start_position_ticks: Some(-10),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(neg_play.status(), StatusCode::BAD_REQUEST);

    let neg_seek = client
        .post(hub.url(&player_paths::remote_command("alice-tv-living")))
        .header(header::COOKIE, &alice_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteCommandRequest::Seek { position_ticks: -1 })
        .send()
        .await
        .unwrap();
    assert_eq!(neg_seek.status(), StatusCode::BAD_REQUEST);

    // Valid play without start_position_ticks, with 0, and with positive ticks.
    for start in [None, Some(0), Some(420_000_000)] {
        let resp: RemoteActionResponse = client
            .post(hub.url(&player_paths::remote_play("alice-tv-living")))
            .header(header::COOKIE, &alice_cookie)
            .header(header::ORIGIN, &hub.origin)
            .json(&RemotePlayRequest {
                item_id: ITEM_MOVIE.into(),
                start_position_ticks: start,
            })
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(resp.ok);
        assert_eq!(resp.session.unwrap().session_id, "alice-tv-living");
    }

    // Valid commands: Pause, Unpause, Seek(0), Seek(950_000_000), Stop.
    // Assert optimistic session state transitions so the UI updates immediately on live Jellyfin.
    for cmd in [
        RemoteCommandRequest::Pause,
        RemoteCommandRequest::Unpause,
        RemoteCommandRequest::Seek { position_ticks: 0 },
        RemoteCommandRequest::Seek {
            position_ticks: 950_000_000,
        },
        RemoteCommandRequest::Stop,
    ] {
        let resp: RemoteActionResponse = client
            .post(hub.url(&player_paths::remote_command("alice-tv-living")))
            .header(header::COOKIE, &alice_cookie)
            .header(header::ORIGIN, &hub.origin)
            .json(&cmd)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(resp.ok);
        let sess = resp.session.expect("optimistic session");
        match cmd {
            RemoteCommandRequest::Pause => {
                assert!(sess.now_playing.as_ref().is_some_and(|np| np.is_paused));
            }
            RemoteCommandRequest::Unpause => {
                assert!(sess.now_playing.as_ref().is_some_and(|np| !np.is_paused));
            }
            RemoteCommandRequest::Seek { position_ticks } => {
                assert_eq!(
                    sess.now_playing.as_ref().map(|np| np.position_ticks),
                    Some(position_ticks)
                );
            }
            RemoteCommandRequest::Stop => {
                assert!(sess.now_playing.is_none());
            }
        }
    }

    let post_paths: Vec<String> = {
        let guard = mock_state.lock().unwrap();
        for call in &guard.calls {
            assert!(
                call.auth_header
                    .as_deref()
                    .is_some_and(|h| h.contains(ALICE_TOKEN)),
                "expected Alice token on {:?}",
                call
            );
        }
        guard
            .calls
            .iter()
            .filter(|c| c.method == "POST")
            .map(|c| c.path_and_query.clone())
            .collect()
    };

    assert_eq!(
        post_paths,
        vec![
            format!("/Sessions/alice-tv-living/Playing?playCommand=PlayNow&itemIds={ITEM_MOVIE}"),
            format!("/Sessions/alice-tv-living/Playing?playCommand=PlayNow&itemIds={ITEM_MOVIE}"),
            format!(
                "/Sessions/alice-tv-living/Playing?playCommand=PlayNow&itemIds={ITEM_MOVIE}&startPositionTicks=420000000"
            ),
            "/Sessions/alice-tv-living/Playing/Pause".to_string(),
            "/Sessions/alice-tv-living/Playing/Unpause".to_string(),
            "/Sessions/alice-tv-living/Playing/Seek?seekPositionTicks=0".to_string(),
            "/Sessions/alice-tv-living/Playing/Seek?seekPositionTicks=950000000".to_string(),
            "/Sessions/alice-tv-living/Playing/Stop".to_string(),
        ]
    );
    assert_no_auth_violations(&mock_state);
}

#[tokio::test]
async fn demo_mode_remote_tv_full_lifecycle_and_user_isolation() {
    let hub = spawn_hub(true, None).await;
    let client = reqwest::Client::new();
    let alex_cookie = login_cookie(&hub, &client, "alex", "demo").await;
    let sam_cookie = login_cookie(&hub, &client, "sam", "demo").await;

    // 1. List initial synthetic TV target.
    let initial: RemoteSessionsResponse = client
        .get(hub.url(player_paths::remote_sessions()))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(initial.sessions.len(), 1);
    assert_eq!(initial.sessions[0].session_id, "demo-tv-living-room");
    assert_eq!(initial.sessions[0].device_name, "Living Room TV (Demo)");
    assert_eq!(initial.sessions[0].client_name, "Jellyfin Android TV");
    assert!(initial.sessions[0].now_playing.is_none());

    // Unknown session ID in Demo Mode returns 404.
    let unknown_res = client
        .post(hub.url(&player_paths::remote_play("other-tv")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemotePlayRequest {
            item_id: "demo-movie-dune2".into(),
            start_position_ticks: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(unknown_res.status(), StatusCode::NOT_FOUND);

    // 2. Play Dune: Part Two starting at 120_000_000 ticks.
    let play_resp: RemoteActionResponse = client
        .post(hub.url(&player_paths::remote_play("demo-tv-living-room")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemotePlayRequest {
            item_id: "demo-movie-dune2".into(),
            start_position_ticks: Some(120_000_000),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(play_resp.ok);
    let np = play_resp.session.unwrap().now_playing.unwrap();
    assert_eq!(np.item_id.as_deref(), Some("demo-movie-dune2"));
    assert_eq!(np.title, "Dune: Part Two");
    assert_eq!(np.position_ticks, 120_000_000);
    assert!(!np.is_paused);
    assert!(np.can_seek);

    // Sam's synthetic TV is completely isolated from Alex's playback!
    let sam_sessions: RemoteSessionsResponse = client
        .get(hub.url(player_paths::remote_sessions()))
        .header(header::COOKIE, &sam_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sam_sessions.sessions[0].now_playing.is_none());

    // 3. Pause -> Seek -> Unpause -> verify via GET .../sessions -> Stop.
    let paused: RemoteActionResponse = client
        .post(hub.url(&player_paths::remote_command("demo-tv-living-room")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteCommandRequest::Pause)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(paused.session.unwrap().now_playing.unwrap().is_paused);

    let sought: RemoteActionResponse = client
        .post(hub.url(&player_paths::remote_command("demo-tv-living-room")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteCommandRequest::Seek {
            position_ticks: 250_000_000,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sought_np = sought.session.unwrap().now_playing.unwrap();
    assert_eq!(sought_np.position_ticks, 250_000_000);
    assert!(sought_np.is_paused);

    let unpaused: RemoteActionResponse = client
        .post(hub.url(&player_paths::remote_command("demo-tv-living-room")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteCommandRequest::Unpause)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!unpaused.session.unwrap().now_playing.unwrap().is_paused);

    let polled: RemoteSessionsResponse = client
        .get(hub.url(player_paths::remote_sessions()))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let polled_np = polled.sessions[0].now_playing.as_ref().unwrap();
    assert_eq!(polled_np.title, "Dune: Part Two");
    assert_eq!(polled_np.position_ticks, 250_000_000);
    assert!(!polled_np.is_paused);

    let stopped: RemoteActionResponse = client
        .post(hub.url(&player_paths::remote_command("demo-tv-living-room")))
        .header(header::COOKIE, &alex_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteCommandRequest::Stop)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(stopped.ok);
    assert!(stopped.session.unwrap().now_playing.is_none());

    let after_stop: RemoteSessionsResponse = client
        .get(hub.url(player_paths::remote_sessions()))
        .header(header::COOKIE, &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(after_stop.sessions[0].now_playing.is_none());
}

#[tokio::test]
async fn subtitle_policy_gating_search_and_download_security() {
    let (jf_url, mock_state) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();

    let alice_cookie = login_cookie(&hub, &client, "alice", "pw").await;
    let submgr_cookie = login_cookie(&hub, &client, "submgr", "pw").await;
    let admin_cookie = login_cookie(&hub, &client, "admin", "pw").await;

    // 1. Verify PlayerItemResponse.prefs.can_manage_subtitles mapping across all three roles.
    let alice_player: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(ITEM_MOVIE)))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!alice_player.prefs.can_manage_subtitles);

    let submgr_player: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(ITEM_MOVIE)))
        .header(header::COOKIE, &submgr_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(submgr_player.prefs.can_manage_subtitles);

    let admin_player: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(ITEM_MOVIE)))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(admin_player.prefs.can_manage_subtitles);

    // 2. Unauthorized user (EnableSubtitleManagement=false & IsAdministrator=false) gets 403 not_allowed.
    let unauth_search = client
        .get(hub.url(&player_paths::subtitle_search(ITEM_MOVIE, "eng")))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_search.status(), StatusCode::FORBIDDEN);
    let err: ApiErrorResponse = unauth_search.json().await.unwrap();
    assert_eq!(err.code, "not_allowed");

    let unauth_dl = client
        .post(hub.url(&player_paths::subtitle_download(ITEM_MOVIE)))
        .header(header::COOKIE, &alice_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteSubtitleDownloadRequest {
            subtitle_id: "os_sub.12345-eng".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_dl.status(), StatusCode::FORBIDDEN);
    let err: ApiErrorResponse = unauth_dl.json().await.unwrap();
    assert_eq!(err.code, "not_allowed");

    // Verify Alice's denied requests never reached upstream /RemoteSearch/Subtitles.
    {
        let guard = mock_state.lock().unwrap();
        assert!(
            !guard
                .calls
                .iter()
                .any(|c| c.path_and_query.contains("/RemoteSearch/Subtitles")),
            "unauthorized user reached upstream subtitle endpoint"
        );
    }

    // 3. Invalid languages rejected with 400 (even for authorized users).
    for bad_lang in ["", "e", "engl", "en-US", "e1g", "..", "eng/foo"] {
        let res = client
            .get(hub.url(&player_paths::subtitle_search(ITEM_MOVIE, bad_lang)))
            .header(header::COOKIE, &submgr_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for bad language {bad_lang:?}"
        );
    }
    let missing_lang = client
        .get(hub.url(&format!("/api/hub/media/{ITEM_MOVIE}/subtitles/search")))
        .header(header::COOKIE, &submgr_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(missing_lang.status(), StatusCode::BAD_REQUEST);

    // 4. Authorized search normalizes uppercase language and drops unsafe candidate IDs.
    let search_resp: RemoteSubtitleSearchResponse = client
        .get(hub.url(&player_paths::subtitle_search(ITEM_MOVIE, "ENG")))
        .header(header::COOKIE, &submgr_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(search_resp.item_id, ITEM_MOVIE);
    assert_eq!(search_resp.language, "eng");
    assert_eq!(search_resp.results.len(), 2);
    assert_eq!(search_resp.results[0].id, "os_sub.12345-eng");
    assert_eq!(
        search_resp.results[0].provider.as_deref(),
        Some("OpenSubtitles")
    );
    assert!(search_resp.results[0].is_hash_match);
    assert!(search_resp.results[0].is_hearing_impaired);
    assert!(!search_resp.results[0].is_forced);
    assert_eq!(search_resp.results[0].download_count, Some(1450));
    assert_eq!(search_resp.results[1].id, "subdb-9988");
    assert!(search_resp.results[1].is_forced);
    assert!(!search_resp.results[1].is_hash_match);

    // Empty provider responses (200 [] and 204) return empty results cleanly.
    for empty_item in [ITEM_EMPTY_SUBS, ITEM_NO_CONTENT_SUBS] {
        let resp: RemoteSubtitleSearchResponse = client
            .get(hub.url(&player_paths::subtitle_search(empty_item, "spa")))
            .header(header::COOKIE, &admin_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        assert!(resp.results.is_empty());
    }

    // Upstream 403 -> 403 not_allowed; upstream 404 -> 404 not_found.
    let up_403 = client
        .get(hub.url(&player_paths::subtitle_search(ITEM_FORBIDDEN_SUBS, "eng")))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(up_403.status(), StatusCode::FORBIDDEN);
    assert_eq!(
        up_403.json::<ApiErrorResponse>().await.unwrap().code,
        "not_allowed"
    );

    let up_404 = client
        .get(hub.url(&player_paths::subtitle_search(ITEM_NOT_FOUND, "eng")))
        .header(header::COOKIE, &admin_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(up_404.status(), StatusCode::NOT_FOUND);

    // 5. Download security: CSRF, body size cap, and subtitle_id traversal/injection rejection.
    let no_csrf_dl = client
        .post(hub.url(&player_paths::subtitle_download(ITEM_MOVIE)))
        .header(header::COOKIE, &submgr_cookie)
        .json(&RemoteSubtitleDownloadRequest {
            subtitle_id: "os_sub.12345-eng".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(no_csrf_dl.status(), StatusCode::FORBIDDEN);

    let too_big_dl = client
        .post(hub.url(&player_paths::subtitle_download(ITEM_MOVIE)))
        .header(header::COOKIE, &submgr_cookie)
        .header(header::ORIGIN, &hub.origin)
        .header(header::CONTENT_TYPE, "application/json")
        .body(format!(r#"{{"subtitle_id":"{}"}}"#, "x".repeat(5000)))
        .send()
        .await
        .unwrap();
    assert_eq!(too_big_dl.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let long_sub_id = "z".repeat(129);
    for bad_sub_id in [
        "",
        ".",
        "..",
        "../etc/passwd",
        "a..b",
        "sub%2f123",
        "sub/123",
        "sub 123",
        " sub",
        long_sub_id.as_str(),
    ] {
        let res = client
            .post(hub.url(&player_paths::subtitle_download(ITEM_MOVIE)))
            .header(header::COOKIE, &submgr_cookie)
            .header(header::ORIGIN, &hub.origin)
            .json(&RemoteSubtitleDownloadRequest {
                subtitle_id: bad_sub_id.into(),
            })
            .send()
            .await
            .unwrap();
        assert_eq!(
            res.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for subtitle_id {bad_sub_id:?}"
        );
    }

    // 6. Authorized valid subtitle download succeeds and hits exact upstream URL with user token.
    let dl_resp: RemoteSubtitleDownloadResponse = client
        .post(hub.url(&player_paths::subtitle_download(ITEM_MOVIE)))
        .header(header::COOKIE, &submgr_cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteSubtitleDownloadRequest {
            subtitle_id: "os_sub.12345-eng".into(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(dl_resp.ok);
    assert!(dl_resp.accepted);

    {
        let guard = mock_state.lock().unwrap();
        let dl_posts: Vec<_> = guard
            .calls
            .iter()
            .filter(|c| c.method == "POST" && c.path_and_query.contains("/RemoteSearch/Subtitles/"))
            .collect();
        assert_eq!(dl_posts.len(), 1);
        assert_eq!(
            dl_posts[0].path_and_query,
            format!("/Items/{ITEM_MOVIE}/RemoteSearch/Subtitles/os_sub.12345-eng")
        );
        assert!(dl_posts[0]
            .auth_header
            .as_deref()
            .is_some_and(|h| h.contains(SUBMGR_TOKEN)));
    }
    assert_no_auth_violations(&mock_state);
}

#[tokio::test]
async fn demo_mode_subtitles_search_and_download() {
    let hub = spawn_hub(true, None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alex", "demo").await;

    // Player metadata reports can_manage_subtitles = true in Demo Mode.
    let item: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item("demo-movie-dune2")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(item.prefs.can_manage_subtitles);

    // Search English, Spanish, French candidates deterministically.
    let eng: RemoteSubtitleSearchResponse = client
        .get(hub.url(&player_paths::subtitle_search("demo-movie-dune2", "ENG")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(eng.language, "eng");
    assert!(eng.results.len() >= 2);
    assert!(eng.results.iter().any(|c| c.is_hash_match));
    assert!(eng.results.iter().any(|c| c.is_hearing_impaired));

    let spa: RemoteSubtitleSearchResponse = client
        .get(hub.url(&player_paths::subtitle_search("demo-movie-dune2", "spa")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(spa.language, "spa");
    assert!(!spa.results.is_empty());

    let fre: RemoteSubtitleSearchResponse = client
        .get(hub.url(&player_paths::subtitle_search("demo-movie-dune2", "fre")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fre.language, "fre");
    assert!(!fre.results.is_empty());

    // Download validates CSRF and subtitle_id in Demo Mode too.
    let bad_dl = client
        .post(hub.url(&player_paths::subtitle_download("demo-movie-dune2")))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteSubtitleDownloadRequest {
            subtitle_id: "../evil".into(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(bad_dl.status(), StatusCode::BAD_REQUEST);

    let ok_dl: RemoteSubtitleDownloadResponse = client
        .post(hub.url(&player_paths::subtitle_download("demo-movie-dune2")))
        .header(header::COOKIE, &cookie)
        .header(header::ORIGIN, &hub.origin)
        .json(&RemoteSubtitleDownloadRequest {
            subtitle_id: eng.results[0].id.clone(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ok_dl.ok);
    assert!(ok_dl.accepted);
}
