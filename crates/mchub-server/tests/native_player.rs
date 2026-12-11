use axum::{
    body::Bytes,
    extract::{Path, Query, State},
    http::{header, HeaderMap, Method, StatusCode, Uri},
    response::{IntoResponse, Response},
    routing::{any, delete, get, post},
    Json, Router,
};
use mchub_models::{
    player_paths, AudioCodecSupport, ClientBrowserFamily, ClientMediaCapabilities,
    ContainerSupport, HlsSupport, MediaKind, MediaSegmentKind, PlayMethodKind,
    PlaybackContextResponse, PlaybackEventKind, PlaybackEventRequest, PlaybackEventResponse,
    PlaybackServerStats, PlaybackSession, PlaybackStartRequest, PlaybackStream, PlayerItemResponse,
    SubtitleRenderer, SubtitleRendererSupport, VideoCodecSupport,
};
use mchub_server::{build_router, config::Config, player, state::AppState};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::net::TcpListener;

const FIXTURE_ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/jellyfin");
const MOCK_JF_TOKEN: &str = "mock-jf-secret-token-998877665544";

const ID_DIRECT: &str = "b778646b861175bb94a71cdc9bb5561f";
const ID_MULTI: &str = "6e4539940daa81ec54abaabedf1762e3";
const ID_HEVC: &str = "1e1dcfbe0a6b4fd1b210983c106e8aac";
const ID_BITMAP: &str = "b985489cad794a85033ad235a364fd39";
const ID_SERIES: &str = "d30b49957ead3acd7aafb38c6764cec9";
const ID_SEASON1: &str = "d11ab68814169f404fe456cce76f18c3";
const ID_EP1: &str = "e1faba91c481fd6a58784288432eaa34";
const ID_LIVE101: &str = "d0b7f598db35a8b3d3202e62d7367412";
const ID_FOLDER: &str = "11111111111111111111111111111111";
const ID_ERR_NOT_ALLOWED: &str = "22222222222222222222222222222222";
const ID_ERR_NO_STREAM: &str = "33333333333333333333333333333333";
const ID_ERR_RATE_LIMIT: &str = "44444444444444444444444444444444";

fn read_fixture(rel: &str) -> String {
    std::fs::read_to_string(format!("{FIXTURE_ROOT}/{rel}"))
        .unwrap_or_else(|e| panic!("missing fixture {rel}: {e}"))
}

#[derive(Default)]
struct MockRecorder {
    query_auth_leaks: Vec<String>,
    missing_auth_headers: Vec<String>,
    forwarded_forbidden_headers: Vec<String>,
    playing_bodies: Vec<serde_json::Value>,
    progress_bodies: Vec<serde_json::Value>,
    ping_queries: Vec<(String, usize)>,
    stopped_bodies: Vec<serde_json::Value>,
    active_encoding_deletes: Vec<String>,
    live_stream_closes: Vec<String>,
    hls_queries: Vec<(String, String)>,
    image_paths: Vec<String>,
    hostile_master_override: Option<String>,
}

fn check_upstream_auth(rec: &Arc<Mutex<MockRecorder>>, headers: &HeaderMap, uri: &Uri) {
    let mut guard = rec.lock().unwrap();
    if let Some(q) = uri.query() {
        let lower = q.to_ascii_lowercase();
        if lower.contains("apikey")
            || lower.contains("api_key")
            || lower.contains("x-emby-")
            || lower.contains(MOCK_JF_TOKEN)
        {
            guard.query_auth_leaks.push(uri.to_string());
        }
    }
    let ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.starts_with("MediaBrowser ") && v.contains(MOCK_JF_TOKEN));
    if !ok {
        guard.missing_auth_headers.push(uri.to_string());
    }
    for forbidden in ["cookie", "x-evil-client-header"] {
        if headers.contains_key(forbidden) {
            guard
                .forwarded_forbidden_headers
                .push(format!("{forbidden} on {uri}"));
        }
    }
}

fn direct_media_bytes() -> Vec<u8> {
    (0u8..=255).cycle().take(4096).collect()
}

async fn spawn_mock_jellyfin() -> (String, Arc<Mutex<MockRecorder>>) {
    let rec = Arc::new(Mutex::new(MockRecorder::default()));

    let app = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|Json(body): Json<serde_json::Value>| async move {
                let uname = body["Username"].as_str().unwrap_or("alice");
                let uid = if uname == "bob" {
                    "77777777777777777777777777777777"
                } else {
                    "667d0952f48841058982a6d122c5f108"
                };
                Json(serde_json::json!({
                    "AccessToken": MOCK_JF_TOKEN,
                    "User": {
                        "Id": uid,
                        "Name": uname,
                        "Policy": { "IsAdministrator": false, "IsDisabled": false }
                    }
                }))
            }),
        )
        .route("/Sessions/Logout", post(|| async { StatusCode::NO_CONTENT }))
        .route(
            "/Users/Me",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                ([(header::CONTENT_TYPE, "application/json")], read_fixture("users/me.json"))
            }),
        )
        .route(
            "/Items/{id}",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    check_upstream_auth(&r, &h, &u);
                    let body = match id.as_str() {
                        ID_DIRECT => read_fixture("items/direct-play-2024.json"),
                        ID_MULTI => read_fixture("items/multi-track-2023.json"),
                        ID_HEVC => read_fixture("items/hevc-ten-2022.json"),
                        ID_BITMAP => read_fixture("items/bitmap-subs-2021.json"),
                        ID_SERIES => read_fixture("items/test-show-2020.json"),
                        ID_SEASON1 => read_fixture("items/test-show-season-01.json"),
                        ID_EP1 => read_fixture("items/test-show-s01e01-pilot.json"),
                        ID_LIVE101 => read_fixture("items/livetv-ch101.json"),
                        ID_FOLDER => {
                            r#"{"Id":"11111111111111111111111111111111","Name":"Movies","Type":"Folder"}"#
                                .to_string()
                        }
                        ID_ERR_NOT_ALLOWED | ID_ERR_NO_STREAM | ID_ERR_RATE_LIMIT => {
                            format!(r#"{{"Id":"{id}","Name":"Error Case","Type":"Movie"}}"#)
                        }
                        _ => return StatusCode::NOT_FOUND.into_response(),
                    };
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        body,
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/Shows/NextUp",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                ([(header::CONTENT_TYPE, "application/json")], read_fixture("shows/nextup.json"))
            }),
        )
        .route(
            "/Shows/{id}/Episodes",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                ([(header::CONTENT_TYPE, "application/json")], read_fixture("shows/episodes.json"))
            }),
        )
        .route(
            "/MediaSegments/{id}",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    read_fixture("segments/test-show-s01e01-pilot.json"),
                )
            }),
        )
        .route(
            "/LiveTv/Channels",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    read_fixture("livetv/channels.json"),
                )
            }),
        )
        .route(
            "/LiveTv/Channels/{id}",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    read_fixture("items/livetv-ch101.json"),
                )
            }),
        )
        .route(
            "/LiveTv/Programs",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                Json(serde_json::json!({
                    "Items": [
                        {
                            "Id": "c77409b389f96a4199f80c6e84e185f1",
                            "Name": "Transport Stream Tonight (16:00 UTC)",
                            "StartDate": "2026-12-11T16:00:00.0000000Z",
                            "EndDate": "2026-12-11T16:30:00.0000000Z"
                        },
                        {
                            "Id": "next-prog-1",
                            "Name": "Late Night Bitrates",
                            "StartDate": "2026-12-11T16:30:00.0000000Z",
                            "EndDate": "2026-12-11T17:00:00.0000000Z"
                        }
                    ]
                }))
            }),
        )
        .route(
            "/Items/{id}/PlaybackInfo",
            post(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>,
                 Json(dto): Json<serde_json::Value>| async move {
                    check_upstream_auth(&r, &h, &u);
                    assert!(dto["DeviceProfile"].get("ResponseProfiles").is_none());
                    let body = match id.as_str() {
                        ID_DIRECT => read_fixture("playbackinfo/direct-play-2024__chrome_default.json"),
                        ID_MULTI => read_fixture("playbackinfo/multi-track-2023__chrome_default.json"),
                        ID_HEVC => read_fixture("playbackinfo/hevc-ten-2022__chrome_default.json"),
                        ID_BITMAP => {
                            let wants_pgs = dto["DeviceProfile"]["SubtitleProfiles"]
                                .as_array()
                                .is_some_and(|arr| arr.iter().any(|p| p["Format"] == "pgssub"));
                            if wants_pgs {
                                let mut val: serde_json::Value = serde_json::from_str(
                                    &read_fixture("playbackinfo/bitmap-subs-2021__chrome_default.json"),
                                )
                                .unwrap();
                                for ms in val["MediaSources"][0]["MediaStreams"].as_array_mut().unwrap() {
                                    if ms["Type"] == "Subtitle" {
                                        ms["DeliveryMethod"] = serde_json::json!("External");
                                        ms["DeliveryUrl"] = serde_json::json!(
                                            "/Videos/b985489c-ad79-4a85-033a-d235a364fd39/b985489cad794a85033ad235a364fd39/Subtitles/2/0/Stream.sup?ApiKey=REDACTED"
                                        );
                                    }
                                }
                                val.to_string()
                            } else {
                                read_fixture("playbackinfo/bitmap-subs-2021__pgs_selected.json")
                            }
                        }
                        ID_LIVE101 => {
                            assert_eq!(dto["AutoOpenLiveStream"], serde_json::json!(true));
                            read_fixture("playbackinfo/livetv-ch101__auto_open.json")
                        }
                        ID_ERR_NOT_ALLOWED => r#"{"MediaSources":[],"ErrorCode":"NotAllowed"}"#.into(),
                        ID_ERR_NO_STREAM => {
                            r#"{"MediaSources":[],"ErrorCode":"NoCompatibleStream"}"#.into()
                        }
                        ID_ERR_RATE_LIMIT => {
                            r#"{"MediaSources":[],"ErrorCode":"RateLimitExceeded"}"#.into()
                        }
                        _ => return StatusCode::NOT_FOUND.into_response(),
                    };
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "application/json")],
                        body,
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/Videos/{id}/stream.mp4",
            any(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 method: Method,
                 h: HeaderMap,
                 u: Uri| async move {
                    check_upstream_auth(&r, &h, &u);
                    let data = direct_media_bytes();
                    let total = data.len();
                    let mut resp = if let Some(range) = h.get(header::RANGE).and_then(|v| v.to_str().ok()) {
                        if range == "bytes=0-127" {
                            Response::builder()
                                .status(StatusCode::PARTIAL_CONTENT)
                                .header(header::CONTENT_TYPE, "video/mp4")
                                .header(header::CONTENT_LENGTH, 128)
                                .header(header::CONTENT_RANGE, format!("bytes 0-127/{total}"))
                                .header(header::ACCEPT_RANGES, "bytes")
                                .body(axum::body::Body::from(data[..128].to_vec()))
                                .unwrap()
                        } else {
                            Response::builder()
                                .status(StatusCode::RANGE_NOT_SATISFIABLE)
                                .header(header::CONTENT_RANGE, format!("bytes */{total}"))
                                .body(axum::body::Body::empty())
                                .unwrap()
                        }
                    } else if method == Method::HEAD {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "video/mp4")
                            .header(header::CONTENT_LENGTH, total)
                            .header(header::ACCEPT_RANGES, "bytes")
                            .body(axum::body::Body::empty())
                            .unwrap()
                    } else {
                        Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "video/mp4")
                            .header(header::CONTENT_LENGTH, total)
                            .body(axum::body::Body::from(data))
                            .unwrap()
                    };
                    resp.headers_mut()
                        .insert(header::SET_COOKIE, "jf_leak=1".parse().unwrap());
                    resp.headers_mut()
                        .insert("x-upstream-secret", "nope".parse().unwrap());
                    resp
                },
            ),
        )
        .route(
            "/videos/{id}/{*rest}",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path((id, rest)): Path<(String, String)>| async move {
                    check_upstream_auth(&r, &h, &u);
                    r.lock()
                        .unwrap()
                        .hls_queries
                        .push((rest.clone(), u.query().unwrap_or("").to_string()));
                    let is_live = id.starts_with("d0b7f598");
                    if rest == "master.m3u8" {
                        if let Some(custom) = r.lock().unwrap().hostile_master_override.clone() {
                            return (
                                StatusCode::OK,
                                [(header::CONTENT_TYPE, "application/x-mpegURL")],
                                custom,
                            )
                                .into_response();
                        }
                        let body = if is_live {
                            read_fixture("hls/livetv-ch101/master.m3u8")
                        } else {
                            read_fixture("hls/multi-track-2023/master.m3u8")
                        };
                        return (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/x-mpegURL")],
                            body,
                        )
                            .into_response();
                    }
                    if rest == "main.m3u8" {
                        return (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/x-mpegURL")],
                            read_fixture("hls/multi-track-2023/main.m3u8"),
                        )
                            .into_response();
                    }
                    if rest == "live.m3u8" {
                        return (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/x-mpegURL")],
                            read_fixture("hls/livetv-ch101/main.m3u8"),
                        )
                            .into_response();
                    }
                    if rest.starts_with("hls1/") || rest.starts_with("hls/") {
                        return (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/octet-stream")],
                            b"\x00\x00\x00\x18ftypiso5".to_vec(),
                        )
                            .into_response();
                    }
                    StatusCode::NOT_FOUND.into_response()
                },
            ),
        )
        .route(
            "/Videos/{id}/{msid}/Subtitles/{idx}/0/{file}",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path((_id, _msid, idx, file)): Path<(String, String, i32, String)>| async move {
                    check_upstream_auth(&r, &h, &u);
                    let Some(ext) = file.strip_prefix("Stream.") else {
                        return StatusCode::NOT_FOUND.into_response();
                    };
                    match (idx, ext) {
                        (3, "js") => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/plain")],
                            read_fixture("subtitles/multi-track-2023/idx3_eng_subrip.Stream.js"),
                        )
                            .into_response(),
                        (3, "vtt") => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/plain")],
                            read_fixture("subtitles/multi-track-2023/idx3_eng_subrip.Stream.vtt"),
                        )
                            .into_response(),
                        (4, "ass") => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/x-ssa")],
                            read_fixture("subtitles/multi-track-2023/idx4_eng_ass.Stream.ass"),
                        )
                            .into_response(),
                        (2, "sup") => {
                            let payload = b"PG0123456789abcdef";
                            if h.get(header::RANGE).and_then(|v| v.to_str().ok()) == Some("bytes=0-3") {
                                Response::builder()
                                    .status(StatusCode::PARTIAL_CONTENT)
                                    .header(header::CONTENT_TYPE, "application/x-pgs")
                                    .header(header::CONTENT_RANGE, format!("bytes 0-3/{}", payload.len()))
                                    .header(header::CONTENT_LENGTH, 4)
                                    .body(axum::body::Body::from(payload[..4].to_vec()))
                                    .unwrap()
                            } else {
                                (StatusCode::OK, payload.to_vec()).into_response()
                            }
                        }
                        _ => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            ),
        )
        .route(
            "/Videos/{id}/{msid}/Attachments/{idx}",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path((_id, _msid, idx)): Path<(String, String, i32)>| async move {
                    check_upstream_auth(&r, &h, &u);
                    if idx == 6 {
                        (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "application/x-truetype-font")],
                            vec![0x00, 0x01, 0x00, 0x00, 0xde, 0xad],
                        )
                            .into_response()
                    } else {
                        StatusCode::NOT_FOUND.into_response()
                    }
                },
            ),
        )
        .route(
            "/Videos/{id}/Trickplay/{w}/{file}",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path((_id, _w, file)): Path<(String, u32, String)>| async move {
                    check_upstream_auth(&r, &h, &u);
                    if !file.ends_with(".jpg") {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "image/jpeg")],
                        vec![0xff, 0xd8, 0xff, 0xd9],
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/Items/{id}/Images/{*rest}",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path((_id, rest)): Path<(String, String)>| async move {
                    check_upstream_auth(&r, &h, &u);
                    r.lock().unwrap().image_paths.push(rest);
                    (
                        StatusCode::OK,
                        [(header::CONTENT_TYPE, "image/jpeg")],
                        vec![0xff, 0xd8, 0xff, 0xd9],
                    )
                },
            ),
        )
        .route(
            "/Sessions/Playing",
            post(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Json(body): Json<serde_json::Value>| async move {
                    check_upstream_auth(&r, &h, &u);
                    r.lock().unwrap().playing_bodies.push(body);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/Sessions/Playing/Progress",
            post(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Json(body): Json<serde_json::Value>| async move {
                    check_upstream_auth(&r, &h, &u);
                    r.lock().unwrap().progress_bodies.push(body);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/Sessions/Playing/Ping",
            post(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(q): Query<HashMap<String, String>>,
                 body: Bytes| async move {
                    check_upstream_auth(&r, &h, &u);
                    if !body.is_empty() || !q.contains_key("playSessionId") {
                        return StatusCode::BAD_REQUEST;
                    }
                    r.lock()
                        .unwrap()
                        .ping_queries
                        .push((q["playSessionId"].clone(), body.len()));
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/Sessions/Playing/Stopped",
            post(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Json(body): Json<serde_json::Value>| async move {
                    check_upstream_auth(&r, &h, &u);
                    r.lock().unwrap().stopped_bodies.push(body);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .route(
            "/Videos/ActiveEncodings",
            delete(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                r.lock()
                    .unwrap()
                    .active_encoding_deletes
                    .push(u.query().unwrap_or("").to_string());
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/LiveStreams/Close",
            post(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                r.lock()
                    .unwrap()
                    .live_stream_closes
                    .push(u.query().unwrap_or("").to_string());
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/Sessions",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    read_fixture("sessions/during_transcode.json"),
                )
            }),
        )
        .with_state(Arc::clone(&rec));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), rec)
}

struct TestHub {
    origin: String,
    state: Arc<AppState>,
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
    std::fs::create_dir_all(dist_dir.join("player/vendor/hls.js-1.7.5")).unwrap();
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::write(dist_dir.join("index.html"), "<!doctype html>").unwrap();
    std::fs::write(
        dist_dir.join("player/vendor/hls.js-1.7.5/hls.min.mjs"),
        "export default {};",
    )
    .unwrap();
    std::fs::write(
        dist_dir.join("player/vendor/hls.js-1.7.5/decoder.wasm"),
        b"\0asm\x01\0\0\0",
    )
    .unwrap();
    std::fs::write(
        dist_dir.join("player/vendor/hls.js-1.7.5/default.woff2"),
        b"wOF2",
    )
    .unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let mut cfg = Config::default_for_tests(addr, data_dir, dist_dir);
    cfg.public_origin = Some(origin.clone());
    cfg.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    cfg.demo_mode = demo_mode;
    cfg.jellyfin_url = jf_url;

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
        state,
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

fn chrome_start_req() -> PlaybackStartRequest {
    PlaybackStartRequest {
        capabilities: ClientMediaCapabilities {
            browser: ClientBrowserFamily::Chromium,
            mse: true,
            max_audio_channels: 2,
            video: VideoCodecSupport {
                h264: true,
                h264_max_level: 52,
                ..Default::default()
            },
            audio: AudioCodecSupport {
                aac: true,
                mp3: true,
                mp3_in_mp4: true,
                ..Default::default()
            },
            containers: ContainerSupport {
                mp4: true,
                ..Default::default()
            },
            hls: HlsSupport {
                mse_fmp4: true,
                h264: true,
                aac: true,
                ..Default::default()
            },
            subtitles: SubtitleRendererSupport {
                text: true,
                ass: true,
                pgs: false,
                ..Default::default()
            },
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn player_end_to_end_with_mock_jellyfin() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let alice_cookie = login_cookie(&hub, &client, "alice", "pw").await;
    let bob_cookie = login_cookie(&hub, &client, "bob", "pw").await;

    // CSP + static vendor MIME and immutable caching
    let idx = client.get(hub.url("/")).send().await.unwrap();
    let csp = idx
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap();
    assert!(csp.contains("media-src 'self' blob:"));
    assert!(csp.contains("worker-src 'self'"));

    for (path, expected_mime) in [
        ("/player/vendor/hls.js-1.7.5/hls.min.mjs", "text/javascript"),
        (
            "/player/vendor/hls.js-1.7.5/decoder.wasm",
            "application/wasm",
        ),
        ("/player/vendor/hls.js-1.7.5/default.woff2", "font/woff2"),
    ] {
        let r = client.get(hub.url(path)).send().await.unwrap();
        assert_eq!(r.status(), StatusCode::OK, "{path}");
        assert_eq!(
            r.headers().get(header::CONTENT_TYPE).unwrap(),
            expected_mime
        );
        assert_eq!(
            r.headers().get(header::CACHE_CONTROL).unwrap(),
            "public, max-age=31536000, immutable"
        );
    }

    // Series and season resolution + synthesized chapter segments
    let series_info: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(ID_SERIES)))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(series_info.resolved_from.as_deref(), Some(ID_SERIES));
    assert_eq!(series_info.item.id, ID_EP1);
    assert!(series_info.previous.is_none());
    assert!(series_info.next.is_some());
    assert_eq!(series_info.segments.len(), 2);
    assert_eq!(series_info.segments[0].kind, MediaSegmentKind::Intro);
    assert_eq!(series_info.segments[1].kind, MediaSegmentKind::Outro);
    assert!(series_info.prefs.enable_next_episode_auto_play);

    let season_info: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(ID_SEASON1)))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(season_info.resolved_from.as_deref(), Some(ID_SEASON1));
    assert_eq!(season_info.item.id, ID_EP1);

    // Non-playable folder + Jellyfin PlaybackErrorCode mapping
    let folder_resp = client
        .get(hub.url(&player_paths::player_item(ID_FOLDER)))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(folder_resp.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        folder_resp.json::<serde_json::Value>().await.unwrap()["code"],
        "not_playable"
    );

    for (id, expected_status, expected_code) in [
        (ID_ERR_NOT_ALLOWED, StatusCode::FORBIDDEN, "not_allowed"),
        (
            ID_ERR_NO_STREAM,
            StatusCode::UNPROCESSABLE_ENTITY,
            "no_compatible_stream",
        ),
        (
            ID_ERR_RATE_LIMIT,
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limited",
        ),
    ] {
        let r = client
            .post(hub.url(&player_paths::playback_start(id)))
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &alice_cookie)
            .json(&chrome_start_req())
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), expected_status);
        assert_eq!(
            r.json::<serde_json::Value>().await.unwrap()["code"],
            expected_code
        );
    }

    // CSRF rejection on POST playback without Origin
    let csrf_fail = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::COOKIE, &alice_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap();
    assert_eq!(csrf_fail.status(), StatusCode::FORBIDDEN);

    // Direct play negotiation + Range 206 / 416 / HEAD + header hygiene
    let direct_session: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(direct_session.play_method, PlayMethodKind::DirectPlay);
    assert_eq!(direct_session.handle.len(), 32);
    let PlaybackStream::Progressive {
        ref url,
        ref mime_type,
    } = direct_session.stream
    else {
        panic!("expected progressive stream");
    };
    assert_eq!(mime_type, "video/mp4");
    assert_eq!(
        url,
        &player_paths::stream_direct(ID_DIRECT, &direct_session.handle)
    );

    let part = client
        .get(hub.url(url))
        .header(header::COOKIE, &alice_cookie)
        .header(header::RANGE, "bytes=0-127")
        .header("x-evil-client-header", "strip-me")
        .send()
        .await
        .unwrap();
    assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        part.headers().get(header::CONTENT_RANGE).unwrap(),
        "bytes 0-127/4096"
    );
    assert_eq!(
        part.headers().get("cross-origin-resource-policy").unwrap(),
        "same-origin"
    );
    assert_eq!(
        part.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert!(part.headers().get(header::SET_COOKIE).is_none());
    assert!(part.headers().get("x-upstream-secret").is_none());
    assert_eq!(part.bytes().await.unwrap().len(), 128);

    let bad_range = client
        .get(hub.url(url))
        .header(header::COOKIE, &alice_cookie)
        .header(header::RANGE, "bytes=999999-")
        .send()
        .await
        .unwrap();
    assert_eq!(bad_range.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    let head = client
        .head(hub.url(url))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(head.status(), StatusCode::OK);
    assert_eq!(head.headers().get(header::CONTENT_LENGTH).unwrap(), "4096");

    // Foreign session handle ownership -> 404 handle_expired (never 403)
    let foreign = client
        .get(hub.url(url))
        .header(header::COOKIE, &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(foreign.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        foreign.json::<serde_json::Value>().await.unwrap()["code"],
        "handle_expired"
    );

    // Foreign stop is idempotent and does NOT revoke Alice's live handle
    let foreign_stop: PlaybackEventResponse = client
        .post(hub.url(&player_paths::playback_events(
            ID_DIRECT,
            &direct_session.handle,
        )))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &bob_cookie)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(r#"{"kind":"stop"}"#)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(foreign_stop.ok);
    assert!(!foreign_stop.handle_alive);

    // Wrong item_id with Alice's handle -> 404 handle_expired
    let wrong_item = client
        .get(hub.url(&player_paths::stream_direct(
            ID_MULTI,
            &direct_session.handle,
        )))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(wrong_item.status(), StatusCode::NOT_FOUND);

    // Events via text/plain (sendBeacon compatibility), >4 KiB body cap, Ping query-only
    let oversized = client
        .post(hub.url(&player_paths::playback_events(
            ID_DIRECT,
            &direct_session.handle,
        )))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .body(vec![b' '; 5000])
        .send()
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let start_ev = PlaybackEventRequest {
        kind: PlaybackEventKind::Start,
        position_ticks: 100_000_000,
        volume_level: 80,
        ..Default::default()
    };
    let ev_resp: PlaybackEventResponse = client
        .post(hub.url(&player_paths::playback_events(
            ID_DIRECT,
            &direct_session.handle,
        )))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .header(header::CONTENT_TYPE, "text/plain")
        .body(serde_json::to_string(&start_ev).unwrap())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ev_resp.ok && ev_resp.handle_alive);

    let prog_ev = PlaybackEventRequest {
        kind: PlaybackEventKind::Progress,
        position_ticks: 650_000_000,
        playback_rate: 1.5,
        ..Default::default()
    };
    assert_eq!(
        client
            .post(hub.url(&player_paths::playback_events(
                ID_DIRECT,
                &direct_session.handle
            )))
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &alice_cookie)
            .json(&prog_ev)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let last_prog = rec.lock().unwrap().progress_bodies.last().unwrap().clone();
    assert!(last_prog.get("PlaybackRate").is_none());
    assert!(last_prog.get("EventName").is_none());

    let ping_ev = PlaybackEventRequest {
        kind: PlaybackEventKind::Ping,
        position_ticks: 650_000_000,
        is_paused: true,
        ..Default::default()
    };
    assert_eq!(
        client
            .post(hub.url(&player_paths::playback_events(
                ID_DIRECT,
                &direct_session.handle
            )))
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &alice_cookie)
            .json(&ping_ev)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Playback-context prefers Alice's native player handle
    let ctx: PlaybackContextResponse = client
        .get(hub.url("/api/hub/issues/playback-context"))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let suggestion = ctx.suggestion.expect("native player suggestion");
    assert_eq!(suggestion.media_item_id.as_deref(), Some(ID_DIRECT));
    assert!(suggestion.device_label.contains("McHub Web"));
    assert_eq!(suggestion.position_label.as_deref(), Some("1:05"));

    // Multi Track HLS + replaces_handle (DELETE ActiveEncodings, NO Stopped)
    let mut multi_req = chrome_start_req();
    multi_req.replaces_handle = Some(direct_session.handle.clone());
    let multi_session: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_MULTI)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&multi_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(multi_session.play_method, PlayMethodKind::Transcode);
    assert_eq!(multi_session.fonts.len(), 1);
    assert_eq!(rec.lock().unwrap().active_encoding_deletes.len(), 1);
    assert_eq!(rec.lock().unwrap().stopped_bodies.len(), 0);

    let master = client
        .get(hub.url(&player_paths::stream_hls_master(
            ID_MULTI,
            &multi_session.handle,
        )))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(master.status(), StatusCode::OK);
    assert_eq!(
        master.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/vnd.apple.mpegurl"
    );
    let master_text = master.text().await.unwrap();
    assert!(!master_text.contains("EXT-X-IMAGE-STREAM-INF"));
    assert!(!master_text.contains("ApiKey"));
    assert!(!master_text.contains("REDACTED"));
    let main_rel = master_text
        .lines()
        .find(|l| l.starts_with("main.m3u8"))
        .expect("variant line");
    let hls_base = player_paths::stream_hls_base(ID_MULTI, &multi_session.handle);
    let main_resp = client
        .get(hub.url(&format!("{hls_base}{main_rel}&DeviceId=spoof&ApiKey=evil")))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(main_resp.status(), StatusCode::OK);
    let seg_resp = client
        .get(hub.url(&format!("{hls_base}hls1/main/-1.mp4?runtimeTicks=0")))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(seg_resp.status(), StatusCode::OK);
    assert_eq!(
        seg_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "video/mp4"
    );

    // Disallowed HLS subpath -> 404
    let blocked_hls = client
        .get(hub.url(&format!("{hls_base}Trickplay/320/tiles.m3u8")))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(blocked_hls.status(), StatusCode::NOT_FOUND);

    // Hostile upstream playlists rejected with 502 bad_gateway
    for bad in [
        "#EXTM3U\nhttps://evil.example/a.mp4\n",
        "#EXTM3U\n../escape.mp4\n",
        "#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k.key\"\nhls1/main/0.mp4\n",
    ] {
        rec.lock().unwrap().hostile_master_override = Some(bad.to_string());
        let r = client
            .get(hub.url(&player_paths::stream_hls_master(
                ID_MULTI,
                &multi_session.handle,
            )))
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            r.json::<serde_json::Value>().await.unwrap()["code"],
            "bad_gateway"
        );
    }
    rec.lock().unwrap().hostile_master_override = None;

    // Subtitles (.js/.vtt/.ass) and font attachment + non-subtitle/non-font index rejection
    for (idx, ext, mime) in [
        (3, "js", "application/json"),
        (3, "vtt", "text/vtt; charset=utf-8"),
        (4, "ass", "text/plain; charset=utf-8"),
    ] {
        let r = client
            .get(hub.url(&player_paths::subtitle(
                ID_MULTI,
                &multi_session.handle,
                idx,
                ext,
            )))
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::OK);
        assert_eq!(r.headers().get(header::CONTENT_TYPE).unwrap(), mime);
    }
    assert_eq!(
        client
            .get(hub.url(&player_paths::subtitle(
                ID_MULTI,
                &multi_session.handle,
                0,
                "vtt"
            )))
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let font_resp = client
        .get(hub.url(&player_paths::attachment(
            ID_MULTI,
            &multi_session.handle,
            6,
        )))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(font_resp.status(), StatusCode::OK);
    assert_eq!(
        client
            .get(hub.url(&player_paths::attachment(
                ID_MULTI,
                &multi_session.handle,
                99
            )))
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Bitmap subtitle with libbitsub Range support vs burn-in
    let mut pgs_req = chrome_start_req();
    pgs_req.capabilities.subtitles.pgs = true;
    let pgs_session: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_BITMAP)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&pgs_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pgs_track = &pgs_session.subtitle_tracks[0];
    assert_eq!(pgs_track.renderer, SubtitleRenderer::Bitmap);
    let pgs_url = pgs_track.source_url.as_deref().unwrap();
    let sup_range = client
        .get(hub.url(pgs_url))
        .header(header::COOKIE, &alice_cookie)
        .header(header::RANGE, "bytes=0-3")
        .send()
        .await
        .unwrap();
    assert_eq!(sup_range.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(sup_range.bytes().await.unwrap().as_ref(), b"PG01");

    let mut burn_req = pgs_req;
    burn_req.subtitle_stream_index = Some(2);
    burn_req.burn_in_subtitles = true;
    let burn_session: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_BITMAP)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&burn_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        burn_session.subtitle_tracks[0].renderer,
        SubtitleRenderer::BurnIn
    );

    // HEVC stats mapping from redacted sessions/during_transcode.json
    let hevc_session: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_HEVC)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stats: PlaybackServerStats = client
        .get(hub.url(&player_paths::playback_stats(ID_HEVC, &hevc_session.handle)))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats.play_method, PlayMethodKind::Transcode);
    let ti = stats.transcoding.expect("transcoding info");
    assert_eq!(ti.video_codec.as_deref(), Some("h264"));
    assert!(ti.hardware_acceleration.is_none());

    // Live TV guide, bare segment fetch, explicit stop -> Stopped + LiveStreams/Close
    let live_info: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(ID_LIVE101)))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_info.episodes.len(), 2);
    assert_eq!(
        live_info
            .live
            .as_ref()
            .and_then(|l| l.next_program_title.as_deref()),
        Some("Late Night Bitrates")
    );
    let live_session: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_LIVE101)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(live_session.is_live && !live_session.can_seek);
    let live_base = player_paths::stream_hls_base(ID_LIVE101, &live_session.handle);
    let live_m3u8 = client
        .get(hub.url(&format!("{live_base}live.m3u8")))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(live_m3u8.contains("hls/d7c9977dab5ad5d71bba45ba3d27c2e3/"));
    let live_seg = client
        .get(hub.url(&format!(
            "{live_base}hls/d7c9977dab5ad5d71bba45ba3d27c2e3/d7c9977dab5ad5d71bba45ba3d27c2e30.mp4"
        )))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(live_seg.status(), StatusCode::OK);
    // Bare live segment must have been forwarded with no query string.
    assert_eq!(
        rec.lock()
            .unwrap()
            .hls_queries
            .iter()
            .find(|(p, _)| p.starts_with("hls/"))
            .unwrap()
            .1,
        ""
    );

    let stop_live: PlaybackEventResponse = client
        .post(hub.url(&player_paths::playback_events(
            ID_LIVE101,
            &live_session.handle,
        )))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&PlaybackEventRequest {
            kind: PlaybackEventKind::Stop,
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(stop_live.ok && !stop_live.handle_alive);
    assert_eq!(rec.lock().unwrap().live_stream_closes.len(), 1);
    // Idempotent second stop returns 200 handle_alive=false
    let stop_again: PlaybackEventResponse = client
        .post(hub.url(&player_paths::playback_events(
            ID_LIVE101,
            &live_session.handle,
        )))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&PlaybackEventRequest {
            kind: PlaybackEventKind::Stop,
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(stop_again.ok && !stop_again.handle_alive);

    // Trickplay, chapter image, image kind param, and bitrate test (route parity check)
    assert_eq!(
        client
            .get(hub.url(&player_paths::trickplay_sheet(ID_DIRECT, 320, 0)))
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .get(hub.url(&player_paths::trickplay_sheet(ID_DIRECT, 4000, 0)))
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .get(hub.url(&player_paths::chapter_image(ID_EP1, 0)))
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    for kind in ["primary", "backdrop", "thumb", "logo"] {
        assert_eq!(
            client
                .get(hub.url(&player_paths::image(ID_DIRECT, kind)))
                .header(header::COOKIE, &alice_cookie)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        client
            .get(hub.url(&player_paths::image(ID_DIRECT, "bogus")))
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    let bt = client
        .get(hub.url(&player_paths::bitrate_test(1024)))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bt.status(), StatusCode::OK);
    assert_eq!(
        bt.headers().get(header::CONTENT_TYPE).unwrap(),
        "application/octet-stream"
    );
    assert_eq!(bt.bytes().await.unwrap().len(), 64 * 1024);

    // Idle reaper retires backdated handle and posts Stopped upstream
    let stopped_before = rec.lock().unwrap().stopped_bodies.len();
    assert!(hub
        .state
        .player
        .backdate_handle_for_test(&hevc_session.handle, Duration::from_secs(301)));
    let reaped = player::reap_idle_handles(&hub.state).await;
    assert_eq!(reaped, 1);
    assert_eq!(rec.lock().unwrap().stopped_bodies.len(), stopped_before + 1);

    // Logout stops all remaining handles for Alice's session
    let stopped_before_logout = rec.lock().unwrap().stopped_bodies.len();
    let remaining_active = hub.state.player.active_count();
    assert!(remaining_active >= 1);
    assert_eq!(
        client
            .post(hub.url("/api/hub/auth/logout"))
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &alice_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(hub.state.player.active_count(), 0);
    assert_eq!(
        rec.lock().unwrap().stopped_bodies.len(),
        stopped_before_logout + remaining_active
    );

    // Assert zero auth query leaks, missing headers, or forwarded forbidden client headers
    let guard = rec.lock().unwrap();
    assert!(
        guard.query_auth_leaks.is_empty(),
        "{:?}",
        guard.query_auth_leaks
    );
    assert!(
        guard.missing_auth_headers.is_empty(),
        "{:?}",
        guard.missing_auth_headers
    );
    assert!(
        guard.forwarded_forbidden_headers.is_empty(),
        "{:?}",
        guard.forwarded_forbidden_headers
    );
}

#[tokio::test]
async fn demo_mode_player_endpoints_and_queues() {
    let hub = spawn_hub(true, None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alex", "demo").await;

    // Series resolution & episode queue
    let ep_resp: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item("demo-show-severance")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ep_resp.resolved_from.as_deref(),
        Some("demo-show-severance")
    );
    assert_eq!(ep_resp.item.id, "demo-ep-severance-s2e4");
    assert_eq!(
        ep_resp.previous.as_ref().unwrap().id,
        "demo-ep-severance-s2e3"
    );
    assert_eq!(ep_resp.next.as_ref().unwrap().id, "demo-ep-severance-s2e5");
    assert_eq!(ep_resp.chapters.len(), 4);
    assert_eq!(ep_resp.segments.len(), 2);
    assert_eq!(ep_resp.trickplay.as_ref().unwrap().thumbnail_count, 23);

    // Sibling episode demo SVG artwork works
    let art = client
        .get(hub.url(&player_paths::image("demo-ep-severance-s2e3", "primary")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(art.status(), StatusCode::OK);

    // Movie playback, Range 206/416/HEAD, subtitles, trickplay, events, stats
    let sess: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start("demo-movie-dune2")))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(sess.play_method, PlayMethodKind::DirectPlay);
    assert!(!sess.is_live && sess.can_seek);
    assert_eq!(sess.audio_tracks.len(), 1);
    assert_eq!(sess.subtitle_tracks.len(), 2);

    let direct_url = player_paths::stream_direct("demo-movie-dune2", &sess.handle);
    let r206 = client
        .get(hub.url(&direct_url))
        .header(header::COOKIE, &cookie)
        .header(header::RANGE, "bytes=0-1023")
        .send()
        .await
        .unwrap();
    assert_eq!(r206.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(r206.bytes().await.unwrap().len(), 1024);

    let r416 = client
        .get(hub.url(&direct_url))
        .header(header::COOKIE, &cookie)
        .header(header::RANGE, "bytes=99999999-")
        .send()
        .await
        .unwrap();
    assert_eq!(r416.status(), StatusCode::RANGE_NOT_SATISFIABLE);

    let rhead = client
        .head(hub.url(&direct_url))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(rhead.status(), StatusCode::OK);

    let sub_js = client
        .get(hub.url(&player_paths::subtitle(
            "demo-movie-dune2",
            &sess.handle,
            2,
            "js",
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(sub_js.status(), StatusCode::OK);
    assert!(sub_js.text().await.unwrap().contains("TrackEvents"));

    let sub_vtt = client
        .get(hub.url(&player_paths::subtitle(
            "demo-movie-dune2",
            &sess.handle,
            2,
            "vtt",
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(sub_vtt.status(), StatusCode::OK);

    let sub_ass = client
        .get(hub.url(&player_paths::subtitle(
            "demo-movie-dune2",
            &sess.handle,
            3,
            "ass",
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(sub_ass.status(), StatusCode::OK);
    assert!(sub_ass.text().await.unwrap().contains("[Script Info]"));

    let tp = client
        .get(hub.url(&player_paths::trickplay_sheet("demo-movie-dune2", 320, 0)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(tp.status(), StatusCode::OK);
    assert_eq!(
        tp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/jpeg"
    );

    // Live channel playback is_live=true, can_seek=false, guide sorted by channel number
    let live_item: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item("demo-live-espn")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_item.item.kind, MediaKind::LiveTv);
    assert!(live_item.episodes[0].title.starts_with("4.1"));
    let live_sess: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start("demo-live-espn")))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(live_sess.is_live && !live_sess.can_seek);

    // Events & stats accepted as no-ops
    let ev: PlaybackEventResponse = client
        .post(hub.url(&player_paths::playback_events(
            "demo-movie-dune2",
            &sess.handle,
        )))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&PlaybackEventRequest {
            kind: PlaybackEventKind::Progress,
            position_ticks: 150_000_000,
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(ev.ok && ev.handle_alive);

    let stats: PlaybackServerStats = client
        .get(hub.url(&player_paths::playback_stats(
            "demo-movie-dune2",
            &sess.handle,
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(stats.play_method, PlayMethodKind::DirectPlay);

    // Stop live channel and movie; recently stopped movie snapshot persists for playback-context
    let _ = client
        .post(hub.url(&player_paths::playback_events(
            "demo-live-espn",
            &live_sess.handle,
        )))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&PlaybackEventRequest {
            kind: PlaybackEventKind::Stop,
            ..Default::default()
        })
        .send()
        .await
        .unwrap();
    let stop: PlaybackEventResponse = client
        .post(hub.url(&player_paths::playback_events(
            "demo-movie-dune2",
            &sess.handle,
        )))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&PlaybackEventRequest {
            kind: PlaybackEventKind::Stop,
            position_ticks: 200_000_000,
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(stop.ok && !stop.handle_alive);
    let stopped_ctx: PlaybackContextResponse = client
        .get(hub.url("/api/hub/issues/playback-context"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stopped_sugg = stopped_ctx.suggestion.expect("recently stopped snapshot");
    assert_eq!(
        stopped_sugg.media_item_id.as_deref(),
        Some("demo-movie-dune2")
    );
    assert_eq!(stopped_sugg.position_label.as_deref(), Some("0:20"));
    assert!(!stopped_sugg.is_active_now);

    // Unknown demo item returns 404 not_playable
    let missing = client
        .get(hub.url(&player_paths::player_item("demo-does-not-exist")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        missing.json::<serde_json::Value>().await.unwrap()["code"],
        "not_playable"
    );
}
