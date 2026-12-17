use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::{
    extract::{Query, State},
    http::{header, HeaderMap, StatusCode, Uri},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Duration as ChronoDuration, SecondsFormat, Timelike, Utc};
use mchub_models::{EpgGuideResponse, PlayerItemResponse};
use mchub_server::{build_router, config::Config, state::AppState};
use tokio::net::TcpListener;

const ALICE_JF_TOKEN: &str = "mock-epg-alice-token-11112222";
const BOB_JF_TOKEN: &str = "mock-epg-bob-token-33334444";
const FORBIDDEN_ADMIN_KEY: &str = "forbidden-service-admin-api-key-9999";

struct TestHub {
    origin: String,
    _temp: tempfile::TempDir,
}

impl TestHub {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }
}

async fn spawn_hub(demo_mode: bool, jf_url: Option<String>, jf_api_key: Option<String>) -> TestHub {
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
    cfg.jellyfin_api_key = jf_api_key;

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
    assert_eq!(resp.status(), StatusCode::OK, "login failed for {user}");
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

#[derive(Default)]
struct MockEpgState {
    channels_hits: usize,
    programs_hits: usize,
    auth_headers: Vec<String>,
    channel_fields_seen: Vec<Option<String>>,
    program_fields_seen: Vec<Option<String>>,
    program_channel_batches: Vec<Vec<String>>,
    query_leaks: Vec<String>,
    fail_channels_status: Option<StatusCode>,
    channels_payload: Vec<serde_json::Value>,
    programs_payload: Vec<serde_json::Value>,
}

fn fields_include(q: &HashMap<String, String>, field: &str) -> bool {
    q.get("Fields").is_some_and(|raw| {
        raw.split(',')
            .any(|part| part.trim().eq_ignore_ascii_case(field))
    })
}

/// Mirrors Jellyfin's `DtoService`: `Tags` and `Genres` are only serialized when requested in `Fields`.
fn filter_dto_fields(
    mut item: serde_json::Value,
    q: &HashMap<String, String>,
) -> serde_json::Value {
    let want_tags = fields_include(q, "Tags");
    let want_genres = fields_include(q, "Genres");
    if let Some(obj) = item.as_object_mut() {
        if !want_tags {
            obj.remove("Tags");
        }
        if !want_genres {
            obj.remove("Genres");
        }
        if let Some(cur) = obj
            .get_mut("CurrentProgram")
            .and_then(|v| v.as_object_mut())
        {
            if !want_genres {
                cur.remove("Genres");
            }
        }
    }
    item
}

fn record_auth(state: &Arc<Mutex<MockEpgState>>, headers: &HeaderMap, uri: &Uri) {
    let mut guard = state.lock().unwrap();
    if let Some(q) = uri.query() {
        let lower = q.to_ascii_lowercase();
        if lower.contains("apikey")
            || lower.contains("api_key")
            || lower.contains(ALICE_JF_TOKEN)
            || lower.contains(BOB_JF_TOKEN)
            || lower.contains(FORBIDDEN_ADMIN_KEY)
        {
            guard.query_leaks.push(uri.to_string());
        }
    }
    let auth = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    guard.auth_headers.push(auth);
}

/// Applies Jellyfin-style `StartIndex` / `Limit` paging to a mock result set.
fn page_items(
    items: Vec<serde_json::Value>,
    q: &HashMap<String, String>,
) -> Vec<serde_json::Value> {
    let start = q
        .get("StartIndex")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = q
        .get("Limit")
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(usize::MAX);
    items.into_iter().skip(start).take(limit).collect()
}

async fn spawn_mock_jellyfin(initial: MockEpgState) -> (String, Arc<Mutex<MockEpgState>>) {
    let state = Arc::new(Mutex::new(initial));

    let app = Router::new()
        .route(
            "/Users/AuthenticateByName",
            post(|Json(body): Json<serde_json::Value>| async move {
                let uname = body["Username"].as_str().unwrap_or("alice");
                let (uid, token) = match uname {
                    "bob" => ("bob-user-id-0002", BOB_JF_TOKEN),
                    _ => ("alice-user-id-0001", ALICE_JF_TOKEN),
                };
                Json(serde_json::json!({
                    "AccessToken": token,
                    "User": {
                        "Id": uid,
                        "Name": uname,
                        "Policy": { "IsAdministrator": false, "IsDisabled": false }
                    }
                }))
            }),
        )
        .route(
            "/LiveTv/Channels",
            get(
                |State(st): State<Arc<Mutex<MockEpgState>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(q): Query<HashMap<String, String>>| async move {
                    record_auth(&st, &h, &u);
                    let (fail, items) = {
                        let mut guard = st.lock().unwrap();
                        guard.channels_hits += 1;
                        guard.channel_fields_seen.push(q.get("Fields").cloned());
                        (guard.fail_channels_status, guard.channels_payload.clone())
                    };
                    if let Some(code) = fail {
                        return code.into_response();
                    }
                    let total = items.len();
                    let page: Vec<serde_json::Value> = page_items(items, &q)
                        .into_iter()
                        .map(|item| filter_dto_fields(item, &q))
                        .collect();
                    Json(serde_json::json!({ "Items": page, "TotalRecordCount": total }))
                        .into_response()
                },
            ),
        )
        .route(
            "/LiveTv/Programs",
            get(
                |State(st): State<Arc<Mutex<MockEpgState>>>,
                 h: HeaderMap,
                 u: Uri,
                 Query(q): Query<HashMap<String, String>>| async move {
                    record_auth(&st, &h, &u);
                    let requested: Vec<String> = q
                        .get("ChannelIds")
                        .map(|raw| {
                            raw.split(',')
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default();
                    let requested_set: HashSet<&str> =
                        requested.iter().map(String::as_str).collect();
                    let items: Vec<serde_json::Value> = {
                        let mut guard = st.lock().unwrap();
                        guard.programs_hits += 1;
                        guard.program_fields_seen.push(q.get("Fields").cloned());
                        guard.program_channel_batches.push(requested.clone());
                        guard
                            .programs_payload
                            .iter()
                            .filter(|p| {
                                requested_set.is_empty()
                                    || p["ChannelId"]
                                        .as_str()
                                        .is_some_and(|cid| requested_set.contains(cid))
                            })
                            .cloned()
                            .collect()
                    };
                    let page: Vec<serde_json::Value> = page_items(items, &q)
                        .into_iter()
                        .map(|item| filter_dto_fields(item, &q))
                        .collect();
                    Json(serde_json::json!({ "Items": page })).into_response()
                },
            ),
        )
        .with_state(Arc::clone(&state));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (format!("http://{addr}"), state)
}

#[tokio::test]
async fn epg_requires_authentication() {
    let hub = spawn_hub(true, None, None).await;
    let client = reqwest::Client::new();

    let resp = client
        .get(hub.url("/api/hub/epg/guide"))
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn epg_rejects_invalid_hours_and_normalizes_buckets() {
    let hub = spawn_hub(true, None, None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alex", "demo").await;

    for bad in ["0", "25", "99", "-4", "abc", "6.5"] {
        let resp = client
            .get(hub.url(&format!("/api/hub/epg/guide?hours={bad}")))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::BAD_REQUEST,
            "expected 400 for hours={bad}"
        );
    }

    for (query, expected) in [
        ("", 6u32),
        ("?hours=1", 6),
        ("?hours=6", 6),
        ("?hours=7", 12),
        ("?hours=12", 12),
        ("?hours=18", 24),
        ("?hours=24", 24),
    ] {
        let resp = client
            .get(hub.url(&format!("/api/hub/epg/guide{query}")))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "query={query}");
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let body: EpgGuideResponse = resp.json().await.unwrap();
        assert_eq!(body.hours, expected, "query={query}");
    }
}

#[tokio::test]
async fn epg_demo_mode_windows_and_playable_channels() {
    let hub = spawn_hub(true, None, None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alex", "demo").await;

    for hours in [6u32, 12, 24] {
        let before = Utc::now();
        let resp = client
            .get(hub.url(&format!("/api/hub/epg/guide?hours={hours}")))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        let after = Utc::now();

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );

        let guide: EpgGuideResponse = resp.json().await.unwrap();
        assert!(guide.demo_mode);
        assert_eq!(guide.hours, hours);
        assert!(guide.jellyfin_error.is_none());
        assert!(
            guide.channels.len() >= 6,
            "expected at least 6 demo channels, got {}",
            guide.channels.len()
        );

        let win_start = DateTime::parse_from_rfc3339(&guide.window_start)
            .unwrap()
            .with_timezone(&Utc);
        let win_end = DateTime::parse_from_rfc3339(&guide.window_end)
            .unwrap()
            .with_timezone(&Utc);
        assert!(
            win_start.minute() == 0 || win_start.minute() == 30,
            "window_start must be half-hour aligned: {}",
            guide.window_start
        );
        assert_eq!(win_start.second(), 0);
        assert_eq!(win_end - win_start, ChronoDuration::hours(i64::from(hours)));
        assert!(win_start <= after);
        assert!(win_start + ChronoDuration::minutes(30) >= before - ChronoDuration::seconds(2));

        // Verify numeric channel order and full window coverage on every channel.
        let numbers: Vec<&str> = guide
            .channels
            .iter()
            .filter_map(|c| c.number.as_deref())
            .collect();
        assert_eq!(numbers[0], "4.1");
        assert!(numbers.contains(&"206"));
        assert!(numbers.contains(&"220"));
        assert!(numbers.contains(&"312"));

        for ch in &guide.channels {
            assert!(!ch.programs.is_empty(), "channel {} has no programs", ch.id);
            let first_start = DateTime::parse_from_rfc3339(&ch.programs.first().unwrap().start_at)
                .unwrap()
                .with_timezone(&Utc);
            let last_end = DateTime::parse_from_rfc3339(&ch.programs.last().unwrap().end_at)
                .unwrap()
                .with_timezone(&Utc);
            assert!(
                first_start <= win_start,
                "channel {} does not cover window_start",
                ch.id
            );
            assert!(
                last_end >= win_end,
                "channel {} does not cover full {hours}h window",
                ch.id
            );
        }

        if hours == 24 {
            let all_progs: Vec<_> = guide.channels.iter().flat_map(|c| &c.programs).collect();
            assert!(all_progs.iter().any(|p| p.is_live));
            assert!(all_progs.iter().any(|p| p.is_new));
            assert!(all_progs.iter().any(|p| p.is_movie));
            assert!(all_progs.iter().any(|p| p.is_sports));
            assert!(all_progs.iter().any(|p| p.is_news));
            assert!(all_progs.iter().any(|p| p.is_kids));
            assert!(all_progs
                .iter()
                .any(|p| p.category.as_deref() == Some("Documentary")));
            assert!(all_progs
                .iter()
                .all(|p| p.overview.as_deref().is_some_and(|o| !o.is_empty())));
            assert!(all_progs
                .iter()
                .all(|p| p.official_rating.as_deref().is_some_and(|r| !r.is_empty())));

            // Every single demo channel ID must resolve cleanly in the native player & image proxy!
            for ch in &guide.channels {
                let player_resp = client
                    .get(hub.url(&format!("/api/hub/media/{}/player", ch.id)))
                    .header(header::COOKIE, &cookie)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    player_resp.status(),
                    StatusCode::OK,
                    "demo channel {} must be playable via /player",
                    ch.id
                );
                let player_item: PlayerItemResponse = player_resp.json().await.unwrap();
                assert_eq!(player_item.item.id, ch.id);

                let img_url = ch
                    .image_url
                    .as_deref()
                    .expect("demo channel should expose image_url");
                let img_resp = client
                    .get(hub.url(img_url))
                    .header(header::COOKIE, &cookie)
                    .send()
                    .await
                    .unwrap();
                assert_eq!(
                    img_resp.status(),
                    StatusCode::OK,
                    "demo channel {} image_url {img_url} must resolve",
                    ch.id
                );
            }
        }
    }
}

#[tokio::test]
async fn epg_mock_jellyfin_auth_ordering_mapping_and_caching() {
    let now = Utc::now();
    let half_hour = 30 * 60;
    let aligned =
        DateTime::from_timestamp(now.timestamp().div_euclid(half_hour) * half_hour, 0).unwrap();
    let iso = |mins: i64| -> String {
        (aligned + ChronoDuration::minutes(mins)).to_rfc3339_opts(SecondsFormat::Secs, true)
    };

    let mock_state = MockEpgState {
        channels_payload: vec![
            serde_json::json!({
                "Id": "ch-12-1",
                "Name": "Fox 12",
                "ChannelNumber": "12.1"
            }),
            serde_json::json!({
                "Id": "ch-2-1",
                "Name": "ABC 2",
                "ChannelNumber": "2.1",
                "CurrentProgram": {
                    "Id": "prog-cur-fallback",
                    "Name": "Embedded Current Show",
                    "StartDate": iso(0),
                    "EndDate": iso(30),
                    "IsLive": true
                }
            }),
            serde_json::json!({
                "Id": "ch-4-1",
                "Name": "CBS 4",
                "Number": "4.1"
            }),
            serde_json::json!({
                "Id": "ch-beta",
                "Name": "Beta News"
            }),
            serde_json::json!({
                "Id": "ch-alpha",
                "Name": "Alpha News"
            }),
            serde_json::json!({
                "Id": "../evil-traversal",
                "Name": "Unsafe Channel",
                "ChannelNumber": "1.1"
            }),
        ],
        programs_payload: vec![
            serde_json::json!({
                "Id": "prog-late",
                "ChannelId": "ch-4-1",
                "Name": "Late Feature",
                "Overview": "An acclaimed sci-fi movie.",
                "StartDate": iso(90),
                "EndDate": iso(210),
                "IsMovie": true,
                "IsPremiere": true,
                "Genres": ["Sci-Fi"],
                "OfficialRating": "PG-13"
            }),
            serde_json::json!({
                "Id": "prog-early",
                "ChannelId": "ch-4-1",
                "Name": "Championship Live",
                "EpisodeTitle": "Finals Game 7",
                "Overview": "Live finals coverage.",
                "StartDate": iso(-15),
                "EndDate": iso(90),
                "IsLive": true,
                "IsNew": true,
                "IsSports": true,
                "OfficialRating": "TV-PG"
            }),
            serde_json::json!({
                "Id": "prog-out-of-window",
                "ChannelId": "ch-4-1",
                "Name": "Tomorrow Late",
                "StartDate": iso(60 * 30),
                "EndDate": iso(60 * 31)
            }),
            serde_json::json!({
                "Id": "prog-kids",
                "ChannelId": "ch-12-1",
                "Name": "Saturday Cartoons",
                "StartDate": iso(0),
                "EndDate": iso(60),
                "IsKids": true,
                "OfficialRating": "TV-Y7"
            }),
            serde_json::json!({
                "Id": "prog-news",
                "ChannelId": "ch-alpha",
                "Name": "World Desk",
                "StartDate": iso(0),
                "EndDate": iso(60),
                "IsNews": true,
                "IsLive": true
            }),
        ],
        ..Default::default()
    };

    let (jf_url, rec) = spawn_mock_jellyfin(mock_state).await;
    // Set demo_mode=true alongside jellyfin_url=Some(...) and a forbidden API key to prove:
    // 1. `player::is_demo_mode` is used (real Jellyfin wins when jellyfin_url is set)
    // 2. Caller's user access token is always used, NEVER the admin service API key.
    let hub = spawn_hub(true, Some(jf_url), Some(FORBIDDEN_ADMIN_KEY.to_string())).await;
    let client = reqwest::Client::new();
    let alice_cookie = login_cookie(&hub, &client, "alice", "pw").await;
    let bob_cookie = login_cookie(&hub, &client, "bob", "pw").await;

    let resp = client
        .get(hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers()
            .get(header::CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );

    let guide: EpgGuideResponse = resp.json().await.unwrap();
    assert!(!guide.demo_mode);
    assert!(guide.jellyfin_error.is_none());
    assert_eq!(guide.hours, 6);

    // Numeric ordering: 2.1 < 4.1 < 12.1 < unnumbered Alpha News < Beta News; unsafe channel dropped.
    let ordered_ids: Vec<&str> = guide.channels.iter().map(|c| c.id.as_str()).collect();
    assert_eq!(
        ordered_ids,
        vec!["ch-2-1", "ch-4-1", "ch-12-1", "ch-alpha", "ch-beta"]
    );
    for ch in &guide.channels {
        assert_eq!(
            ch.image_url.as_deref(),
            Some(format!("/api/hub/media/image/{}?max_width=160", ch.id)).as_deref()
        );
    }

    // Embedded CurrentProgram fallback preserved on ch-2-1.
    let ch2 = &guide.channels[0];
    assert_eq!(ch2.programs.len(), 1);
    assert_eq!(ch2.programs[0].title, "Embedded Current Show");
    assert!(ch2.programs[0].is_live);

    // Program mapping & chronological sort on ch-4-1; out-of-window program dropped.
    let ch4 = &guide.channels[1];
    assert_eq!(ch4.number.as_deref(), Some("4.1"));
    assert_eq!(ch4.programs.len(), 2);
    assert_eq!(ch4.programs[0].id, "prog-early");
    assert_eq!(
        ch4.programs[0].episode_title.as_deref(),
        Some("Finals Game 7")
    );
    assert_eq!(
        ch4.programs[0].overview.as_deref(),
        Some("Live finals coverage.")
    );
    assert!(ch4.programs[0].is_live);
    assert!(ch4.programs[0].is_new);
    assert!(ch4.programs[0].is_sports);
    assert_eq!(ch4.programs[0].category.as_deref(), Some("Sports"));
    assert_eq!(ch4.programs[0].official_rating.as_deref(), Some("TV-PG"));

    assert_eq!(ch4.programs[1].id, "prog-late");
    assert!(ch4.programs[1].is_movie);
    assert!(ch4.programs[1].is_new, "IsPremiere should map to is_new");
    assert_eq!(ch4.programs[1].category.as_deref(), Some("Sci-Fi"));
    assert_eq!(ch4.programs[1].official_rating.as_deref(), Some("PG-13"));

    // Verify auth headers used Alice's token and never leaked query params or admin API key.
    {
        let st = rec.lock().unwrap();
        assert_eq!(st.channels_hits, 1);
        assert_eq!(st.programs_hits, 1);
        assert!(
            st.query_leaks.is_empty(),
            "query leaks: {:?}",
            st.query_leaks
        );
        assert_eq!(st.auth_headers.len(), 2);
        for hdr in &st.auth_headers {
            assert!(hdr.starts_with("MediaBrowser "), "unexpected header: {hdr}");
            assert!(hdr.contains(ALICE_JF_TOKEN), "missing alice token: {hdr}");
            assert!(
                !hdr.contains(FORBIDDEN_ADMIN_KEY),
                "leaked admin key: {hdr}"
            );
        }
    }

    // Second request by Alice for hours=6 hits the 60s cache (no additional upstream requests).
    let cached_resp = client
        .get(hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cached_resp.status(), StatusCode::OK);
    let cached_guide: EpgGuideResponse = cached_resp.json().await.unwrap();
    assert_eq!(cached_guide, guide);
    {
        let st = rec.lock().unwrap();
        assert_eq!(st.channels_hits, 1, "expected positive cache hit");
        assert_eq!(st.programs_hits, 1, "expected positive cache hit");
    }

    // Different hours bucket (12h) for Alice fetches separately.
    let resp_12h = client
        .get(hub.url("/api/hub/epg/guide?hours=12"))
        .header(header::COOKIE, &alice_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_12h.status(), StatusCode::OK);
    {
        let st = rec.lock().unwrap();
        assert_eq!(st.channels_hits, 2);
        assert_eq!(st.programs_hits, 2);
    }

    // Different user (Bob) does NOT share Alice's per-user cache and sends Bob's own token.
    let resp_bob = client
        .get(hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &bob_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp_bob.status(), StatusCode::OK);
    {
        let st = rec.lock().unwrap();
        assert_eq!(st.channels_hits, 3);
        assert_eq!(st.programs_hits, 3);
        assert!(st.auth_headers.last().unwrap().contains(BOB_JF_TOKEN));
        assert!(!st
            .auth_headers
            .iter()
            .any(|h| h.contains(FORBIDDEN_ADMIN_KEY)));
    }
}

#[tokio::test]
async fn epg_mock_jellyfin_negative_cache_and_channel_batching() {
    // Part A: Upstream 500 triggers 10s negative cache.
    let fail_state = MockEpgState {
        fail_channels_status: Some(StatusCode::INTERNAL_SERVER_ERROR),
        ..Default::default()
    };
    let (fail_url, fail_rec) = spawn_mock_jellyfin(fail_state).await;
    let fail_hub = spawn_hub(false, Some(fail_url), None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&fail_hub, &client, "alice", "pw").await;

    let first = client
        .get(fail_hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let body1: EpgGuideResponse = first.json().await.unwrap();
    assert!(body1.channels.is_empty());
    assert!(body1.jellyfin_error.is_some());
    assert_eq!(fail_rec.lock().unwrap().channels_hits, 1);

    let second = client
        .get(fail_hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let body2: EpgGuideResponse = second.json().await.unwrap();
    assert!(body2.jellyfin_error.is_some());
    assert_eq!(
        fail_rec.lock().unwrap().channels_hits,
        1,
        "negative cache should prevent hammering failing upstream"
    );

    // Part B: 35 channels batch /LiveTv/Programs requests into 25 + 10 ChannelIds.
    let now = Utc::now();
    let half_hour = 30 * 60;
    let aligned =
        DateTime::from_timestamp(now.timestamp().div_euclid(half_hour) * half_hour, 0).unwrap();
    let start_iso = aligned.to_rfc3339_opts(SecondsFormat::Secs, true);
    let end_iso = (aligned + ChronoDuration::hours(1)).to_rfc3339_opts(SecondsFormat::Secs, true);

    let mut channels_payload = Vec::new();
    let mut programs_payload = Vec::new();
    for i in 1..=35 {
        let ch_id = format!("ch-{i:03}");
        channels_payload.push(serde_json::json!({
            "Id": ch_id,
            "Name": format!("Channel {i}"),
            "ChannelNumber": format!("{i}")
        }));
        programs_payload.push(serde_json::json!({
            "Id": format!("prog-{i:03}"),
            "ChannelId": ch_id,
            "Name": format!("Show on {i}"),
            "StartDate": start_iso,
            "EndDate": end_iso
        }));
    }

    let (batch_url, batch_rec) = spawn_mock_jellyfin(MockEpgState {
        channels_payload,
        programs_payload,
        ..Default::default()
    })
    .await;
    let batch_hub = spawn_hub(false, Some(batch_url), None).await;
    let batch_cookie = login_cookie(&batch_hub, &client, "alice", "pw").await;

    let resp = client
        .get(batch_hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &batch_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let guide: EpgGuideResponse = resp.json().await.unwrap();
    assert_eq!(guide.channels.len(), 35);
    assert!(guide.channels.iter().all(|c| c.programs.len() == 1));

    let st = batch_rec.lock().unwrap();
    assert_eq!(
        st.programs_hits, 2,
        "35 channels should issue 2 program batches"
    );
    let mut batch_sizes: Vec<usize> = st.program_channel_batches.iter().map(Vec::len).collect();
    batch_sizes.sort_unstable();
    assert_eq!(batch_sizes, vec![10, 25]);
}

fn aligned_half_hour_now() -> DateTime<Utc> {
    let half_hour = 30 * 60;
    DateTime::from_timestamp(Utc::now().timestamp().div_euclid(half_hour) * half_hour, 0).unwrap()
}

fn iso(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Secs, true)
}

#[tokio::test]
async fn epg_mock_jellyfin_returns_full_180_channel_lineup_for_24h() {
    let aligned = aligned_half_hour_now();
    let mut channels_payload = Vec::new();
    let mut programs_payload = Vec::new();
    // Reverse order: the guide must not depend on Jellyfin's own ordering.
    for i in (1..=180).rev() {
        let ch_id = format!("ch-{i:03}");
        channels_payload.push(serde_json::json!({
            "Id": ch_id,
            "Name": format!("Channel {i}"),
            "ChannelNumber": format!("{i}")
        }));
        for slot in 0..48 {
            let start = aligned + ChronoDuration::minutes(30 * slot);
            programs_payload.push(serde_json::json!({
                "Id": format!("prog-{i:03}-{slot:02}"),
                "ChannelId": ch_id,
                "Name": format!("Show {slot} on {i}"),
                "StartDate": iso(start),
                "EndDate": iso(start + ChronoDuration::minutes(30))
            }));
        }
    }

    let (jf_url, rec) = spawn_mock_jellyfin(MockEpgState {
        channels_payload,
        programs_payload,
        ..Default::default()
    })
    .await;
    let hub = spawn_hub(false, Some(jf_url), None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    let resp = client
        .get(hub.url("/api/hub/epg/guide?hours=24"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let guide: EpgGuideResponse = resp.json().await.unwrap();
    assert!(guide.jellyfin_error.is_none());
    assert_eq!(
        guide.channels.len(),
        180,
        "every Jellyfin channel is listed"
    );
    let numbers: Vec<String> = guide
        .channels
        .iter()
        .map(|c| c.number.clone().unwrap_or_default())
        .collect();
    let expected: Vec<String> = (1..=180).map(|i| i.to_string()).collect();
    assert_eq!(numbers, expected, "channels sorted by number");
    for ch in &guide.channels {
        assert_eq!(ch.programs.len(), 48, "full 24h of listings for {}", ch.id);
    }

    let st = rec.lock().unwrap();
    assert_eq!(st.channels_hits, 1);
    assert!(
        st.program_channel_batches.iter().all(|b| b.len() <= 10),
        "24h windows use narrower batches"
    );
    let batched: usize = st.program_channel_batches.iter().map(Vec::len).sum();
    assert_eq!(batched, 180);
}

#[tokio::test]
async fn epg_mock_jellyfin_pages_channels_and_dense_program_batches() {
    let aligned = aligned_half_hour_now();
    let mut channels_payload = Vec::new();
    let mut programs_payload = Vec::new();
    for i in 1..=600 {
        let ch_id = format!("ch-{i:03}");
        channels_payload.push(serde_json::json!({
            "Id": ch_id,
            "Name": format!("Channel {i}"),
            "ChannelNumber": format!("{i}")
        }));
        // Channels 1-25 share the first batch and carry 15-minute slots: 25 x 24 = 600 rows,
        // more than one 500-row page.
        let (slots, minutes) = if i <= 25 { (24, 15) } else { (1, 60) };
        for slot in 0..slots {
            let start = aligned + ChronoDuration::minutes(minutes * slot);
            programs_payload.push(serde_json::json!({
                "Id": format!("prog-{i:03}-{slot:02}"),
                "ChannelId": ch_id,
                "Name": format!("Show {slot} on {i}"),
                "StartDate": iso(start),
                "EndDate": iso(start + ChronoDuration::minutes(minutes))
            }));
        }
    }

    let (jf_url, rec) = spawn_mock_jellyfin(MockEpgState {
        channels_payload,
        programs_payload,
        ..Default::default()
    })
    .await;
    let hub = spawn_hub(false, Some(jf_url), None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    let resp = client
        .get(hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let guide: EpgGuideResponse = resp.json().await.unwrap();
    assert_eq!(guide.channels.len(), 600);
    for ch in &guide.channels[..25] {
        assert_eq!(ch.programs.len(), 24, "dense channel {} fully paged", ch.id);
    }
    assert!(guide.channels[25..].iter().all(|c| c.programs.len() == 1));

    let st = rec.lock().unwrap();
    assert_eq!(st.channels_hits, 2, "600 channels take two 500-row pages");
    assert_eq!(
        st.programs_hits, 25,
        "24 batches of 25 channels, the dense one needing a second page"
    );
}

#[tokio::test]
async fn epg_rate_limit_enforced() {
    let hub = spawn_hub(true, None, None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alex", "demo").await;

    for i in 0..30 {
        let resp = client
            .get(hub.url("/api/hub/epg/guide?hours=6"))
            .header(header::COOKIE, &cookie)
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "request {} within 30/min limit should succeed",
            i + 1
        );
    }

    let limited = client
        .get(hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
}

#[tokio::test]
async fn epg_mock_jellyfin_requests_channel_tags_and_program_genres() {
    let aligned = aligned_half_hour_now();
    let channels_payload = vec![
        serde_json::json!({
            "Id": "ch-espn",
            "Name": "US: ESPN HD",
            "ChannelNumber": "136",
            "Tags": ["National Sports", "national sports", "  "],
            "Genres": ["Sports"]
        }),
        serde_json::json!({
            "Id": "ch-f1",
            "Name": "F1 TV",
            "ChannelNumber": "159",
            "Tags": ["National Sports"]
        }),
        serde_json::json!({
            "Id": "ch-ca",
            "Name": "NBC Sports California",
            "ChannelNumber": "122",
            "Tags": ["Regional Sports"],
            "Genres": null
        }),
    ];
    let programs_payload = vec![
        serde_json::json!({
            "Id": "prog-espn",
            "ChannelId": "ch-espn",
            "Name": "SportsCenter",
            "StartDate": iso(aligned),
            "EndDate": iso(aligned + ChronoDuration::hours(1)),
            "IsSports": null,
            "Genres": null
        }),
        serde_json::json!({
            "Id": "prog-f1",
            "ChannelId": "ch-f1",
            "Name": "[F1] Formula 1 Racing",
            "StartDate": iso(aligned),
            "EndDate": iso(aligned + ChronoDuration::hours(2)),
            "Genres": ["Auto racing"]
        }),
        serde_json::json!({
            "Id": "prog-ca-talk",
            "ChannelId": "ch-ca",
            "Name": "Postgame Live",
            "StartDate": iso(aligned),
            "EndDate": iso(aligned + ChronoDuration::hours(1)),
            "Genres": ["Series", "Sports talk", "Table tennis"]
        }),
        serde_json::json!({
            "Id": "prog-ca-other",
            "ChannelId": "ch-ca",
            "Name": "Bathroom Makeover",
            "StartDate": iso(aligned + ChronoDuration::hours(1)),
            "EndDate": iso(aligned + ChronoDuration::hours(2)),
            "Genres": ["House/garden", "Consumer"]
        }),
    ];

    let (jf_url, rec) = spawn_mock_jellyfin(MockEpgState {
        channels_payload,
        programs_payload,
        ..Default::default()
    })
    .await;
    let hub = spawn_hub(false, Some(jf_url), None).await;
    let client = reqwest::Client::new();
    let cookie = login_cookie(&hub, &client, "alice", "pw").await;

    let resp = client
        .get(hub.url("/api/hub/epg/guide?hours=6"))
        .header(header::COOKIE, &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let guide: EpgGuideResponse = resp.json().await.unwrap();
    assert!(guide.jellyfin_error.is_none());
    assert_eq!(guide.channels.len(), 3);

    // Channel tags (M3U group-title) and genres are fetched, trimmed, and case-insensitively deduped.
    let ca = guide.channels.iter().find(|c| c.id == "ch-ca").unwrap();
    assert_eq!(ca.tags, vec!["Regional Sports"]);
    assert_eq!(ca.programs.len(), 2);
    assert!(
        ca.programs[0].is_sports,
        "secondary Sports talk / Table tennis genres must flip is_sports"
    );
    assert_eq!(
        ca.programs[0].genres,
        vec!["Series", "Sports talk", "Table tennis"]
    );
    assert_eq!(ca.programs[0].category.as_deref(), Some("Series"));
    assert!(!ca.programs[1].is_sports);

    let espn = guide.channels.iter().find(|c| c.id == "ch-espn").unwrap();
    assert_eq!(espn.tags, vec!["National Sports", "Sports"]);
    assert_eq!(espn.programs.len(), 1);
    assert!(!espn.programs[0].is_sports);
    assert!(espn.programs[0].genres.is_empty());

    let f1 = guide.channels.iter().find(|c| c.id == "ch-f1").unwrap();
    assert_eq!(f1.tags, vec!["National Sports"]);
    assert_eq!(f1.programs.len(), 1);
    assert!(
        f1.programs[0].is_sports,
        "Auto racing genre must flip is_sports even when Jellyfin IsSports is unset"
    );
    assert_eq!(f1.programs[0].genres, vec!["Auto racing"]);

    let st = rec.lock().unwrap();
    assert!(st
        .channel_fields_seen
        .iter()
        .all(|f| f.as_deref() == Some("Tags,Genres")));
    assert!(st
        .program_fields_seen
        .iter()
        .all(|f| f.as_deref() == Some("Overview,Genres")));
}
