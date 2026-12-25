use super::*;
use crate::innertube::transport::{HttpReply, HttpRequest};
use crate::limits::BREAKER_FAILURE_THRESHOLD;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::HashMap;
use tokio::time::Instant;

const VID: &str = "AbCdEfGhIjK";
const FIRST: &str = "VISIONOS";
const SECOND: &str = "IOS_PRODUCER";
/// The clients after them need the player script, each its own build of it.
const TV: &str = "TVHTML5";
const SCRIPTS: [&str; 2] = ["tv-player-ias.js", "base.js"];

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

#[derive(Clone)]
enum Answer {
    Json(Value),
    Text(String),
    Status(u16),
    Never,
}

/// A YouTube that answers as told and keeps a list of what it was asked. Player requests go by
/// the name of the client, the others by the last part of their path.
#[derive(Default)]
struct FakeYouTube {
    answers: Mutex<HashMap<String, (Duration, Answer)>>,
    asked: Mutex<Vec<String>>,
}

impl FakeYouTube {
    fn say(&self, name: &str, after: Duration, answer: Answer) {
        let mut answers = self.answers.lock().unwrap();
        answers.insert(name.to_string(), (after, answer));
    }

    fn count(&self, name: &str) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|a| *a == name).count()
    }

    fn total(&self) -> usize {
        self.asked.lock().unwrap().len()
    }
}

impl Transport for FakeYouTube {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpReply, YouTubeError>> {
        let body = request.body.unwrap_or_default();
        let path = request.url.split('?').next().unwrap_or_default();
        let name = match path.rsplit('/').next().unwrap_or_default() {
            "player" => body["context"]["client"]["clientName"].as_str().unwrap(),
            "next" if body.get("continuation").is_some() => "comments",
            other => other,
        }
        .to_string();
        let (after, mut answer) = self
            .answers
            .lock()
            .unwrap()
            .get(&name)
            .cloned()
            .unwrap_or_else(|| panic!("nobody was expected to ask for {name}"));
        self.asked.lock().unwrap().push(name);
        if let Answer::Json(answer) = &mut answer {
            if let Some(details) = answer.get_mut("videoDetails") {
                details["videoId"] = body["videoId"].clone();
            }
        }
        Box::pin(async move {
            tokio::time::sleep(after).await;
            let (status, body) = match answer {
                Answer::Json(json) => (200, json.to_string()),
                Answer::Text(text) => (200, text),
                Answer::Status(status) => (status, String::new()),
                Answer::Never => std::future::pending().await,
            };
            Ok(HttpReply {
                status,
                body: body.into(),
            })
        })
    }
}

fn format(itag: u32, mime: &str, length: u64, host: &str) -> Value {
    let expire = Utc::now().timestamp() + 21_540;
    json!({
        "itag": itag,
        "url": format!("https://{host}.googlevideo.com/videoplayback?expire={expire}&itag={itag}"),
        "mimeType": mime,
        "bitrate": 100_000, "width": 1280, "height": 720, "fps": 25,
        "qualityLabel": "720p",
        "contentLength": length.to_string(),
        "approxDurationMs": "213000",
        "initRange": {"start": "0", "end": "700"},
        "indexRange": {"start": "701", "end": "1200"},
    })
}

/// A `/player` answer whose streams are served by `host`.
fn player(host: &str, video_length: u64) -> Value {
    json!({
        "playabilityStatus": {"status": "OK"},
        "videoDetails": {
            "title": "A video", "lengthSeconds": "213",
            "channelId": "UCabcdefghijklmnopqrstuv", "author": "A channel",
            "shortDescription": "0:00 Intro\n1:05 Middle\n2:30 End\n",
        },
        "streamingData": {
            "expiresInSeconds": "21540",
            "adaptiveFormats": [
                format(136, "video/mp4; codecs=\"avc1.4d401f\"", video_length, host),
                format(140, "audio/mp4; codecs=\"mp4a.40.2\"", 3_000_000, host),
            ],
        },
    })
}

fn progressive_only(host: &str) -> Value {
    let mut answer = player(host, 1);
    answer["streamingData"]["adaptiveFormats"] = json!([]);
    answer["streamingData"]["formats"] = json!([format(
        18,
        "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
        5_000_000,
        host
    )]);
    answer
}

fn unavailable() -> Value {
    json!({"playabilityStatus": {"status": "LIVE_STREAM_OFFLINE", "reason": "Not started yet"}})
}

fn next() -> Value {
    serde_json::from_str(include_str!("../../../tests/fixtures/next.json")).unwrap()
}

/// `/player` takes 150 ms, `/next` 600 ms.
fn youtube() -> Arc<FakeYouTube> {
    let fake = FakeYouTube::default();
    fake.say(FIRST, ms(150), Answer::Json(player("rr1---sn-a", 9_000)));
    fake.say(SECOND, ms(150), Answer::Json(player("rr2---sn-b", 9_000)));
    fake.say(TV, ms(150), Answer::Json(player("rr9---sn-tv", 9_000)));
    let iframe_api = r#"x = "https:\/\/www.youtube.com\/s\/player\/0004de42\/www-widgetapi""#;
    fake.say("iframe_api", ms(50), Answer::Text(iframe_api.into()));
    for name in SCRIPTS {
        fake.say(name, ms(200), script());
    }
    fake.say("next", ms(600), Answer::Json(next()));
    Arc::new(fake)
}

fn engine_on(fake: &Arc<FakeYouTube>) -> YouTubeEngine {
    engine_with(JscMode::Off, &DEFAULT_PLAYER_CHAIN, fake)
}

/// An engine that can also ask the clients which need the player script.
fn engine_with_js(fake: &Arc<FakeYouTube>) -> YouTubeEngine {
    engine_with(JscMode::InProcess, &DEFAULT_PLAYER_CHAIN, fake)
}

fn script() -> Answer {
    Answer::Text("var a={signatureTimestamp:20450}".into())
}

fn engine_with(jsc_mode: JscMode, clients: &[&str], fake: &Arc<FakeYouTube>) -> YouTubeEngine {
    let config = YouTubeEngineConfig {
        jsc_mode,
        clients: clients.iter().map(|c| c.to_string()).collect(),
        ..Default::default()
    };
    let engine = YouTubeEngine::with_transport(config, fake.clone()).unwrap();
    let visitor = engine.visitor_session();
    assert!(visitor.seed_visitor_data("CgtWaXNpdG9yMTIz", Utc::now()));
    engine
}

fn host_of(watch: &ExtractedWatch) -> String {
    let url = Url::parse(&watch.player.formats[0].url).unwrap();
    url.host_str().unwrap().split('.').next().unwrap().into()
}

#[tokio::test(start_paused = true)]
async fn playing_does_not_wait_for_the_rest_of_the_page() {
    let fake = youtube();
    let engine = engine_on(&fake);
    let begun = Instant::now();
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(begun.elapsed(), ms(150));
    assert!(!play.complete && play.selection.supports_dash());
    assert!(play.player.related.is_empty());
    assert_eq!(play.player.chapters.len(), 3, "from its own description");
    assert!(play.to_watch_response().partial);

    // The page asked for next shares both requests and is there when `/next` is.
    let watch = engine.extract_watch(VID, false).await.unwrap();
    assert_eq!(begun.elapsed(), ms(600));
    assert!(watch.complete && !watch.player.related.is_empty());
    assert!(!watch.to_watch_response().partial);
    assert_eq!(watch.player.formats, play.player.formats);

    // From here on everything comes from the cache, complete.
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert!(Arc::ptr_eq(&play, &watch));
    engine.extract_watch(VID, false).await.unwrap();
    assert_eq!(begun.elapsed(), ms(600));
    assert_eq!((fake.count(FIRST), fake.count("next")), (1, 1));
    assert_eq!(fake.total(), 2);
}

#[tokio::test(start_paused = true)]
async fn next_completes_the_cached_watch_when_nobody_waits_for_it() {
    let fake = youtube();
    let engine = engine_on(&fake);
    engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert!(!engine.cached_watch(VID).unwrap().complete);
    tokio::time::sleep(ms(500)).await;
    assert!(engine.cached_watch(VID).unwrap().complete);

    // The other way round: `/next` first.
    let fake = youtube();
    fake.say("next", ms(20), Answer::Json(next()));
    let engine = engine_on(&fake);
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert!(play.complete && engine.cached_watch(VID).unwrap().complete);
}

#[tokio::test(start_paused = true)]
async fn everybody_shares_one_player_and_one_next_request() {
    // When each of several viewers asks, and whether for the page or only to play.
    let arrivals: [&[(u64, bool)]; 5] = [
        &[(0, true), (0, false)],
        &[(0, false), (0, true)],
        &[
            (0, true),
            (10, true),
            (100, false),
            (149, false),
            (151, true),
        ],
        &[(0, false), (200, false), (599, true), (601, true)],
        &[(0, true), (150, false), (600, false), (3000, true)],
    ];
    for order in arrivals {
        let fake = youtube();
        let engine = engine_on(&fake);
        let viewers = order.iter().map(|&(at, page)| {
            let engine = engine.clone();
            tokio::spawn(async move {
                tokio::time::sleep(ms(at)).await;
                match page {
                    true => engine.extract_watch(VID, false).await,
                    false => engine.extract_play(VID, Lane::Playback).await,
                }
            })
        });
        for viewer in viewers.collect::<Vec<_>>() {
            viewer.await.unwrap().unwrap();
        }
        tokio::time::sleep(ms(1000)).await;
        let asked = fake.asked.lock().unwrap().clone();
        assert_eq!(asked.len(), 2, "{order:?}: {asked:?}");
        assert!(engine.cached_watch(VID).unwrap().complete);
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_next_costs_neither_playback_nor_the_related_videos() {
    let fake = youtube();
    fake.say("next", ms(50), Answer::Status(500));
    let engine = engine_on(&fake);
    let begun = Instant::now();
    let watch = engine.extract_watch(VID, false).await.unwrap();
    assert_eq!(begun.elapsed(), ms(150));
    assert!(!watch.complete && watch.selection.supports_dash());
    assert_eq!(fake.count("next"), 1);

    // The next view gets them, without extracting the video again.
    fake.say("next", ms(50), Answer::Json(next()));
    let watch = engine.extract_watch(VID, false).await.unwrap();
    assert!(watch.complete && !watch.player.related.is_empty());
    assert_eq!((fake.count(FIRST), fake.count("next")), (1, 2));
}

#[tokio::test(start_paused = true)]
async fn a_hanging_next_is_waited_for_only_so_long() {
    let fake = youtube();
    fake.say("next", ms(9000), Answer::Json(next()));
    let engine = engine_on(&fake);
    let begun = Instant::now();
    let watch = engine.extract_watch(VID, false).await.unwrap();
    assert_eq!(begun.elapsed(), ms(150) + NEXT_PATIENCE);
    assert!(!watch.complete);
    tokio::time::sleep(ms(5000)).await;
    assert!(engine.cached_watch(VID).unwrap().complete, "late, not lost");
    assert_eq!(fake.count("next"), 1);
}

#[tokio::test(start_paused = true)]
async fn only_the_first_to_ask_needs_an_extraction() {
    let fake = youtube();
    let engine = engine_on(&fake);
    assert!(engine.needs_extraction(VID));
    let first = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.extract_play(VID, Lane::Playback).await })
    };
    tokio::time::sleep(ms(100)).await;
    assert!(!engine.needs_extraction(VID), "on its way");
    first.await.unwrap().unwrap();
    assert!(!engine.needs_extraction(VID), "known");

    // Nor does a video that has just been found to be unplayable.
    fake.say(FIRST, ms(100), Answer::Json(unavailable()));
    let other = "AbCdEfGhIj0";
    assert!(engine.extract_play(other, Lane::Playback).await.is_err());
    assert!(!engine.needs_extraction(other));
    tokio::time::sleep(REFUSAL_TTL).await;
    assert!(engine.needs_extraction(other));
}

#[tokio::test(start_paused = true)]
async fn an_unplayable_video_is_reported_at_once_and_not_asked_for_twice() {
    let fake = youtube();
    fake.say(FIRST, ms(100), Answer::Json(unavailable()));
    fake.say("next", ms(5000), Answer::Json(next()));
    let engine = engine_on(&fake);
    let begun = Instant::now();
    let err = engine.extract_watch(VID, false).await.unwrap_err();
    assert!(matches!(err, YouTubeError::Playability { .. }), "{err:?}");
    assert_eq!(begun.elapsed(), ms(100));
    assert!(engine.extract_play(VID, Lane::Playback).await.is_err());
    assert!(engine.extract_watch(VID, false).await.is_err());
    assert_eq!(begun.elapsed(), ms(100));
    assert_eq!((fake.count(FIRST), fake.count(SECOND)), (1, 0));

    // Not believed for long: a premiere may begin any moment.
    tokio::time::sleep(REFUSAL_TTL).await;
    fake.say(FIRST, ms(100), Answer::Json(player("rr1---sn-a", 9_000)));
    assert!(engine.extract_play(VID, Lane::Playback).await.is_ok());

    // Bad luck is no reason to refuse a second try.
    let fake = youtube();
    for client in [FIRST, SECOND] {
        fake.say(client, ms(10), Answer::Status(500));
    }
    let engine = engine_on(&fake);
    assert!(engine.extract_play(VID, Lane::Playback).await.is_err());
    fake.say(FIRST, ms(10), Answer::Json(player("rr1---sn-a", 9_000)));
    assert!(engine.extract_play(VID, Lane::Playback).await.is_ok());
}

#[tokio::test(start_paused = true)]
async fn viewers_who_leave_do_not_block_the_ones_who_stay() {
    let fake = youtube();
    let engine = engine_on(&fake);
    let ids: Vec<String> = (0..8).map(|n| format!("AbCdEfGhIj{n}")).collect();
    for id in &ids {
        let left = tokio::time::timeout(ms(5), engine.extract_watch(id, false)).await;
        assert!(left.is_err());
    }
    // At worst behind a request that was already under way.
    let begun = Instant::now();
    engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert!(begun.elapsed() <= ms(300), "{:?}", begun.elapsed());
}

#[tokio::test(start_paused = true)]
async fn a_client_that_answers_as_usual_is_the_only_one_asked() {
    let fake = youtube();
    let engine = engine_on(&fake);
    for n in 0..9 {
        // Up to just short of the patience, before and after there are enough samples.
        let slowest = if n < 8 { 1199 } else { 1700 };
        fake.say(
            FIRST,
            ms(slowest),
            Answer::Json(player("rr1---sn-a", 9_000)),
        );
        let id = format!("AbCdEfGhIj{n}");
        let play = engine.extract_play(&id, Lane::Playback).await.unwrap();
        assert_eq!(play.client_used(), "visionos");
        assert_eq!(play.player.quality_note, None);
        tokio::time::sleep(ms(2000)).await;
    }
    assert_eq!((fake.count(FIRST), fake.count(SECOND)), (9, 0));
}

#[tokio::test(start_paused = true)]
async fn a_late_client_is_overtaken_and_benched_if_it_makes_a_habit_of_it() {
    let fake = youtube();
    fake.say(FIRST, ms(0), Answer::Never);
    let engine = engine_on(&fake);
    for n in 0..BREAKER_FAILURE_THRESHOLD {
        assert!(engine.gate().is_available("visionos"));
        let begun = Instant::now();
        let id = format!("AbCdEfGhIj{n}");
        let play = engine.extract_play(&id, Lane::Playback).await.unwrap();
        assert_eq!(begun.elapsed(), ms(1200 + 150));
        assert_eq!(host_of(&play), "rr2---sn-b");
        assert_eq!(
            play.player.quality_note.as_deref(),
            Some("Served via fallback client ios_producer")
        );
        tokio::time::sleep(ms(1000)).await;
    }
    assert!(!engine.gate().is_available("visionos"));
    let begun = Instant::now();
    engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(begun.elapsed(), ms(150));
    assert_eq!(fake.count(FIRST), BREAKER_FAILURE_THRESHOLD as usize);
}

#[tokio::test(start_paused = true)]
async fn the_first_good_answer_wins_and_losing_is_no_offence() {
    // Late, but still ahead of the one asked to help out.
    let fake = youtube();
    fake.say(FIRST, ms(1300), Answer::Json(player("rr1---sn-a", 9_000)));
    let engine = engine_on(&fake);
    let begun = Instant::now();
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(begun.elapsed(), ms(1300));
    assert_eq!(host_of(&play), "rr1---sn-a");
    assert_eq!((fake.count(FIRST), fake.count(SECOND)), (1, 1));
    let health = engine.health();
    assert!(health.clients.iter().all(|c| c.consecutive_failures == 0));

    // A bad answer from the helper does not end the wait for the first.
    let fake = youtube();
    fake.say(FIRST, ms(2000), Answer::Json(player("rr1---sn-a", 9_000)));
    fake.say(SECOND, ms(100), Answer::Status(500));
    let engine = engine_on(&fake);
    let begun = Instant::now();
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(begun.elapsed(), ms(2000));
    assert_eq!(host_of(&play), "rr1---sn-a");
}

#[tokio::test(start_paused = true)]
async fn a_slow_spell_benches_nobody() {
    let fake = youtube();
    for client in [FIRST, SECOND] {
        let answer = Answer::Json(player("rr1---sn-a", 9_000));
        fake.say(client, ms(2500), answer);
    }
    let engine = engine_on(&fake);
    for n in 0..BREAKER_FAILURE_THRESHOLD + 1 {
        let id = format!("AbCdEfGhIj{n}");
        let play = engine.extract_play(&id, Lane::Playback).await.unwrap();
        assert_eq!(play.client_used(), "visionos");
        assert_eq!(play.player.quality_note, None, "all clients are there");
        tokio::time::sleep(ms(3000)).await;
    }
    assert!(fake.count(SECOND) > 0, "was asked to help");

    // Also when the first never answers: the second one took too long as well.
    let fake = youtube();
    fake.say(FIRST, ms(0), Answer::Never);
    fake.say(SECOND, ms(1300), Answer::Json(player("rr2---sn-b", 9_000)));
    let engine = engine_on(&fake);
    engine.extract_play(VID, Lane::Playback).await.unwrap();
    let health = engine.health();
    assert!(health.clients.iter().all(|c| c.consecutive_failures == 0));
}

#[tokio::test(start_paused = true)]
async fn nobody_else_is_asked_beside_a_slow_client_once_one_was_refused() {
    let refused_too = Answer::Status(429);
    let good = Answer::Json(player("rr2---sn-b", 9_000));
    for (answer, served) in [(good, true), (refused_too, false)] {
        let fake = youtube();
        let engine = engine_with_js(&fake);
        fake.say(FIRST, ms(100), Answer::Status(429));
        fake.say(SECOND, ms(4000), answer);
        let play = engine.extract_play(VID, Lane::Playback).await;
        assert_eq!(play.is_ok(), served);
        tokio::time::sleep(ms(5000)).await;
        let asked = fake.asked.lock().unwrap().clone();
        assert_eq!(asked, ["next", FIRST, SECOND]);
    }

    // The other way round: the helper is refused while the first one is still at it.
    let fake = youtube();
    let engine = engine_with_js(&fake);
    fake.say(FIRST, ms(3000), Answer::Json(player("rr1---sn-a", 9_000)));
    fake.say(SECOND, ms(100), Answer::Status(429));
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(host_of(&play), "rr1---sn-a");
    let asked = fake.asked.lock().unwrap().clone();
    assert_eq!(asked, ["next", FIRST, SECOND]);
}

#[tokio::test(start_paused = true)]
async fn clients_that_need_the_player_script_are_asked_one_after_the_other() {
    let bench = |engine: &YouTubeEngine, client: &str| {
        for _ in 0..BREAKER_FAILURE_THRESHOLD {
            engine.gate().record_failure(client, "HTTP 500", false);
        }
    };
    // The last one without it is slow.
    let fake = youtube();
    let engine = engine_with_js(&fake);
    bench(&engine, "visionos");
    let answer = Answer::Json(player("rr2---sn-b", 9_000));
    fake.say(SECOND, ms(6000), answer);
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(host_of(&play), "rr2---sn-b");
    assert_eq!(fake.asked.lock().unwrap()[..], ["next", SECOND]);

    // Only they are left: one build of the script is enough.
    let fake = youtube();
    let engine = engine_with_js(&fake);
    bench(&engine, "visionos");
    bench(&engine, "ios_producer");
    let answer = Answer::Json(player("rr9---sn-tv", 9_000));
    fake.say(TV, ms(6000), answer);
    engine.extract_play(VID, Lane::Playback).await.unwrap();
    let scripts = SCRIPTS.map(|name| fake.count(name));
    assert_eq!((scripts, fake.count(TV)), ([1, 0], 1));

    // A failure still hands over to them.
    let fake = youtube();
    let engine = engine_with_js(&fake);
    for client in [FIRST, SECOND] {
        fake.say(client, ms(100), Answer::Status(500));
    }
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(host_of(&play), "rr9---sn-tv");
}

#[tokio::test(start_paused = true)]
async fn nobody_waits_for_a_guess_so_one_client_is_enough() {
    for lane in [Lane::Likely, Lane::Background] {
        let fake = youtube();
        fake.say(FIRST, ms(3000), Answer::Json(player("rr1---sn-a", 9_000)));
        let engine = engine_on(&fake);
        engine.extract_play(VID, lane).await.unwrap();
        assert_eq!((fake.count(FIRST), fake.count(SECOND)), (1, 0), "{lane:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_viewer_who_joins_a_guess_gets_the_second_client_as_well() {
    // Pressed while the first client is not late yet, and long after it is.
    for (pressed_after, waited) in [(200, 1150), (5000, 150)] {
        let fake = youtube();
        fake.say(FIRST, ms(0), Answer::Never);
        let engine = engine_on(&fake);
        let guess = {
            let engine = engine.clone();
            tokio::spawn(async move { engine.extract_play(VID, Lane::Likely).await })
        };
        tokio::time::sleep(ms(pressed_after)).await;
        assert_eq!(fake.count(SECOND), 0);
        let begun = Instant::now();
        let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
        assert_eq!(play.client_used(), "ios_producer");
        assert_eq!(begun.elapsed(), ms(waited));
        assert_eq!((fake.count(FIRST), fake.count(SECOND)), (1, 1));
        assert!(guess.await.unwrap().is_ok());
    }
}

#[tokio::test(start_paused = true)]
async fn our_own_errands_do_not_make_a_client_late() {
    // Enough quick answers for the shortest patience, then a new session has to be fetched.
    let fake = youtube();
    fake.say(
        "visitor_id",
        ms(700),
        Answer::Json(json!({"responseContext": {"visitorData": "CgtOZXdWaXNpdG9y"}})),
    );
    let engine = engine_on(&fake);
    for n in 0..8 {
        let id = format!("AbCdEfGhIj{n}");
        engine.extract_play(&id, Lane::Playback).await.unwrap();
        tokio::time::sleep(ms(2000)).await;
    }
    let long_ago = Utc::now() - chrono::Duration::hours(25);
    let session = engine.visitor_session();
    assert!(session.seed_visitor_data("CgtWaXNpdG9yMTIz", long_ago));
    let begun = Instant::now();
    engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(begun.elapsed(), ms(700 + 150));
    assert_eq!((fake.count(FIRST), fake.count(SECOND)), (9, 0));

    // The same goes for the player script.
    let fake = youtube();
    let engine = engine_with(JscMode::InProcess, &["tv_samsung", "visionos"], &fake);
    fake.say(SCRIPTS[0], ms(5000), script());
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(play.client_used(), "tv_samsung");
    assert_eq!(fake.count(FIRST), 0);
    let health = engine.health();
    assert!(health.clients.iter().all(|c| c.consecutive_failures == 0));
}

#[tokio::test(start_paused = true)]
async fn a_failing_client_hands_over_without_delay() {
    let fake = youtube();
    fake.say(FIRST, ms(100), Answer::Status(500));
    let engine = engine_on(&fake);
    let begun = Instant::now();
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(begun.elapsed(), ms(250));
    assert_eq!(play.client_used(), "ios_producer");

    // Only the muxed stream: better clients are asked, but it beats nothing.
    let fake = youtube();
    fake.say(FIRST, ms(100), Answer::Json(progressive_only("rr1---sn-a")));
    let engine = engine_on(&fake);
    let play = engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(play.client_used(), "ios_producer");
    fake.say(SECOND, ms(100), Answer::Status(500));
    let play = engine
        .extract_play("AbCdEfGhIj0", Lane::Playback)
        .await
        .unwrap();
    assert_eq!(play.client_used(), "visionos");
    assert!(play.selection.progressive.is_some());
    let note = play.player.quality_note.clone().unwrap();
    assert!(note.starts_with("Adaptive streams unavailable"), "{note}");
}

#[tokio::test(start_paused = true)]
async fn two_clients_refused_for_the_address_end_the_cascade() {
    let fake = youtube();
    for client in [FIRST, SECOND] {
        fake.say(client, ms(10), Answer::Status(429));
    }
    let engine = engine_on(&fake);
    let err = engine.extract_play(VID, Lane::Playback).await.unwrap_err();
    assert!(matches!(err, YouTubeError::RateLimited(_)), "{err:?}");
    let health = engine.health();
    let tv = health.clients.iter().find(|c| c.client == "tv_samsung");
    assert_eq!(tv.unwrap().last_error, None, "was not tried");
}

#[tokio::test(start_paused = true)]
async fn a_viewer_never_waits_behind_the_background_lane() {
    let fake = youtube();
    let engine = engine_on(&fake);
    // Uses up the burst: the next background request is due in five seconds.
    for _ in 0..2 {
        drop(engine.gate().background().await);
    }
    let download = {
        let engine = engine.clone();
        tokio::spawn(async move {
            engine
                .extract_watch_with(VID, false, Lane::Background)
                .await
        })
    };
    tokio::time::sleep(ms(1000)).await;
    assert_eq!(fake.total(), 0);
    let begun = Instant::now();
    engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(begun.elapsed(), ms(150));
    // The background extraction finds the work done when its turn comes.
    assert!(download.await.unwrap().unwrap().complete);
    assert_eq!((fake.count(FIRST), fake.count("next")), (1, 1));
}

#[tokio::test(start_paused = true)]
async fn a_guess_asks_for_the_player_only_and_is_free_when_right() {
    let fake = youtube();
    let engine = engine_on(&fake);
    // More of them than wrong guesses are allowed.
    for n in 0..20 {
        let id = format!("AbCdEfGhI{n:02}");
        engine.extract_play(&id, Lane::Likely).await.unwrap();
        assert_eq!(fake.count("next"), n, "nobody asked for the page yet");
        let begun = Instant::now();
        engine.extract_play(&id, Lane::Playback).await.unwrap();
        assert_eq!(begun.elapsed(), Duration::ZERO);
        assert!(engine.extract_watch(&id, false).await.unwrap().complete);
        assert_eq!(fake.count(FIRST), n + 1);
        tokio::time::sleep(ms(2000)).await;
    }

    let wrong = |n: usize| {
        let engine = engine.clone();
        async move {
            let id = format!("ZbCdEfGhI{n:02}");
            tokio::time::sleep(ms(500)).await;
            engine.extract_play(&id, Lane::Likely).await
        }
    };
    let mut refused = 0;
    for n in 0..20 {
        if let Err(err) = wrong(n).await {
            assert!(matches!(err, YouTubeError::RateLimited(_)), "{err:?}");
            refused += 1;
        }
    }
    assert!((10..=12).contains(&refused), "{refused}");
    assert!(engine.health().clients.iter().all(|c| c.healthy));
}

#[tokio::test(start_paused = true)]
async fn the_visitor_session_is_renewed_before_a_viewer_needs_it() {
    let fake = youtube();
    fake.say(
        "visitor_id",
        ms(300),
        Answer::Json(json!({"responseContext": {"visitorData": "CgtOZXdWaXNpdG9y"}})),
    );
    let engine = engine_on(&fake);
    engine.upkeep().await;
    assert_eq!(fake.total(), 0, "not due yet");

    let old = Utc::now() - chrono::Duration::minutes(23 * 60 + 30);
    let session = engine.visitor_session();
    session.seed_visitor_data("CgtWaXNpdG9yMTIz", old);
    let renewing = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.upkeep().await })
    };
    tokio::time::sleep(ms(10)).await;
    let begun = Instant::now();
    engine.extract_play(VID, Lane::Playback).await.unwrap();
    assert_eq!(begun.elapsed(), ms(150), "goes on with the old one");
    renewing.await.unwrap();
    assert_eq!(session.visitor_data().as_deref(), Some("CgtOZXdWaXNpdG9y"));
    assert_eq!(fake.count("visitor_id"), 1);
}

#[tokio::test(start_paused = true)]
async fn streams_in_use_are_renewed_before_they_run_out() {
    for same_file in [true, false] {
        let fake = youtube();
        let engine = engine_on(&fake);
        let watch = engine.extract_watch(VID, false).await.unwrap();
        let itag = watch.player.formats[0].itag;
        let look = || engine.lookup_cached_format(VID, "visionos", itag, "0");
        let length = if same_file { 9_000 } else { 9_001 };
        let fresh = player("rr7---sn-new", length);
        fake.say(FIRST, ms(150), Answer::Json(fresh));

        let lifetime = player_ttl(&watch.player);
        tokio::time::sleep(lifetime - RENEW_BEFORE - ms(5000)).await;
        assert!(look().is_some());
        tokio::time::sleep(ms(1000)).await;
        assert_eq!(fake.count(FIRST), 1, "far from running out");

        tokio::time::sleep(ms(5000)).await;
        for _ in 0..5 {
            let (format, _) = look().unwrap();
            assert!(format.url.contains("rr1---sn-a"), "served meanwhile");
        }
        tokio::time::sleep(ms(1000)).await;
        assert_eq!(fake.count(FIRST), 2);
        let (format, _) = look().unwrap();
        let cached = engine.cached_watch(VID).unwrap();
        assert!(cached.complete);
        assert_eq!(format.url.contains("rr7---sn-new"), same_file);
        assert_eq!(host_of(&cached) == "rr7---sn-new", same_file);

        // The old entry would be gone by now.
        tokio::time::sleep(RENEW_BEFORE).await;
        assert_eq!(look().is_some(), same_file);
        assert_eq!(engine.cached_watch(VID).is_some(), same_file);
    }
}

#[tokio::test(start_paused = true)]
async fn comments_and_the_page_share_their_first_request() {
    let fake = youtube();
    fake.say("comments", ms(100), Answer::Json(json!({})));
    let engine = engine_on(&fake);
    let (watch, comments) =
        tokio::join!(engine.extract_watch(VID, false), engine.comments(VID, None));
    assert!(watch.unwrap().complete);
    comments.unwrap();
    engine.comments(VID, None).await.unwrap();
    assert_eq!((fake.count("next"), fake.count("comments")), (1, 2));
}

#[tokio::test(start_paused = true)]
async fn comments_open_soon_after_a_premiere_is_over() {
    let fake = youtube();
    fake.say("comments", ms(100), Answer::Json(json!({})));
    let after = next();
    assert!(parse_next_response(&after).comments_cursor.is_some());
    // While it runs there is a chat instead.
    fake.say("next", ms(100), Answer::Json(json!({"contents": {}})));
    let engine = engine_on(&fake);
    engine.extract_watch(VID, false).await.unwrap();
    for _ in 0..3 {
        let err = engine.comments(VID, None).await.unwrap_err();
        assert!(matches!(err, YouTubeError::NotFound(_)), "{err:?}");
    }
    assert_eq!(fake.count("next"), 1, "not asked again at once");

    fake.say("next", ms(100), Answer::Json(after));
    tokio::time::sleep(NEXT_WITHOUT_COMMENTS_TTL).await;
    engine.comments(VID, None).await.unwrap();
    assert_eq!(fake.count("next"), 2);
}

#[tokio::test(start_paused = true)]
async fn a_new_session_is_not_blamed_for_what_the_old_one_was_given() {
    let fake = youtube();
    fake.say(
        "visitor_id",
        ms(100),
        Answer::Json(json!({"responseContext": {"visitorData": "CgtOZXdWaXNpdG9y"}})),
    );
    let engine = engine_on(&fake);
    let first = engine
        .extract_play("AbCdEfGhIj0", Lane::Playback)
        .await
        .unwrap();
    let refused = first.player.formats[0].clone();

    // Asked for with the old session, and answered when there is a new one.
    fake.say(FIRST, ms(450), Answer::Json(player("rr1---sn-old", 9_000)));
    let slow = {
        let engine = engine.clone();
        tokio::spawn(async move { engine.extract_play(VID, Lane::Playback).await })
    };
    tokio::time::sleep(ms(20)).await;
    fake.say(FIRST, ms(150), Answer::Json(player("rr1---sn-new", 9_000)));
    engine.note_media_refused("AbCdEfGhIj0", "visionos", &refused);
    engine
        .remint_format("AbCdEfGhIj0", "visionos", refused.itag, "0")
        .await
        .unwrap();
    let session = engine.visitor_session();
    assert_eq!(session.visitor_data().as_deref(), Some("CgtOZXdWaXNpdG9y"));
    let slow = slow.await.unwrap().unwrap();
    assert_eq!(host_of(&slow), "rr1---sn-old");

    let old_media = &slow.player.formats[0];
    engine.note_media_served(VID, "visionos", old_media);
    assert!(!session.is_media_proven());
    engine.note_media_refused(VID, "visionos", old_media);
    let next = engine.extract_play("AbCdEfGhIj1", Lane::Playback).await;
    assert_eq!(next.unwrap().client_used(), "visionos");
    assert_eq!(fake.count("visitor_id"), 1);

    // The new one is held to its own.
    let own = engine.cached_watch("AbCdEfGhIj1").unwrap();
    engine.note_media_served("AbCdEfGhIj1", "visionos", &own.player.formats[0]);
    assert!(session.is_media_proven());
}
