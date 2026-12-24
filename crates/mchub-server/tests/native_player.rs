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
const MOCK_ADMIN_JF_TOKEN: &str = "mock-jf-admin-token-112233445566";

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
const ID_LIVE_UNSUPPORTED: &str = "55555555555555555555555555555551";
const ID_LIVE_BAD_URL: &str = "55555555555555555555555555555552";
const ID_PB_400: &str = "55555555555555555555555555555553";
const ID_SERIES_FAIL: &str = "55555555555555555555555555555554";
const ID_SEASON_FAIL: &str = "55555555555555555555555555555555";
const ID_LONG_SERIES: &str = "55555555555555555555555555555556";
const ID_SLOW_DIRECT: &str = "55555555555555555555555555555557";
const ID_SUB_ENCODE_TEXT: &str = "55555555555555555555555555555558";
const MOCK_LIVE_ID: &str = "e2329f4997b378e64ccf8fa396deb76e_af999c25a00715699361240d4c6c7a53_5689f6b9d05ca181fa6c5f1d58ded08a";
const MOCK_LIVE_UNSUPPORTED_ID: &str = "live-unsupported-ref-1";
const MOCK_LIVE_BAD_URL_ID: &str = "live-bad-url-ref-1";

fn long_ep_id(idx: usize) -> String {
    format!("a000000000000000000000000000{idx:04}")
}

fn live_ch_id(num: usize) -> String {
    format!("c000000000000000000000000000{num:04}")
}

async fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if cond() {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for condition after {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}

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
    live_consumers: HashMap<String, i64>,
    teardown_order: Vec<&'static str>,
    report_order: Vec<&'static str>,
    fail_stopped_with: Option<StatusCode>,
    fail_stopped_once_with: Option<StatusCode>,
    stopped_delay_ms: u64,
    /// Holds every Stopped report until the semaphore is closed.
    stopped_gate: Option<Arc<tokio::sync::Semaphore>>,
    last_playback_info_dto: Option<serde_json::Value>,
    playback_info_gate: Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>,
    playlist_range_headers: Vec<String>,
    system_config_hits: usize,
    live_channels_override: Option<Vec<serde_json::Value>>,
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
            || lower.contains(MOCK_ADMIN_JF_TOKEN)
        {
            guard.query_auth_leaks.push(uri.to_string());
        }
    }
    let ok = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.starts_with("MediaBrowser ")
                && (v.contains(MOCK_JF_TOKEN) || v.contains(MOCK_ADMIN_JF_TOKEN))
        });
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
                let (uid, token, is_admin) = match uname {
                    "bob" => ("77777777777777777777777777777777", MOCK_JF_TOKEN, false),
                    "admin" => (
                        "88888888888888888888888888888888",
                        MOCK_ADMIN_JF_TOKEN,
                        true,
                    ),
                    _ => ("667d0952f48841058982a6d122c5f108", MOCK_JF_TOKEN, false),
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
            "/Sessions/Logout",
            post(|State(r): State<Arc<Mutex<MockRecorder>>>| async move {
                r.lock().unwrap().teardown_order.push("logout");
                StatusCode::NO_CONTENT
            }),
        )
        .route(
            "/System/Configuration",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>| async move {
                r.lock().unwrap().system_config_hits += 1;
                (StatusCode::OK, "secret-config")
            }),
        )
        .route(
            "/Users/Me",
            get(|State(r): State<Arc<Mutex<MockRecorder>>>, h: HeaderMap, u: Uri| async move {
                check_upstream_auth(&r, &h, &u);
                let is_admin = h
                    .get(header::AUTHORIZATION)
                    .and_then(|v| v.to_str().ok())
                    .is_some_and(|v| v.contains(MOCK_ADMIN_JF_TOKEN));
                if is_admin {
                    return (
                        [(header::CONTENT_TYPE, "application/json")],
                        serde_json::json!({
                            "Id": "88888888888888888888888888888888",
                            "Name": "admin",
                            "Policy": { "IsAdministrator": true, "IsDisabled": false }
                        })
                        .to_string(),
                    );
                }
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
                        ID_ERR_NOT_ALLOWED
                        | ID_ERR_NO_STREAM
                        | ID_ERR_RATE_LIMIT
                        | ID_PB_400
                        | ID_SLOW_DIRECT
                        | ID_SUB_ENCODE_TEXT => {
                            format!(r#"{{"Id":"{id}","Name":"Test Movie","Type":"Movie"}}"#)
                        }
                        ID_LIVE_UNSUPPORTED | ID_LIVE_BAD_URL => {
                            format!(r#"{{"Id":"{id}","Name":"Live Err","Type":"TvChannel"}}"#)
                        }
                        ID_SERIES_FAIL => {
                            format!(r#"{{"Id":"{id}","Name":"Failing Series","Type":"Series"}}"#)
                        }
                        ID_SEASON_FAIL => format!(
                            r#"{{"Id":"{id}","Name":"Failing Season","Type":"Season","SeriesId":"{ID_SERIES_FAIL}"}}"#
                        ),
                        other if other.starts_with("a000000000000000000000000000") => {
                            let idx: u32 = other[28..].parse().unwrap_or(1);
                            serde_json::json!({
                                "Id": other,
                                "Name": format!("Episode {idx}"),
                                "Type": "Episode",
                                "SeriesId": ID_LONG_SERIES,
                                "SeriesName": "Long Runner",
                                "ParentIndexNumber": 1,
                                "IndexNumber": idx,
                            })
                            .to_string()
                        }
                        other if other.starts_with("c000000000000000000000000000") => {
                            let num: u32 = other[28..].parse().unwrap_or(1);
                            serde_json::json!({
                                "Id": other,
                                "Name": format!("Channel {num}"),
                                "Type": "TvChannel",
                                "ChannelNumber": num.to_string(),
                            })
                            .to_string()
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
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(q): Query<HashMap<String, String>>| async move {
                    check_upstream_auth(&r, &h, &u);
                    if q.get("seriesId").map(String::as_str) == Some(ID_SERIES_FAIL) {
                        return (
                            [(header::CONTENT_TYPE, "application/json")],
                            r#"{"Items":[]}"#.to_string(),
                        );
                    }
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        read_fixture("shows/nextup.json"),
                    )
                },
            ),
        )
        .route(
            "/Shows/{id}/Episodes",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>,
                 Query(q): Query<HashMap<String, String>>| async move {
                    check_upstream_auth(&r, &h, &u);
                    if id == ID_SERIES_FAIL {
                        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
                    }
                    if id == ID_LONG_SERIES {
                        let start: usize = q
                            .get("startIndex")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let limit: usize = q
                            .get("limit")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(200);
                        let total = 300usize;
                        let end = (start + limit).min(total);
                        let items: Vec<serde_json::Value> = (start..end)
                            .map(|i| {
                                serde_json::json!({
                                    "Id": long_ep_id(i),
                                    "Name": format!("Episode {i}"),
                                    "Type": "Episode",
                                    "SeriesId": ID_LONG_SERIES,
                                    "SeriesName": "Long Runner",
                                    "ParentIndexNumber": 1,
                                    "IndexNumber": i + 1,
                                })
                            })
                            .collect();
                        return Json(serde_json::json!({
                            "Items": items,
                            "TotalRecordCount": total,
                        }))
                        .into_response();
                    }
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        read_fixture("shows/episodes.json"),
                    )
                        .into_response()
                },
            ),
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
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(q): Query<HashMap<String, String>>| async move {
                    check_upstream_auth(&r, &h, &u);
                    if let Some(all) = r.lock().unwrap().live_channels_override.clone() {
                        let start: usize = q
                            .get("startIndex")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(0);
                        let limit: usize = q
                            .get("limit")
                            .and_then(|s| s.parse().ok())
                            .unwrap_or(500);
                        let total = all.len();
                        let end = (start + limit).min(total);
                        let slice = if start < total {
                            all[start..end].to_vec()
                        } else {
                            Vec::new()
                        };
                        return Json(serde_json::json!({
                            "Items": slice,
                            "TotalRecordCount": total,
                        }))
                        .into_response();
                    }
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        read_fixture("livetv/channels.json"),
                    )
                        .into_response()
                },
            ),
        )
        .route(
            "/LiveTv/Channels/{id}",
            get(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Path(id): Path<String>| async move {
                    check_upstream_auth(&r, &h, &u);
                    if let Some(rest) = id.strip_prefix("c000000000000000000000000000") {
                        let num: u32 = rest.parse().unwrap_or(1);
                        return Json(serde_json::json!({
                            "Id": id,
                            "Name": format!("Channel {num}"),
                            "Type": "TvChannel",
                            "ChannelNumber": num.to_string(),
                        }))
                        .into_response();
                    }
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        read_fixture("items/livetv-ch101.json"),
                    )
                        .into_response()
                },
            ),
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
                    r.lock().unwrap().last_playback_info_dto = Some(dto.clone());
                    let gate = r.lock().unwrap().playback_info_gate.clone();
                    if let Some((entered, release)) = gate {
                        entered.notify_one();
                        release.notified().await;
                    }
                    let body = match id.as_str() {
                        ID_DIRECT => read_fixture("playbackinfo/direct-play-2024__chrome_default.json"),
                        ID_SLOW_DIRECT => serde_json::json!({
                            "PlaySessionId": "slow-ps-1",
                            "MediaSources": [{
                                "Id": ID_SLOW_DIRECT,
                                "Container": "mp4",
                                "SupportsDirectPlay": true,
                                "MediaStreams": []
                            }]
                        })
                        .to_string(),
                        ID_SUB_ENCODE_TEXT => serde_json::json!({
                            "PlaySessionId": "sub-enc-ps-1",
                            "MediaSources": [{
                                "Id": ID_SUB_ENCODE_TEXT,
                                "Container": "mp4",
                                "SupportsDirectPlay": true,
                                "MediaStreams": [
                                    {
                                        "Type": "Subtitle",
                                        "Index": 3,
                                        "Codec": "subrip",
                                        "IsTextSubtitleStream": true,
                                        "DeliveryMethod": "Encode",
                                        "DeliveryUrl": "/Videos/55555555555555555555555555555558/55555555555555555555555555555558/Subtitles/3/0/Stream.vtt"
                                    },
                                    {
                                        "Type": "Subtitle",
                                        "Index": 4,
                                        "Codec": "pgssub",
                                        "IsTextSubtitleStream": false,
                                        "DeliveryMethod": "External",
                                        "DeliveryUrl": "/System/Configuration"
                                    }
                                ],
                                "MediaAttachments": [
                                    {
                                        "Index": 6,
                                        "FileName": "font.ttf",
                                        "MimeType": "font/ttf",
                                        "DeliveryUrl": "/System/Configuration"
                                    }
                                ]
                            }]
                        })
                        .to_string(),
                        ID_PB_400 => return StatusCode::BAD_REQUEST.into_response(),
                        ID_LIVE_UNSUPPORTED => {
                            *r.lock()
                                .unwrap()
                                .live_consumers
                                .entry(MOCK_LIVE_UNSUPPORTED_ID.to_string())
                                .or_insert(0) += 1;
                            serde_json::json!({
                                "PlaySessionId": "live-unsup-ps",
                                "MediaSources": [{
                                    "Id": "ms-live-unsup",
                                    "LiveStreamId": MOCK_LIVE_UNSUPPORTED_ID,
                                    "SupportsDirectPlay": false,
                                    "SupportsDirectStream": false,
                                    "SupportsTranscoding": false,
                                    "IsInfiniteStream": true
                                }]
                            })
                            .to_string()
                        }
                        ID_LIVE_BAD_URL => {
                            *r.lock()
                                .unwrap()
                                .live_consumers
                                .entry(MOCK_LIVE_BAD_URL_ID.to_string())
                                .or_insert(0) += 1;
                            serde_json::json!({
                                "PlaySessionId": "live-bad-ps",
                                "MediaSources": [{
                                    "Id": "ms-live-bad",
                                    "LiveStreamId": MOCK_LIVE_BAD_URL_ID,
                                    "SupportsTranscoding": true,
                                    "TranscodingSubProtocol": "hls",
                                    "TranscodingUrl": "/System/Configuration/master.m3u8",
                                    "IsInfiniteStream": true
                                }]
                            })
                            .to_string()
                        }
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
                            *r.lock()
                                .unwrap()
                                .live_consumers
                                .entry(MOCK_LIVE_ID.to_string())
                                .or_insert(0) += 1;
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
                 u: Uri,
                 Path(id): Path<String>| async move {
                    check_upstream_auth(&r, &h, &u);
                    if id == ID_SLOW_DIRECT {
                        let stream = futures::stream::unfold(0usize, |n| async move {
                            if n >= 200 {
                                return None;
                            }
                            if n > 0 {
                                tokio::time::sleep(Duration::from_millis(40)).await;
                            }
                            Some((Ok::<Bytes, std::io::Error>(Bytes::from(vec![0x55u8; 4096])), n + 1))
                        });
                        return Response::builder()
                            .status(StatusCode::OK)
                            .header(header::CONTENT_TYPE, "video/mp4")
                            .body(axum::body::Body::from_stream(stream))
                            .unwrap();
                    }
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
                    if rest.ends_with(".m3u8") {
                        let mut guard = r.lock().unwrap();
                        if h.contains_key(header::RANGE) || h.contains_key(header::IF_RANGE) {
                            guard.playlist_range_headers.push(rest.clone());
                        }
                    }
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
                        (4, "vtt") => (
                            StatusCode::OK,
                            [(header::CONTENT_TYPE, "text/vtt")],
                            "WEBVTT\n\n00:00:01.000 --> 00:00:03.000\nStyled cue\n".to_string(),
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
                    let mut guard = r.lock().unwrap();
                    guard.playing_bodies.push(body);
                    guard.report_order.push("playing");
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
                    let (delay_ms, gate, fail_status) = {
                        let mut guard = r.lock().unwrap();
                        guard.report_order.push("stopped_begin");
                        let once = guard.fail_stopped_once_with.take();
                        (
                            guard.stopped_delay_ms,
                            guard.stopped_gate.clone(),
                            once.or(guard.fail_stopped_with),
                        )
                    };
                    if let Some(gate) = gate {
                        let _ = gate.acquire().await;
                    }
                    if delay_ms > 0 {
                        tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                    }
                    let mut guard = r.lock().unwrap();
                    guard.stopped_bodies.push(body.clone());
                    guard.teardown_order.push("stopped");
                    guard.report_order.push("stopped");
                    if let Some(code) = fail_status {
                        return code;
                    }
                    if let Some(lsid) = body.get("LiveStreamId").and_then(|v| v.as_str()) {
                        *guard.live_consumers.entry(lsid.to_string()).or_insert(0) -= 1;
                    }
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
            post(
                |State(r): State<Arc<Mutex<MockRecorder>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(q): Query<HashMap<String, String>>| async move {
                    check_upstream_auth(&r, &h, &u);
                    let mut guard = r.lock().unwrap();
                    guard
                        .live_stream_closes
                        .push(u.query().unwrap_or("").to_string());
                    guard.teardown_order.push("live_close");
                    if let Some(lsid) = q.get("liveStreamId") {
                        *guard.live_consumers.entry(lsid.clone()).or_insert(0) -= 1;
                    }
                    StatusCode::NO_CONTENT
                },
            ),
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
    assert_eq!(
        oversized.json::<serde_json::Value>().await.unwrap()["code"],
        "payload_too_large"
    );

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

    // Multi Track HLS + cross-item replaces_handle (reports Stopped with stored position)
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
    {
        let guard = rec.lock().unwrap();
        assert_eq!(guard.active_encoding_deletes.len(), 0);
        assert_eq!(guard.stopped_bodies.len(), 1);
        assert_eq!(guard.stopped_bodies[0]["ItemId"], ID_DIRECT);
        assert_eq!(guard.stopped_bodies[0]["PositionTicks"], 650_000_000);
    }

    let master = client
        .get(hub.url(&player_paths::stream_hls_master(
            ID_MULTI,
            &multi_session.handle,
        )))
        .header(header::COOKIE, &alice_cookie)
        .header(header::RANGE, "bytes=0-15")
        .header(header::IF_RANGE, "\"etag-1\"")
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
        .header(header::RANGE, "bytes=0-15")
        .send()
        .await
        .unwrap();
    assert_eq!(main_resp.status(), StatusCode::OK);
    let main_text = main_resp.text().await.unwrap();
    let seg_rel = main_text
        .lines()
        .find(|l| l.starts_with("hls1/main/"))
        .expect("segment URI line in media playlist");
    let seg_resp = client
        .get(hub.url(&format!("{hls_base}{seg_rel}")))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(seg_resp.status(), StatusCode::OK);
    assert_eq!(
        seg_resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "video/mp4"
    );
    assert!(rec.lock().unwrap().playlist_range_headers.is_empty());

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
    let ass_track = multi_session
        .subtitle_tracks
        .iter()
        .find(|t| t.index == 4)
        .unwrap();
    assert_eq!(ass_track.renderer, SubtitleRenderer::Ass);
    assert_eq!(
        ass_track.vtt_url.as_deref(),
        Some(player_paths::subtitle(ID_MULTI, &multi_session.handle, 4, "vtt").as_str())
    );
    for (idx, ext, mime) in [
        (3, "js", "application/json"),
        (3, "vtt", "text/vtt; charset=utf-8"),
        (4, "ass", "text/plain; charset=utf-8"),
        (4, "vtt", "text/vtt; charset=utf-8"),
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
    let live_master = client
        .get(hub.url(&player_paths::stream_hls_master(
            ID_LIVE101,
            &live_session.handle,
        )))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let live_rel = live_master
        .lines()
        .find(|l| l.starts_with("live.m3u8"))
        .expect("live variant line");
    let live_m3u8 = client
        .get(hub.url(&format!("{live_base}{live_rel}")))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(live_m3u8.contains("hls/d7c9977dab5ad5d71bba45ba3d27c2e3/"));
    let live_seg_rel = live_m3u8
        .lines()
        .find(|l| l.starts_with("hls/"))
        .expect("live segment line");
    let live_seg = client
        .get(hub.url(&format!("{live_base}{live_seg_rel}")))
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
    {
        let guard = rec.lock().unwrap();
        // Successful Stopped already releases the single Jellyfin live-stream reference; no double Close.
        assert_eq!(guard.live_stream_closes.len(), 0);
        assert_eq!(guard.live_consumers.get(MOCK_LIVE_ID).copied(), Some(0));
    }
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
    wait_until(Duration::from_secs(2), || {
        rec.lock().unwrap().stopped_bodies.len() == stopped_before_logout + remaining_active
    })
    .await;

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
    assert_eq!(sess.subtitle_tracks[1].renderer, SubtitleRenderer::Ass);
    assert!(sess.subtitle_tracks[1].vtt_url.is_some());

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

#[tokio::test]
async fn live_stream_reference_accounting_and_burn_in_flag() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let sess1_cookie = login_cookie(&hub, &client, "alice", "pw").await;
    let sess2_cookie = login_cookie(&hub, &client, "alice", "pw").await;

    // Two concurrent sessions on the same live channel -> consumer count 2.
    let s1: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_LIVE101)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess1_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let s2: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_LIVE101)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess2_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        rec.lock()
            .unwrap()
            .live_consumers
            .get(MOCK_LIVE_ID)
            .copied(),
        Some(2)
    );

    // Stopping session 1 releases exactly one reference (consumer count 2 -> 1), leaving session 2 intact.
    client
        .post(hub.url(&player_paths::playback_events(ID_LIVE101, &s1.handle)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess1_cookie)
        .json(&serde_json::json!({ "kind": "stop" }))
        .send()
        .await
        .unwrap();
    {
        let guard = rec.lock().unwrap();
        assert_eq!(guard.live_consumers.get(MOCK_LIVE_ID).copied(), Some(1));
        assert!(guard.live_stream_closes.is_empty());
        assert_eq!(guard.stopped_bodies.len(), 1);
    }

    // Same-item live replace always releases one reference via /LiveStreams/Close (1 -> 2 -> 1)
    // and deletes active encodings without posting Stopped.
    let mut replace_req = chrome_start_req();
    replace_req.replaces_handle = Some(s2.handle.clone());
    replace_req.burn_in_subtitles = true;
    replace_req.subtitle_stream_index = Some(-1);
    let s2_new: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_LIVE101)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess2_cookie)
        .json(&replace_req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    {
        let guard = rec.lock().unwrap();
        assert_eq!(guard.live_consumers.get(MOCK_LIVE_ID).copied(), Some(1));
        assert_eq!(guard.live_stream_closes.len(), 1);
        assert_eq!(guard.active_encoding_deletes.len(), 1);
        assert_eq!(guard.stopped_bodies.len(), 1);
        assert_eq!(
            guard.last_playback_info_dto.as_ref().unwrap()["AlwaysBurnInSubtitleWhenTranscoding"],
            serde_json::json!(false)
        );
    }

    // If Stopped fails upstream with 500, fall back to POST /LiveStreams/Close.
    rec.lock().unwrap().fail_stopped_with = Some(StatusCode::INTERNAL_SERVER_ERROR);
    client
        .post(hub.url(&player_paths::playback_events(ID_LIVE101, &s2_new.handle)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess2_cookie)
        .json(&serde_json::json!({ "kind": "stop" }))
        .send()
        .await
        .unwrap();
    {
        let guard = rec.lock().unwrap();
        assert_eq!(guard.live_stream_closes.len(), 2);
        assert_eq!(guard.live_consumers.get(MOCK_LIVE_ID).copied(), Some(0));
    }
    rec.lock().unwrap().fail_stopped_with = None;

    // A one-off 500 from Stopped (Jellyfin 12.4 failing its ffmpeg teardown) is retried once. The
    // retry releases the live reference itself, so no /LiveStreams/Close fallback is sent.
    let s3: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_LIVE101)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess2_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let (stopped_before_retry, closes_before_retry) = {
        let mut guard = rec.lock().unwrap();
        assert_eq!(guard.live_consumers.get(MOCK_LIVE_ID).copied(), Some(1));
        guard.fail_stopped_once_with = Some(StatusCode::INTERNAL_SERVER_ERROR);
        (guard.stopped_bodies.len(), guard.live_stream_closes.len())
    };
    let stop_resp = client
        .post(hub.url(&player_paths::playback_events(ID_LIVE101, &s3.handle)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess2_cookie)
        .json(&serde_json::json!({ "kind": "stop" }))
        .send()
        .await
        .unwrap();
    assert_eq!(stop_resp.status(), StatusCode::OK);
    {
        let guard = rec.lock().unwrap();
        assert_eq!(guard.stopped_bodies.len(), stopped_before_retry + 2);
        assert_eq!(
            guard.stopped_bodies[stopped_before_retry]["PlaySessionId"],
            guard.stopped_bodies[stopped_before_retry + 1]["PlaySessionId"]
        );
        assert_eq!(guard.live_stream_closes.len(), closes_before_retry);
        assert_eq!(guard.live_consumers.get(MOCK_LIVE_ID).copied(), Some(0));
        assert!(guard.fail_stopped_once_with.is_none());
    }

    // Failed live starts after HTTP 200 release their LiveStreamId.
    let unsup = client
        .post(hub.url(&player_paths::playback_start(ID_LIVE_UNSUPPORTED)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess1_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap();
    assert_eq!(unsup.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        rec.lock()
            .unwrap()
            .live_consumers
            .get(MOCK_LIVE_UNSUPPORTED_ID)
            .copied(),
        Some(0)
    );

    let bad_url = client
        .post(hub.url(&player_paths::playback_start(ID_LIVE_BAD_URL)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &sess1_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap();
    assert_eq!(bad_url.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        rec.lock()
            .unwrap()
            .live_consumers
            .get(MOCK_LIVE_BAD_URL_ID)
            .copied(),
        Some(0)
    );
}

#[tokio::test]
async fn hls_query_allowlist_and_identifier_pinning() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    let vod: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_MULTI)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let hls_base = player_paths::stream_hls_base(ID_MULTI, &vod.handle);

    // Media playlist requested before master.m3u8 -> 404.
    assert_eq!(
        client
            .get(hub.url(&format!("{hls_base}main.m3u8")))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    let master_text = client
        .get(hub.url(&player_paths::stream_hls_master(ID_MULTI, &vod.handle)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    let main_rel = master_text
        .lines()
        .find(|l| l.starts_with("main.m3u8"))
        .unwrap();

    // Tampered VideoBitrate -> 404.
    let tampered = main_rel.replace("VideoBitrate=139616000", "VideoBitrate=999999999");
    assert_eq!(
        client
            .get(hub.url(&format!("{hls_base}{tampered}")))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Foreign LiveStreamId on VOD handle is stripped; MediaSourceId override is pinned.
    let overridden = main_rel.replace(
        &format!("MediaSourceId={ID_MULTI}"),
        "MediaSourceId=foreign-source-id",
    );
    let ok_resp = client
        .get(hub.url(&format!(
            "{hls_base}{overridden}&LiveStreamId=foreign-live-stream"
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(ok_resp.status(), StatusCode::OK);
    let main_query_sent = rec
        .lock()
        .unwrap()
        .hls_queries
        .iter()
        .rev()
        .find(|(p, _)| p == "main.m3u8")
        .unwrap()
        .1
        .clone();
    assert!(!main_query_sent
        .to_ascii_lowercase()
        .contains("livestreamid"));
    assert!(!main_query_sent.contains("foreign-source-id"));
    assert!(main_query_sent.contains(&format!("MediaSourceId={ID_MULTI}")));

    // Segment query tampering / duplicate runtimeTicks -> 404.
    let variant_q = main_rel.split_once('?').unwrap().1;
    assert_eq!(
        client
            .get(hub.url(&format!(
                "{hls_base}hls1/main/0.mp4?{variant_q}&runtimeTicks=0&runtimeTicks=1"
            )))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .get(hub.url(&format!(
                "{hls_base}hls1/main/0.mp4?{variant_q}&ExtraParam=1"
            )))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Live segment ignores arbitrary client query string upstream.
    let live: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_LIVE101)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let live_base = player_paths::stream_hls_base(ID_LIVE101, &live.handle);
    let seg_res = client
        .get(hub.url(&format!("{live_base}hls/dir1/seg0.mp4?VideoBitrate=999")))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(seg_res.status(), StatusCode::OK);
    let live_seg_q = rec
        .lock()
        .unwrap()
        .hls_queries
        .iter()
        .rev()
        .find(|(p, _)| p == "hls/dir1/seg0.mp4")
        .unwrap()
        .1
        .clone();
    assert_eq!(live_seg_q, "");
}

#[tokio::test]
async fn inflight_stream_cancelled_on_logout_and_concurrency_returns_rate_limited() {
    use futures::StreamExt;

    let (jf_url, _rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let alice_cookie = login_cookie(&hub, &client, "alice", "pw").await;
    let bob_cookie = login_cookie(&hub, &client, "bob", "pw").await;

    let initial_permits = hub.state.media_concurrency.available_global_permits();
    let sess: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_SLOW_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let resp = client
        .get(hub.url(&player_paths::stream_direct(ID_SLOW_DIRECT, &sess.handle)))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut stream = resp.bytes_stream();
    let first = stream.next().await.unwrap().unwrap();
    assert!(!first.is_empty());
    assert_eq!(
        hub.state.media_concurrency.available_global_permits(),
        initial_permits - 1
    );

    // Logging out aborts the in-flight pump promptly and releases the concurrency permit.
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
    let mut total_bytes = first.len();
    let drained = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) => total_bytes += b.len(),
                Err(_) => break,
            }
        }
    })
    .await;
    assert!(drained.is_ok(), "stream did not end promptly after logout");
    assert!(
        total_bytes < 200 * 4096,
        "stream unexpectedly delivered entire payload after logout ({total_bytes} bytes)"
    );
    drop(stream);
    wait_until(Duration::from_secs(2), || {
        hub.state.media_concurrency.available_global_permits() == initial_permits
    })
    .await;

    // Exhaust Bob's per-user permits and assert HTTP 429 with code == "rate_limited".
    let bob_sess: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &bob_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let mut held = Vec::new();
    while let Some(p) = hub
        .state
        .media_concurrency
        .try_acquire("77777777777777777777777777777777")
    {
        held.push(p);
    }
    let capped = client
        .get(hub.url(&player_paths::stream_direct(ID_DIRECT, &bob_sess.handle)))
        .header(header::COOKIE, &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(capped.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        capped.json::<serde_json::Value>().await.unwrap()["code"],
        "rate_limited"
    );
    drop(held);
}

#[tokio::test]
async fn tombstone_refuses_inflight_start_and_logout_is_nonblocking_and_ordered() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    // Seed an active handle and hold upstream Stopped until logout has answered, to confirm
    // logout does not wait for it while still sending Stopped strictly before /Sessions/Logout.
    let _existing: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let stopped_gate = Arc::new(tokio::sync::Semaphore::new(0));
    {
        let mut guard = rec.lock().unwrap();
        guard.playback_info_gate = Some((Arc::clone(&entered), Arc::clone(&release)));
        guard.stopped_gate = Some(Arc::clone(&stopped_gate));
    }

    let c_clone = client.clone();
    let start_url = hub.url(&player_paths::playback_start(ID_LIVE101));
    let origin = hub.origin.clone();
    let cookie_clone = cookie.clone();
    let inflight = tokio::spawn(async move {
        c_clone
            .post(start_url)
            .header(header::ORIGIN, origin)
            .header(header::COOKIE, cookie_clone)
            .json(&chrome_start_req())
            .send()
            .await
            .unwrap()
    });
    entered.notified().await;

    // Below the server's own 5 s teardown limit, which would end the wait for Stopped by itself.
    let logout_resp = tokio::time::timeout(
        Duration::from_secs(4),
        client
            .post(hub.url("/api/hub/auth/logout"))
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &cookie)
            .send(),
    )
    .await
    .expect("logout stalled waiting for Jellyfin teardown")
    .unwrap();
    assert_eq!(logout_resp.status(), StatusCode::OK);

    stopped_gate.close();
    release.notify_one();
    let start_resp = inflight.await.unwrap();
    assert_eq!(start_resp.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(hub.state.player.active_count(), 0);
    assert_eq!(
        rec.lock()
            .unwrap()
            .live_consumers
            .get(MOCK_LIVE_ID)
            .copied(),
        Some(0)
    );

    wait_until(Duration::from_secs(2), || {
        rec.lock().unwrap().teardown_order.contains(&"logout")
    })
    .await;
    {
        let order = &rec.lock().unwrap().teardown_order;
        let stop_pos = order.iter().position(|&e| e == "stopped").unwrap();
        let logout_pos = order.iter().position(|&e| e == "logout").unwrap();
        assert!(
            stop_pos < logout_pos,
            "expected stopped before logout: {order:?}"
        );
    }

    // Fresh session created after logout works normally.
    rec.lock().unwrap().playback_info_gate = None;
    let fresh_cookie = login_cookie(&hub, &client, "alice", "pw").await;
    let fresh = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &fresh_cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap();
    assert_eq!(fresh.status(), StatusCode::OK);
}

#[tokio::test]
async fn stop_in_flight_lands_before_next_start_on_same_device() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    let mut sessions = Vec::new();
    for item in [ID_DIRECT, ID_MULTI] {
        let sess: PlaybackSession = client
            .post(hub.url(&player_paths::playback_start(item)))
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &cookie)
            .json(&chrome_start_req())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        sessions.push(sess);
    }
    let (a, b) = (&sessions[0], &sessions[1]);

    // Item A's Stopped is slow upstream (Jellyfin kills the transcode first). Item B's Start
    // arrives meanwhile on the same McHub login, so the same Jellyfin device session: it must
    // land after the stop, or the stop would clear B's Now Playing.
    rec.lock().unwrap().stopped_delay_ms = 400;
    let stop_a = {
        let client = client.clone();
        let url = hub.url(&player_paths::playback_events(ID_DIRECT, &a.handle));
        let origin = hub.origin.clone();
        let cookie = cookie.clone();
        tokio::spawn(async move {
            client
                .post(url)
                .header(header::ORIGIN, origin)
                .header(header::COOKIE, cookie)
                .json(&serde_json::json!({ "kind": "stop", "position_ticks": 50_000_000 }))
                .send()
                .await
                .unwrap()
                .status()
        })
    };
    wait_until(Duration::from_secs(2), || {
        rec.lock().unwrap().report_order.contains(&"stopped_begin")
    })
    .await;
    let start_b = client
        .post(hub.url(&player_paths::playback_events(ID_MULTI, &b.handle)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&serde_json::json!({ "kind": "start", "position_ticks": 0, "is_paused": false }))
        .send()
        .await
        .unwrap();
    assert_eq!(start_b.status(), StatusCode::OK);
    assert_eq!(stop_a.await.unwrap(), StatusCode::OK);
    rec.lock().unwrap().stopped_delay_ms = 0;

    let order = rec.lock().unwrap().report_order.clone();
    let stopped = order.iter().rposition(|&e| e == "stopped").unwrap();
    let playing = order.iter().rposition(|&e| e == "playing").unwrap();
    assert!(
        stopped < playing,
        "expected item A's Stopped before item B's Start: {order:?}"
    );
}

#[tokio::test]
async fn minimal_events_preserve_stored_position_and_paused_state() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    let sess: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let ev_url = hub.url(&player_paths::playback_events(ID_DIRECT, &sess.handle));

    assert_eq!(
        client
            .post(&ev_url)
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &cookie)
            .json(&serde_json::json!({
                "kind": "pause",
                "position_ticks": 420_000_000,
                "is_paused": true
            }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Minimal ping must not reset position_ticks or is_paused.
    assert_eq!(
        client
            .post(&ev_url)
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &cookie)
            .body(r#"{"kind":"ping"}"#)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let ctx: PlaybackContextResponse = client
        .get(hub.url("/api/hub/issues/playback-context"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let suggestion = ctx.suggestion.unwrap();
    assert_eq!(suggestion.position_label.as_deref(), Some("0:42"));
    let snap = hub
        .state
        .player
        .latest_snapshot_for_user("667d0952f48841058982a6d122c5f108")
        .unwrap();
    assert!(snap.is_paused);

    // Partial volume_change preserves stored position and pause state in upstream Progress body.
    assert_eq!(
        client
            .post(&ev_url)
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &cookie)
            .json(&serde_json::json!({ "kind": "volume_change", "volume_level": 50 }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let prog = rec.lock().unwrap().progress_bodies.last().unwrap().clone();
    assert_eq!(prog["PositionTicks"], 420_000_000);
    assert_eq!(prog["IsPaused"], true);

    // Minimal stop preserves stored position in upstream Stopped body and snapshot.
    assert_eq!(
        client
            .post(&ev_url)
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &cookie)
            .body(r#"{"kind":"stop"}"#)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let stopped = rec.lock().unwrap().stopped_bodies.last().unwrap().clone();
    assert_eq!(stopped["PositionTicks"], 420_000_000);
    let ctx_after: PlaybackContextResponse = client
        .get(hub.url("/api/hub/issues/playback-context"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        ctx_after.suggestion.unwrap().position_label.as_deref(),
        Some("0:42")
    );
}

#[tokio::test]
async fn encode_subtitles_force_burn_in_and_hostile_delivery_urls_are_ignored() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    let mut req = chrome_start_req();
    req.capabilities.subtitles.pgs = true;
    req.burn_in_subtitles = false;
    let sess: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_SUB_ENCODE_TEXT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&req)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let text_enc = sess.subtitle_tracks.iter().find(|t| t.index == 3).unwrap();
    assert_eq!(text_enc.renderer, SubtitleRenderer::BurnIn);
    assert!(text_enc.events_url.is_none());
    assert!(text_enc.vtt_url.is_none());
    assert!(text_enc.source_url.is_none());

    let hostile_pgs = sess.subtitle_tracks.iter().find(|t| t.index == 4).unwrap();
    assert_eq!(hostile_pgs.renderer, SubtitleRenderer::BurnIn);
    assert!(hostile_pgs.source_url.is_none());

    // Hostile attachment DeliveryUrl falls back to constructed /Videos/{id}/{msid}/Attachments/{idx}.
    let att_resp = client
        .get(hub.url(&player_paths::attachment(
            ID_SUB_ENCODE_TEXT,
            &sess.handle,
            6,
        )))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(att_resp.status(), StatusCode::OK);
    assert_eq!(rec.lock().unwrap().system_config_hits, 0);
}

#[tokio::test]
async fn series_and_live_windows_error_mapping_body_limit_and_item_rate_limit() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    // Episode 250 in a 300-episode series produces a 200-entry window with correct neighbors.
    let ep250: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(&long_ep_id(250))))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ep250.episodes.len(), mchub_models::MAX_PLAYER_EPISODES);
    assert!(ep250.episodes.iter().any(|e| e.id == long_ep_id(250)));
    assert_eq!(ep250.previous.as_ref().unwrap().id, long_ep_id(249));
    assert_eq!(ep250.next.as_ref().unwrap().id, long_ep_id(251));

    // Live guide with 260 channels returned in reverse order is sorted numerically before windowing.
    let channels: Vec<serde_json::Value> = (1..=260)
        .rev()
        .map(|n| {
            serde_json::json!({
                "Id": live_ch_id(n),
                "Name": format!("Channel {n}"),
                "Type": "TvChannel",
                "ChannelNumber": n.to_string(),
            })
        })
        .collect();
    rec.lock().unwrap().live_channels_override = Some(channels);
    let ch1: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(&live_ch_id(1))))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ch1.episodes.len(), mchub_models::MAX_PLAYER_EPISODES);
    assert_eq!(ch1.episodes[0].id, live_ch_id(1));
    assert_eq!(ch1.previous.as_ref().unwrap().id, live_ch_id(260));
    assert_eq!(ch1.next.as_ref().unwrap().id, live_ch_id(2));
    rec.lock().unwrap().live_channels_override = None;

    // Series and Season fallback 500 map to 502 bad_gateway (not 404 not_playable).
    for id in [ID_SERIES_FAIL, ID_SEASON_FAIL] {
        let r = client
            .get(hub.url(&player_paths::player_item(id)))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::BAD_GATEWAY);
        assert_eq!(
            r.json::<serde_json::Value>().await.unwrap()["code"],
            "bad_gateway"
        );
    }

    // PlaybackInfo HTTP 400 maps to 502 bad_gateway.
    let pb400 = client
        .post(hub.url(&player_paths::playback_start(ID_PB_400)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap();
    assert_eq!(pb400.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        pb400.json::<serde_json::Value>().await.unwrap()["code"],
        "bad_gateway"
    );

    // Playback start body > 32 KiB returns JSON 413 payload_too_large.
    let huge_body = format!("{{\"media_source_id\":\"{}\"}}", "x".repeat(33 * 1024));
    let too_big = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(huge_body)
        .send()
        .await
        .unwrap();
    assert_eq!(too_big.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(
        too_big.json::<serde_json::Value>().await.unwrap()["code"],
        "payload_too_large"
    );

    // Trickplay msid query accepts dots matching is_safe_msid_segment.
    assert_eq!(
        client
            .get(hub.url(&format!(
                "{}?msid=source.v1_2-3",
                player_paths::trickplay_sheet(ID_DIRECT, 320, 0)
            )))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // Per-user GET /media/{id}/player limiter returns 429 rate_limited after 60 requests/min.
    let bob_cookie = login_cookie(&hub, &client, "bob", "pw").await;
    for _ in 0..60 {
        assert_eq!(
            client
                .get(hub.url(&player_paths::player_item(ID_DIRECT)))
                .header(header::COOKIE, &bob_cookie)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    let limited = client
        .get(hub.url(&player_paths::player_item(ID_DIRECT)))
        .header(header::COOKIE, &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        limited.json::<serde_json::Value>().await.unwrap()["code"],
        "rate_limited"
    );
}

#[tokio::test]
async fn auth_csrf_session_isolation_eviction_and_revocation_paths() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let fake_handle = "0".repeat(32);

    // Unauthenticated requests return 401 on representative player routes.
    for (method, path) in [
        (Method::GET, player_paths::player_item(ID_DIRECT)),
        (Method::POST, player_paths::playback_start(ID_DIRECT)),
        (
            Method::POST,
            player_paths::playback_events(ID_DIRECT, &fake_handle),
        ),
        (
            Method::GET,
            player_paths::stream_direct(ID_DIRECT, &fake_handle),
        ),
        (
            Method::GET,
            player_paths::stream_hls_master(ID_MULTI, &fake_handle),
        ),
        (Method::GET, player_paths::bitrate_test(65536)),
    ] {
        let r = client
            .request(method.clone(), hub.url(&path))
            .header(header::ORIGIN, &hub.origin)
            .send()
            .await
            .unwrap();
        assert_eq!(r.status(), StatusCode::UNAUTHORIZED, "{method} {path}");
    }

    let alice_s1 = login_cookie(&hub, &client, "alice", "pw").await;
    let alice_s2 = login_cookie(&hub, &client, "alice", "pw").await;
    let bob_cookie = login_cookie(&hub, &client, "bob", "pw").await;
    let admin_cookie = login_cookie(&hub, &client, "admin", "pw").await;

    let h1: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_s1)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // CSRF rejection on POST events (missing Origin and cross-origin).
    let no_origin = client
        .post(hub.url(&player_paths::playback_events(ID_DIRECT, &h1.handle)))
        .header(header::COOKIE, &alice_s1)
        .body(r#"{"kind":"ping"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(no_origin.status(), StatusCode::FORBIDDEN);
    let evil_origin = client
        .post(hub.url(&player_paths::playback_events(ID_DIRECT, &h1.handle)))
        .header(header::ORIGIN, "https://evil.example")
        .header(header::COOKIE, &alice_s1)
        .body(r#"{"kind":"ping"}"#)
        .send()
        .await
        .unwrap();
    assert_eq!(evil_origin.status(), StatusCode::FORBIDDEN);

    // Same user's handle from a different session -> 404 handle_expired.
    let cross_sess = client
        .get(hub.url(&player_paths::stream_direct(ID_DIRECT, &h1.handle)))
        .header(header::COOKIE, &alice_s2)
        .send()
        .await
        .unwrap();
    assert_eq!(cross_sess.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        cross_sess.json::<serde_json::Value>().await.unwrap()["code"],
        "handle_expired"
    );

    // replaces_handle targeting a foreign handle is ignored.
    let mut foreign_replace = chrome_start_req();
    foreign_replace.replaces_handle = Some(h1.handle.clone());
    let bob_sess: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &bob_cookie)
        .json(&foreign_replace)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(rec.lock().unwrap().stopped_bodies.is_empty());
    assert!(rec.lock().unwrap().active_encoding_deletes.is_empty());
    assert_eq!(
        client
            .head(hub.url(&player_paths::stream_direct(ID_DIRECT, &h1.handle)))
            .header(header::COOKIE, &alice_s1)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );

    // 7th handle for Alice via the API evicts the oldest (h1).
    let mut alice_handles = vec![h1.handle.clone()];
    for _ in 0..mchub_models::MAX_PLAYER_HANDLES_PER_USER {
        let s: PlaybackSession = client
            .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &alice_s1)
            .json(&chrome_start_req())
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        alice_handles.push(s.handle);
    }
    let evicted_check = client
        .head(hub.url(&player_paths::stream_direct(ID_DIRECT, &alice_handles[0])))
        .header(header::COOKIE, &alice_s1)
        .send()
        .await
        .unwrap();
    assert_eq!(evicted_check.status(), StatusCode::NOT_FOUND);
    assert_eq!(rec.lock().unwrap().stopped_bodies.len(), 1);
    assert_eq!(
        hub.state.player.active_count(),
        mchub_models::MAX_PLAYER_HANDLES_PER_USER + 1
    );

    // revoke-others from alice_s2 stops all 6 handles bound to alice_s1.
    let stopped_before_revoke = rec.lock().unwrap().stopped_bodies.len();
    let revoke_resp = client
        .post(hub.url("/api/hub/auth/sessions/revoke-others"))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_s2)
        .send()
        .await
        .unwrap();
    assert_eq!(revoke_resp.status(), StatusCode::OK);
    wait_until(Duration::from_secs(2), || {
        rec.lock().unwrap().stopped_bodies.len()
            == stopped_before_revoke + mchub_models::MAX_PLAYER_HANDLES_PER_USER
    })
    .await;

    // Admin ban stops Bob's active handle.
    let _ = bob_sess;
    let stopped_before_ban = rec.lock().unwrap().stopped_bodies.len();
    let ban_resp = client
        .post(hub.url("/api/hub/admin/bans"))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &admin_cookie)
        .json(&serde_json::json!({
            "user_id": "77777777777777777777777777777777",
            "reason": "test ban"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ban_resp.status(), StatusCode::OK);
    wait_until(Duration::from_secs(2), || {
        rec.lock().unwrap().stopped_bodies.len() == stopped_before_ban + 1
    })
    .await;

    // Account deletion stops Alice's active handle on alice_s2.
    let _alice_live: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_s2)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stopped_before_del = rec.lock().unwrap().stopped_bodies.len();
    let del_resp = client
        .post(hub.url("/api/hub/account/delete"))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &alice_s2)
        .json(&serde_json::json!({
            "confirm_username": "alice",
            "password": "pw"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);
    wait_until(Duration::from_secs(2), || {
        rec.lock().unwrap().stopped_bodies.len() == stopped_before_del + 1
    })
    .await;
    assert_eq!(hub.state.player.active_count(), 0);
}

#[tokio::test]
async fn perf_caches_conditional_304_series_reuse_and_auth_invalidation() {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let users_me_hits = Arc::new(AtomicUsize::new(0));
    let live_guide_hits = Arc::new(AtomicUsize::new(0));
    let series_episodes_hits = Arc::new(AtomicUsize::new(0));
    let range_leaks = Arc::new(AtomicUsize::new(0));

    let me_hits_c = Arc::clone(&users_me_hits);
    let guide_hits_c = Arc::clone(&live_guide_hits);
    let ep_hits_c = Arc::clone(&series_episodes_hits);
    let range_leaks_tp = Arc::clone(&range_leaks);
    let range_leaks_img = Arc::clone(&range_leaks);

    let mock_jf = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|Json(body): Json<serde_json::Value>| async move {
                let uname = body["Username"].as_str().unwrap_or("alice");
                let (uid, token, is_admin) = if uname == "admin" {
                    (
                        "88888888888888888888888888888888",
                        MOCK_ADMIN_JF_TOKEN,
                        true,
                    )
                } else {
                    ("667d0952f48841058982a6d122c5f108", MOCK_JF_TOKEN, false)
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
            get(move |h: HeaderMap| {
                let me_hits = Arc::clone(&me_hits_c);
                async move {
                    me_hits.fetch_add(1, Ordering::SeqCst);
                    let is_admin = h
                        .get(header::AUTHORIZATION)
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|v| v.contains(MOCK_ADMIN_JF_TOKEN));
                    if is_admin {
                        return Json(serde_json::json!({
                            "Id": "88888888888888888888888888888888",
                            "Name": "admin",
                            "Policy": { "IsAdministrator": true, "IsDisabled": false }
                        }))
                        .into_response();
                    }
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        read_fixture("users/me.json"),
                    )
                        .into_response()
                }
            }),
        )
        .route(
            "/Items/{id}",
            get(|Path(id): Path<String>| async move {
                let body = match id.as_str() {
                    ID_DIRECT => read_fixture("items/direct-play-2024.json"),
                    ID_LIVE101 => read_fixture("items/livetv-ch101.json"),
                    ID_SERIES => read_fixture("items/test-show-2020.json"),
                    ID_EP1 => read_fixture("items/test-show-s01e01-pilot.json"),
                    _ => return StatusCode::NOT_FOUND.into_response(),
                };
                ([(header::CONTENT_TYPE, "application/json")], body).into_response()
            }),
        )
        .route(
            "/MediaSegments/{id}",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    r#"{"Items":[]}"#,
                )
            }),
        )
        .route(
            "/Shows/NextUp",
            get(|| async {
                // Empty NextUp forces Series fallback to /Shows/{id}/Episodes.
                Json(serde_json::json!({ "Items": [] }))
            }),
        )
        .route(
            "/Shows/{id}/Episodes",
            get(move || {
                let ep_hits = Arc::clone(&ep_hits_c);
                async move {
                    ep_hits.fetch_add(1, Ordering::SeqCst);
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        read_fixture("shows/episodes.json"),
                    )
                }
            }),
        )
        .route(
            "/LiveTv/Channels/{id}",
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    read_fixture("items/livetv-ch101.json"),
                )
            }),
        )
        .route(
            "/LiveTv/Programs",
            get(|| async { Json(serde_json::json!({ "Items": [] })) }),
        )
        .route(
            "/LiveTv/Channels",
            get(move || {
                let guide_hits = Arc::clone(&guide_hits_c);
                async move {
                    guide_hits.fetch_add(1, Ordering::SeqCst);
                    (
                        [(header::CONTENT_TYPE, "application/json")],
                        read_fixture("livetv/channels.json"),
                    )
                }
            }),
        )
        .route(
            "/Videos/{id}/Trickplay/{w}/{file}",
            get(move |h: HeaderMap| {
                let range_leaks = Arc::clone(&range_leaks_tp);
                async move {
                    if h.contains_key(header::RANGE) {
                        range_leaks.fetch_add(1, Ordering::SeqCst);
                    }
                    if h.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok())
                        == Some("\"tp-etag-1\"")
                    {
                        return Response::builder()
                            .status(StatusCode::NOT_MODIFIED)
                            .header(header::ETAG, "\"tp-etag-1\"")
                            .header(header::LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "image/jpeg")
                        .header(header::ETAG, "\"tp-etag-1\"")
                        .header(header::LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                        .body(axum::body::Body::from(vec![0xff, 0xd8, 0xff, 0xd9]))
                        .unwrap()
                }
            }),
        )
        .route(
            "/Items/{id}/Images/{*rest}",
            get(move |h: HeaderMap| {
                let range_leaks = Arc::clone(&range_leaks_img);
                async move {
                    if h.contains_key(header::RANGE) {
                        range_leaks.fetch_add(1, Ordering::SeqCst);
                    }
                    if h.get(header::IF_NONE_MATCH).and_then(|v| v.to_str().ok())
                        == Some("\"img-etag-1\"")
                    {
                        return Response::builder()
                            .status(StatusCode::NOT_MODIFIED)
                            .header(header::ETAG, "\"img-etag-1\"")
                            .header(header::LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                            .body(axum::body::Body::empty())
                            .unwrap();
                    }
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(header::CONTENT_TYPE, "image/jpeg")
                        .header(header::ETAG, "\"img-etag-1\"")
                        .header(header::LAST_MODIFIED, "Wed, 21 Oct 2026 07:28:00 GMT")
                        .body(axum::body::Body::from(vec![0xff, 0xd8, 0xff, 0xd9]))
                        .unwrap()
                }
            }),
        )
        .route(
            "/Sessions/Logout",
            post(|| async { StatusCode::NO_CONTENT }),
        );

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let jf_url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, mock_jf).await;
    });

    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    // 1. user_prefs cache: first /player fetches /Users/Me once; second /player hits cache (0 new calls).
    let r1 = client
        .get(hub.url(&player_paths::player_item(ID_DIRECT)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r1.status(), StatusCode::OK);
    assert_eq!(users_me_hits.load(Ordering::SeqCst), 1);

    let r2 = client
        .get(hub.url(&player_paths::player_item(ID_DIRECT)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(r2.status(), StatusCode::OK);
    assert_eq!(
        users_me_hits.load(Ordering::SeqCst),
        1,
        "second /player call must hit user_prefs cache"
    );

    // 2. live_guide cache: second Live TV /player call reuses cached sorted guide.
    let live1 = client
        .get(hub.url(&player_paths::player_item(ID_LIVE101)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(live1.status(), StatusCode::OK);
    assert_eq!(live_guide_hits.load(Ordering::SeqCst), 1);

    let live2 = client
        .get(hub.url(&player_paths::player_item(ID_LIVE101)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(live2.status(), StatusCode::OK);
    assert_eq!(
        live_guide_hits.load(Ordering::SeqCst),
        1,
        "second live TV /player call must hit live_guide cache"
    );

    // 3. Series with empty NextUp reuses fetched episodes (hits /Shows/{id}/Episodes only ONCE).
    let series_resp: PlayerItemResponse = client
        .get(hub.url(&player_paths::player_item(ID_SERIES)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(series_resp.item.id, ID_EP1);
    assert_eq!(
        series_episodes_hits.load(Ordering::SeqCst),
        1,
        "Series fallback must reuse fetched episodes without a duplicate /Shows/{{id}}/Episodes fetch"
    );

    // 4. Conditional 304 Not Modified + ETag/Last-Modified passthrough (and no Range forwarding)
    // on trickplay, chapter images, and /api/hub/media/image/{id}.
    for (url, expected_etag) in [
        (
            hub.url(&player_paths::trickplay_sheet(ID_DIRECT, 320, 0)),
            "\"tp-etag-1\"",
        ),
        (
            hub.url(&player_paths::chapter_image(ID_DIRECT, 0)),
            "\"img-etag-1\"",
        ),
        (
            hub.url(&player_paths::image(ID_DIRECT, "primary")),
            "\"img-etag-1\"",
        ),
    ] {
        let first = client
            .get(&url)
            .header(header::COOKIE, &cookie)
            .header(header::RANGE, "bytes=0-1")
            .send()
            .await
            .unwrap();
        assert_eq!(first.status(), StatusCode::OK, "url={url}");
        assert_eq!(
            first
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok()),
            Some(expected_etag),
            "url={url}"
        );
        assert!(
            first.headers().contains_key(header::LAST_MODIFIED),
            "url={url}"
        );

        let revalidated = client
            .get(&url)
            .header(header::COOKIE, &cookie)
            .header(header::IF_NONE_MATCH, expected_etag)
            .header(header::RANGE, "bytes=0-1")
            .send()
            .await
            .unwrap();
        assert_eq!(revalidated.status(), StatusCode::NOT_MODIFIED, "url={url}");
        assert_eq!(
            revalidated
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok()),
            Some(expected_etag),
            "url={url}"
        );
        assert!(revalidated.bytes().await.unwrap().is_empty(), "url={url}");
    }
    assert_eq!(
        range_leaks.load(Ordering::SeqCst),
        0,
        "Range header must never be forwarded to trickplay, chapter, or item image endpoints"
    );

    // 5. Logout immediately invalidates AuthSessionCache AND per-user player caches (zero lag).
    let logout = client
        .post(hub.url("/api/hub/auth/logout"))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(logout.status(), StatusCode::OK);

    // Reusing the logged-out cookie must fail immediately with 401 (no stale cache window).
    let after_logout = client
        .get(hub.url(&player_paths::player_item(ID_DIRECT)))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(after_logout.status(), StatusCode::UNAUTHORIZED);

    // Logging in again refreshes user_prefs cache because logout invalidated it.
    let cookie2 = login_cookie(&hub, &client, "alice", "pw").await;
    let after_relogin = client
        .get(hub.url(&player_paths::player_item(ID_DIRECT)))
        .header(header::COOKIE, &cookie2)
        .send()
        .await
        .unwrap();
    assert_eq!(after_relogin.status(), StatusCode::OK);
    assert_eq!(
        users_me_hits.load(Ordering::SeqCst),
        2,
        "logout must invalidate cached user_prefs"
    );

    // Admin ban immediately invalidates AuthSessionCache with zero lag.
    let admin_cookie = login_cookie(&hub, &client, "admin", "pw").await;
    let ban_resp = client
        .post(hub.url("/api/hub/admin/bans"))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &admin_cookie)
        .json(&serde_json::json!({
            "user_id": "667d0952f48841058982a6d122c5f108",
            "reason": "immediate cache invalidation check"
        }))
        .send()
        .await
        .unwrap();
    assert_eq!(ban_resp.status(), StatusCode::OK);
    let after_ban = client
        .get(hub.url(&player_paths::player_item(ID_DIRECT)))
        .header(header::COOKIE, &cookie2)
        .send()
        .await
        .unwrap();
    assert!(
        matches!(
            after_ban.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        ),
        "banned user must be rejected immediately, got {}",
        after_ban.status()
    );
}

#[tokio::test]
async fn playback_stop_drops_cached_home_so_up_next_refreshes() {
    let (jf_url, rec) = spawn_mock_jellyfin().await;
    let hub = spawn_hub(false, Some(jf_url)).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;
    let me: mchub_models::SessionResponse = client
        .get(hub.url("/api/hub/auth/me"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let user_id = me.user.id;
    let cached_home = || mchub_models::MediaHomeResponse {
        jellyfin_online: true,
        jellyfin_server_name: Some("Mock".to_string()),
        jellyfin_version: Some("12.4.0".to_string()),
        jellyfin_error: None,
        counts: mchub_models::HubCounts::default(),
        library: mchub_models::LibrarySummary::default(),
        continue_watching: Vec::new(),
        up_next: Vec::new(),
        recent_movies: Vec::new(),
        recent_shows: Vec::new(),
        live_channels: Vec::new(),
        upcoming_drops: Vec::new(),
    };

    let sess: PlaybackSession = client
        .post(hub.url(&player_paths::playback_start(ID_DIRECT)))
        .header(header::ORIGIN, &hub.origin)
        .header(header::COOKIE, &cookie)
        .json(&chrome_start_req())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let stop = || {
        client
            .post(hub.url(&player_paths::playback_events(ID_DIRECT, &sess.handle)))
            .header(header::ORIGIN, &hub.origin)
            .header(header::COOKIE, &cookie)
            .json(&serde_json::json!({ "kind": "stop", "position_ticks": 50_000_000 }))
            .send()
    };

    // Home cached while the episode played must not outlive the Stopped report: Jellyfin
    // has just moved it to Continue watching or advanced the show's Up next.
    hub.state.media_home_cache.set(&user_id, cached_home());
    assert_eq!(stop().await.unwrap().status(), StatusCode::OK);
    assert_eq!(rec.lock().unwrap().stopped_bodies.len(), 1);
    assert!(hub.state.media_home_cache.get_fresh(&user_id).is_none());

    // Repeating the stop reports nothing upstream and leaves a fresh cache alone.
    hub.state.media_home_cache.set(&user_id, cached_home());
    assert_eq!(stop().await.unwrap().status(), StatusCode::OK);
    assert_eq!(rec.lock().unwrap().stopped_bodies.len(), 1);
    assert!(hub.state.media_home_cache.get_fresh(&user_id).is_some());
}
