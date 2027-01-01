//! Starting a video (`/play`, `/watch`, `/prefetch`, `/segments`, captions) against a scripted
//! YouTube and scripted community services.

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use futures::future::BoxFuture;
use mchub_models::{TubeSegmentsResponse, TubeWatchResponse};
use mchub_server::crypto::Crypto;
use mchub_server::{build_router, config::Config, state::AppState};
use mchub_youtube::innertube::transport::{HttpReply, HttpRequest, Transport};
use mchub_youtube::{JscMode, YouTubeEngine, YouTubeEngineConfig, YouTubeError};
use reqwest::{Method, StatusCode};
use serde::de::DeserializeOwned;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::net::TcpListener;
use tokio::sync::watch;

const VID: &str = "AbCdEfGhIjK";
const RELATED: &str = "ZyXwVuTsRqP";
/// A broadcast that only HLS can play.
const ON_AIR: &str = "OnAirNowXyz";

/// Answers at once and keeps a list of what it was asked.
#[derive(Default)]
struct FakeYouTube {
    asked: Mutex<Vec<String>>,
}

impl FakeYouTube {
    fn count(&self, endpoint: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|a| *a == endpoint).count()
    }
}

impl Transport for FakeYouTube {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpReply, YouTubeError>> {
        let path = request.url.split('?').next().unwrap_or_default();
        let endpoint = path.rsplit('/').next().unwrap_or_default().to_string();
        let body = request.body.unwrap_or_default();
        let answer = match endpoint.as_str() {
            "player" if body["videoId"] == ON_AIR => on_air().to_string(),
            "player" => player(body["videoId"].as_str().unwrap()).to_string(),
            "next" => include_str!("../../mchub-youtube/tests/fixtures/next.json").to_string(),
            "timedtext" => "WEBVTT\n\n00:00.000 --> 00:01.000\nHello\n".to_string(),
            other => panic!("nobody was expected to ask for {other}"),
        };
        self.asked.lock().unwrap().push(endpoint);
        Box::pin(async move {
            Ok(HttpReply {
                status: 200,
                body: answer.into(),
                ..Default::default()
            })
        })
    }
}

fn player(video_id: &str) -> Value {
    let expire = chrono::Utc::now().timestamp() + 21_540;
    let format = |itag: u32, mime: &str| {
        json!({
            "itag": itag,
            "url": format!("https://rr1---sn-a.googlevideo.com/videoplayback?expire={expire}&itag={itag}"),
            "mimeType": mime,
            "bitrate": 100_000, "width": 1280, "height": 720, "fps": 25,
            "qualityLabel": "720p", "contentLength": "9000000", "approxDurationMs": "213000",
            "initRange": {"start": "0", "end": "700"},
            "indexRange": {"start": "701", "end": "1200"},
        })
    };
    json!({
        "playabilityStatus": {"status": "OK"},
        "videoDetails": {
            "videoId": video_id, "title": "A video", "lengthSeconds": "213",
            "channelId": "UCabcdefghijklmnopqrstuv", "author": "A channel",
            "shortDescription": "0:00 Intro\n1:05 Middle\n2:30 End\n",
        },
        "captions": {"playerCaptionsTracklistRenderer": {"captionTracks": [{
            "baseUrl": format!("https://www.youtube.com/api/timedtext?v={video_id}&lang=en"),
            "name": {"simpleText": "English"}, "languageCode": "en",
        }]}},
        "streamingData": {
            "expiresInSeconds": "21540",
            "adaptiveFormats": [
                format(136, "video/mp4; codecs=\"avc1.4d401f\""),
                format(140, "audio/mp4; codecs=\"mp4a.40.2\""),
            ],
        },
    })
}

fn on_air() -> Value {
    let mut answer = player(ON_AIR);
    answer["videoDetails"]["isLive"] = json!(true);
    answer["streamingData"] = json!({
        "expiresInSeconds": "21540",
        "hlsManifestUrl": format!("https://manifest.googlevideo.com/api/manifest/hls_variant/id/{ON_AIR}.1/sig/SECRET/file/index.m3u8"),
    });
    answer
}

/// SponsorBlock, DeArrow and Return YouTube Dislike, which answer once `open` is set.
#[derive(Clone)]
struct Community {
    open: watch::Receiver<bool>,
    asked: Arc<Mutex<Vec<&'static str>>>,
    sponsorblock_is_down: Arc<AtomicBool>,
}

impl Community {
    async fn answer(mut self, name: &'static str, answer: Value) -> Json<Value> {
        self.asked.lock().unwrap().push(name);
        self.open.wait_for(|open| *open).await.unwrap();
        Json(answer)
    }

    fn router(self) -> Router {
        let titles = |id: &str, title: &str| json!({ id: {"titles": [{"title": title, "original": false, "votes": 1}]} });
        let mut branding = titles(VID, "A better title");
        let related = titles(RELATED, "A better related title");
        branding[RELATED] = related[RELATED].clone();
        Router::new()
            .route(
                "/api/skipSegments/{prefix}",
                get(|State(me): State<Self>, Path(_): Path<String>| async move {
                    if me.sponsorblock_is_down.load(Ordering::SeqCst) {
                        return Err(StatusCode::INTERNAL_SERVER_ERROR);
                    }
                    let segments = json!([{"videoID": VID, "segments": [{
                        "segment": [10.0, 20.0], "UUID": "uuid-0001", "category": "sponsor",
                        "actionType": "skip", "videoDuration": 213.0, "votes": 3,
                    }]}]);
                    Ok(me.answer("segments", segments).await)
                }),
            )
            .route(
                "/api/branding/{prefix}",
                get(|State(me): State<Self>, Path(_): Path<String>| {
                    me.answer("branding", branding)
                }),
            )
            .route(
                "/votes",
                get(|State(me): State<Self>| me.answer("votes", json!({"dislikes": 42}))),
            )
            .with_state(self)
    }
}

struct TestServer {
    origin: String,
    state: Arc<AppState>,
    youtube: Arc<FakeYouTube>,
    community: watch::Sender<bool>,
    asked_community: Arc<Mutex<Vec<&'static str>>>,
    sponsorblock_is_down: Arc<AtomicBool>,
    cookie: String,
    http: reqwest::Client,
    _temp: tempfile::TempDir,
}

async fn listen() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

/// McHub with one signed-in viewer who wants everything the community offers.
async fn spawn_server(community_answers: bool) -> TestServer {
    let (community, open) = watch::channel(community_answers);
    let asked_community = Arc::new(Mutex::new(Vec::new()));
    let sponsorblock_is_down = Arc::new(AtomicBool::new(false));
    let services = Community {
        open,
        asked: asked_community.clone(),
        sponsorblock_is_down: sponsorblock_is_down.clone(),
    };
    let (listener, addr) = listen().await;
    tokio::spawn(async move { axum::serve(listener, services.router()).await });
    let services_url = format!("http://{addr}");

    let temp = tempfile::tempdir().unwrap();
    let [data_dir, dist_dir] = ["data", "dist"].map(|name| temp.path().join(name));
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&dist_dir).unwrap();
    std::fs::write(dist_dir.join("index.html"), "<!doctype html>").unwrap();
    let (listener, addr) = listen().await;
    let origin = format!("http://{addr}");
    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_origin = Some(origin.clone());
    config.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = false;
    config.tube.sponsorblock_api_url = services_url.clone();
    config.tube.dearrow_api_url = services_url.clone();

    let youtube = Arc::new(FakeYouTube::default());
    let engine_config = YouTubeEngineConfig {
        jsc_mode: JscMode::Off,
        ..YouTubeEngineConfig::anonymous()
    };
    let engine = YouTubeEngine::with_transport(engine_config, youtube.clone()).unwrap();
    let now = chrono::Utc::now();
    assert!(engine
        .visitor_session()
        .seed_visitor_data("CgtWaXNpdG9yMTIz", now));
    let mut state = AppState::with_youtube(config, Some(engine)).unwrap();
    {
        let app = Arc::get_mut(&mut state).expect("nothing else holds the state yet");
        let tube = Arc::get_mut(&mut app.tube).expect("nor the tube service");
        tube.branding = mchub_server::tube::dearrow::BrandingClient::new(
            reqwest::Client::new(),
            &services_url,
            app.crypto.clone(),
        )
        .with_ryd_api_url(&services_url);
    }

    let token = Crypto::generate_session_token();
    let token_hash = Crypto::hash_token(&token);
    let user = state.db.upsert_user("u1", "alex", "Alex", false, None);
    let user = user.unwrap();
    let jellyfin = state.crypto.encrypt_str("token").unwrap();
    let expires = (now + chrono::Duration::hours(1)).to_rfc3339();
    state
        .db
        .create_session(
            &token_hash,
            &user.id,
            &jellyfin,
            "device",
            None,
            None,
            None,
            None,
            &expires,
            None,
            None,
        )
        .unwrap();
    state.session_validation_cache.mark_validated(&token_hash);

    let router = build_router(Arc::clone(&state));
    tokio::spawn(async move {
        let service = router.into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(listener, service).await
    });
    let server = TestServer {
        origin,
        state,
        youtube,
        community,
        asked_community,
        sponsorblock_is_down,
        cookie: format!("mchub_session={token}"),
        http: reqwest::Client::new(),
        _temp: temp,
    };
    let mut prefs: Value = server.get_json("/api/hub/tube/prefs").await;
    prefs["prefs"]["dearrow"] = json!({
        "titles": true, "thumbnails": true, "return_dislikes": true,
    });
    let saved = server
        .request(Method::PUT, "/api/hub/tube/prefs")
        .json(&prefs);
    assert_eq!(saved.send().await.unwrap().status(), StatusCode::OK);
    server
}

impl TestServer {
    fn request(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.http
            .request(method, format!("{}{path}", self.origin))
            .header(reqwest::header::COOKIE, &self.cookie)
            .header(reqwest::header::ORIGIN, &self.origin)
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> T {
        let resp = self.request(Method::GET, path).send().await.unwrap();
        let status = resp.status();
        let body = resp.text().await.unwrap();
        assert_eq!(status, StatusCode::OK, "GET {path}: {body}");
        serde_json::from_str(&body).unwrap_or_else(|e| panic!("GET {path}: {e}: {body}"))
    }

    async fn prefetch(&self, video_id: &str) -> StatusCode {
        let path = format!("/api/hub/tube/prefetch/{video_id}");
        let resp = self.request(Method::POST, &path).send().await;
        resp.unwrap().status()
    }
}

/// Polls until `done` says so.
async fn eventually(what: &str, done: impl Fn() -> bool) {
    let begun = Instant::now();
    while !done() {
        assert!(begun.elapsed() < Duration::from_secs(10), "{what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn play_has_what_the_player_needs_and_leaves_no_trace() {
    let server = spawn_server(false).await;
    let progress = json!({"video_id": VID, "position_secs": 61.5, "duration_secs": 213.0});
    let saved = server
        .request(Method::POST, "/api/hub/tube/progress")
        .json(&progress);
    assert_eq!(saved.send().await.unwrap().status(), StatusCode::OK);

    let play: TubeWatchResponse = server.get_json(&format!("/api/hub/tube/play/{VID}")).await;
    assert!(play.partial && play.extras_pending);
    assert_eq!(play.video.title, "A video");
    let manifest = format!("/api/hub/tube/watch/{VID}/manifest.mpd");
    assert_eq!(play.mpd_url.as_deref(), Some(manifest.as_str()));
    assert_eq!(play.resume_secs, Some(61.5));
    assert_eq!((play.qualities.len(), play.audio_tracks.len()), (1, 1));
    assert_eq!((play.chapters.len(), play.captions.len()), (3, 1));
    assert!(play.related.is_empty() && play.sponsor_segments.is_empty());

    // Another video, only played: nothing in the history, nothing learned.
    let _: TubeWatchResponse = server.get_json("/api/hub/tube/play/AbCdEfGhIj0").await;
    let history: Value = server.get_json("/api/hub/tube/history").await;
    let items = history["items"].as_array().unwrap();
    assert_eq!(items.len(), 1, "{history}");
    assert_eq!(items[0]["video_id"], VID);

    // Once the community has answered, its segments and title come along.
    server.community.send_replace(true);
    let known: TubeSegmentsResponse = server
        .get_json(&format!("/api/hub/tube/segments/{VID}"))
        .await;
    assert_eq!(known.segments.len(), 1);
    let play: TubeWatchResponse = server.get_json(&format!("/api/hub/tube/play/{VID}")).await;
    assert_eq!(play.sponsor_segments.len(), 1);
    assert_eq!(play.video.dearrow_title.as_deref(), Some("A better title"));
    assert_eq!(server.youtube.count("player"), 2);
}

#[tokio::test]
async fn watch_does_not_wait_for_slow_community_services() {
    let server = spawn_server(false).await;
    let begun = Instant::now();
    let path = format!("/api/hub/tube/watch/{VID}");
    let watch: TubeWatchResponse = server.get_json(&path).await;
    let took = begun.elapsed();
    // Their own time limit is 1.5 seconds, and the related videos used to come on top.
    assert!(took < Duration::from_millis(1_200), "{took:?}");
    assert!(watch.extras_pending && !watch.partial);
    assert!(!watch.related.is_empty());
    assert!(watch.sponsor_segments.is_empty() && watch.dislike_count.is_none());

    // The page asks again and gets it all from the lookups that are still running.
    let late = {
        let request = server.request(Method::GET, &format!("/api/hub/tube/segments/{VID}"));
        tokio::spawn(async move { request.send().await.unwrap().json().await.unwrap() })
    };
    tokio::time::sleep(Duration::from_millis(30)).await;
    server.community.send_replace(true);
    let late: TubeSegmentsResponse = late.await.unwrap();
    assert_eq!(late.segments[0].uuid, "uuid-0001");
    assert_eq!(late.dislike_count, Some(42));
    assert_eq!(late.dearrow_title.as_deref(), Some("A better title"));
    let asked = server.asked_community.lock().unwrap().clone();
    let count = |name: &str| asked.iter().filter(|a| **a == name).count();
    assert_eq!((count("segments"), count("votes")), (1, 1), "{asked:?}");

    // The next view has everything right away.
    let watch: TubeWatchResponse = server.get_json(&path).await;
    assert!(!watch.extras_pending);
    assert_eq!(watch.sponsor_segments.len(), 1);
    assert_eq!(watch.dislike_count, Some(42));
    assert_eq!(watch.video.dearrow_title.as_deref(), Some("A better title"));
    let asked = (server.youtube.count("player"), server.youtube.count("next"));
    assert_eq!(asked, (1, 1));
}

#[tokio::test]
async fn without_sponsorblock_the_other_services_are_still_heard() {
    let server = spawn_server(false).await;
    server.sponsorblock_is_down.store(true, Ordering::SeqCst);
    let watch: TubeWatchResponse = server.get_json(&format!("/api/hub/tube/watch/{VID}")).await;
    assert!(watch.extras_pending && watch.dislike_count.is_none());

    server.community.send_replace(true);
    let path = format!("/api/hub/tube/segments/{VID}");
    let rest: TubeSegmentsResponse = server.get_json(&path).await;
    assert!(rest.segments_missing && rest.segments.is_empty());
    assert_eq!(rest.dislike_count, Some(42));
    assert_eq!(rest.dearrow_title.as_deref(), Some("A better title"));

    // The page asks again, and gets the segments once they can be had.
    server.sponsorblock_is_down.store(false, Ordering::SeqCst);
    let all: TubeSegmentsResponse = server.get_json(&path).await;
    assert!(!all.segments_missing);
    assert_eq!((all.segments.len(), all.dislike_count), (1, Some(42)));
}

#[tokio::test]
async fn one_person_can_only_have_so_many_videos_extracted() {
    let server = spawn_server(true).await;
    let get = |path: String| {
        let request = server.request(Method::GET, &format!("/api/hub/tube/{path}"));
        async { request.send().await.unwrap() }
    };
    let limiter = &server.state.tube.extraction_limiter;
    for _ in 0..58 {
        limiter.record("u1");
    }
    // Whatever is asked about a video that is known costs nothing.
    let known = [
        format!("play/{VID}"),
        format!("watch/{VID}"),
        format!("watch/{VID}/manifest.mpd"),
        format!("captions/{VID}/en"),
    ];
    for path in known.iter().cycle().take(12) {
        assert_eq!(get(path.clone()).await.status(), StatusCode::OK, "{path}");
    }
    // A player whose streams ran out gets new ones.
    let refresh = format!("watch/{VID}?refresh=1");
    assert_eq!(get(refresh.clone()).await.status(), StatusCode::OK);
    assert_eq!(server.youtube.count("player"), 2);

    for path in [
        refresh,
        "play/AbCdEfGhIj0".into(),
        "watch/AbCdEfGhIj0".into(),
        "watch/AbCdEfGhIj0/manifest.mpd".into(),
        "captions/AbCdEfGhIj0/en".into(),
    ] {
        let resp = get(path.clone()).await;
        assert_eq!(resp.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
        let wait: u64 = resp.headers()["retry-after"]
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&wait), "{wait}");
        let error: Value = resp.json().await.unwrap();
        assert_eq!(error["code"], "too_many_requests");
    }
    assert_eq!(server.youtube.count("player"), 2);
    for path in known {
        assert_eq!(get(path.clone()).await.status(), StatusCode::OK, "{path}");
    }
    assert!(limiter.check_only("somebody else").is_ok());
}

#[tokio::test]
async fn watch_brings_along_what_answers_in_time() {
    let server = spawn_server(true).await;
    let path = format!("/api/hub/tube/watch/{VID}");
    let watch: TubeWatchResponse = server.get_json(&path).await;
    assert!(!watch.extras_pending);
    assert_eq!(watch.sponsor_segments.len(), 1);
    assert_eq!(watch.dislike_count, Some(42));
    assert_eq!(watch.video.dearrow_title.as_deref(), Some("A better title"));
}

#[tokio::test]
async fn a_prefetched_video_is_there_when_it_is_opened() {
    let server = spawn_server(true).await;
    assert_eq!(server.prefetch(VID).await, StatusCode::ACCEPTED);
    let engine = &server.state.tube.engine;
    eventually("prefetched", || engine.cached_watch(VID).is_some()).await;
    assert_eq!(server.youtube.count("player"), 1);
    assert_eq!(server.youtube.count("next"), 0, "only a guess so far");

    let _: TubeWatchResponse = server.get_json(&format!("/api/hub/tube/play/{VID}")).await;
    let watch: TubeWatchResponse = server.get_json(&format!("/api/hub/tube/watch/{VID}")).await;
    assert!(!watch.partial && !watch.related.is_empty());
    let asked = (server.youtube.count("player"), server.youtube.count("next"));
    assert_eq!(asked, (1, 1));

    // Again, or too often: still a friendly answer, and no request.
    for _ in 0..30 {
        assert_eq!(server.prefetch(VID).await, StatusCode::ACCEPTED);
    }
    assert_eq!(server.youtube.count("player"), 1);
    assert_eq!(server.prefetch("nope").await, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn prefetching_yields_under_pressure_and_is_for_viewers_only() {
    let server = spawn_server(true).await;
    let engine = &server.state.tube.engine;
    engine.gate().record_failure("visionos", "HTTP 429", true);
    assert_eq!(server.prefetch(VID).await, StatusCode::ACCEPTED);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(server.youtube.count("player"), 0);

    let url = format!("{}/api/hub/tube/prefetch/{VID}", server.origin);
    let stranger = server.http.post(&url).header("origin", &server.origin);
    let status = stranger.send().await.unwrap().status();
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    server.state.db.set_user_tube_enabled("u1", false).unwrap();
    server.state.tube.auth_cache.evict_user("u1");
    assert_eq!(server.prefetch(VID).await, StatusCode::FORBIDDEN);
    let play = server.request(Method::GET, &format!("/api/hub/tube/play/{VID}"));
    assert_eq!(play.send().await.unwrap().status(), StatusCode::FORBIDDEN);
}

/// Extraction, HLS and media all have to know the same videos.
#[tokio::test]
async fn every_part_talks_to_the_same_youtube() {
    let server = spawn_server(true).await;
    let path = format!("/api/hub/tube/play/{ON_AIR}");
    let play: TubeWatchResponse = server.get_json(&path).await;
    let master = play.hls_url.expect("only HLS can play it");
    let resp = server.request(Method::GET, &master).send().await.unwrap();
    // The address is known without another extraction; the playlist itself is out of reach.
    assert_eq!(resp.status(), StatusCode::BAD_GATEWAY);
    let error = resp.text().await.unwrap();
    assert!(
        error.contains("https://manifest.googlevideo.com"),
        "{error}"
    );
    assert!(!error.contains("SECRET"), "{error}");
    assert_eq!(server.youtube.count("player"), 1);

    let resp = server
        .request(
            Method::GET,
            &format!("/api/hub/tube/watch/{VID}/manifest.mpd"),
        )
        .send();
    let mpd = resp.await.unwrap().text().await.unwrap();
    let media = mpd.split("<BaseURL>").nth(1).unwrap();
    let media = media.split("</BaseURL>").next().unwrap();
    let resp = server
        .request(Method::GET, media)
        .header(reqwest::header::RANGE, "bytes=0-99")
        .send();
    assert!(resp.await.unwrap().status().is_server_error());
    // Only the relay renews an address it could not read from.
    assert!(server.youtube.count("player") <= 3);
}

#[tokio::test]
async fn captions_are_converted_once() {
    let server = spawn_server(true).await;
    let path = format!("/api/hub/tube/captions/{VID}/en");
    for _ in 0..3 {
        let resp = server.request(Method::GET, &path).send().await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers()["content-type"], "text/vtt; charset=utf-8");
        assert!(resp.text().await.unwrap().contains("Hello"));
    }
    assert_eq!(server.youtube.count("timedtext"), 1);
    let missing = server.request(Method::GET, &format!("/api/hub/tube/captions/{VID}/xx"));
    let status = missing.send().await.unwrap().status();
    assert_eq!(status, StatusCode::NOT_FOUND);
}
