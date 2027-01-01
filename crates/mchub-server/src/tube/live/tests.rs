//! A scripted YouTube: segments appear when the test says so, URLs expire when it says so.

use super::broadcast::Broadcast;
use super::origin::{Answer, Origin, Part, Refreshed, Source};
use super::*;
use crate::config::Config;
use crate::tube::media_cache::MediaCache;
use bytes::Bytes;
use futures::future::BoxFuture;
use mchub_models::{TubeVideoSummary, UserSummary};
use mchub_youtube::innertube::transport::{HttpReply, HttpRequest, Transport};
use mchub_youtube::live::LiveCaption;
use mchub_youtube::{ClientProfile, ClientRegistry, ExtractedPlayer, YouTubeEngine, YouTubeError};
use serde_json::json;
use std::net::SocketAddr;
use tokio::sync::watch;

const VIDEO: &str = "abcdefghijk";
const SEGMENT_MS: u64 = 5_000;
const PICTURE: &str = "160";
const SOUND: &str = "140";
const CAPTIONS: &str = "text-en";

fn mp4_box(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = (payload.len() as u32 + 8).to_be_bytes().to_vec();
    out.extend_from_slice(name);
    out.extend_from_slice(payload);
    out
}

fn segment_bytes(start_ms: u64, duration_ms: u64, mdat: &[u8]) -> Vec<u8> {
    let mut mdhd = vec![0; 12];
    mdhd.extend(1000u32.to_be_bytes());
    let mdhd = mp4_box(b"mdhd", &mdhd);
    let moov = mp4_box(b"moov", &mp4_box(b"trak", &mp4_box(b"mdia", &mdhd)));
    let mut tfhd = 0x0002_0008u32.to_be_bytes().to_vec();
    tfhd.extend([0, 0, 0, 1]);
    tfhd.extend((duration_ms as u32).to_be_bytes());
    let mut tfdt = 0x0100_0000u32.to_be_bytes().to_vec();
    tfdt.extend(start_ms.to_be_bytes());
    let trun = [[0; 4], 1u32.to_be_bytes()].concat();
    let traf = [
        mp4_box(b"tfhd", &tfhd),
        mp4_box(b"tfdt", &tfdt),
        mp4_box(b"trun", &trun),
    ]
    .concat();
    let moof = mp4_box(b"moof", &mp4_box(b"traf", &traf));
    [
        mp4_box(b"ftyp", b"dash"),
        moov,
        moof,
        mp4_box(b"mdat", mdat),
    ]
    .concat()
}

/// What YouTube has right now.
#[derive(Clone, Default)]
struct Stage {
    /// Segment starts; the last one is the end of the newest segment.
    bounds: Vec<u64>,
    first_seq: u64,
    on_air: bool,
    /// The player refuses to say more.
    gone: bool,
    /// URLs minted before this extraction are refused.
    valid_from: u32,
    minted: u32,
    lifetime_secs: i64,
    dvr: bool,
    /// Send only this many bytes of a body, then break the connection.
    cut_at: Option<usize>,
    playlist: Option<(u64, Vec<u64>)>,
}

impl Stage {
    fn newest(&self) -> u64 {
        self.first_seq + self.bounds.len() as u64 - 2
    }

    fn segment(&self, seq: u64) -> Option<(u64, u64)> {
        let at = usize::try_from(seq.checked_sub(self.first_seq)?).ok()?;
        let (start, end) = (*self.bounds.get(at)?, *self.bounds.get(at + 1)?);
        Some((start, end - start))
    }

    fn source(&self) -> Source {
        source(self.minted, self.lifetime_secs, self.on_air, self.dvr)
    }
}

fn player(minted: u32, lifetime_secs: i64, on_air: bool, dvr: bool) -> ExtractedPlayer {
    let expire = now_unix() + lifetime_secs;
    let url = |itag: u32| {
        format!("https://rr1---sn-x.googlevideo.com/videoplayback?id={VIDEO}.1&expire={expire}&minted={minted}&itag={itag}")
    };
    let format = |itag: u32, mime: &str, codecs: &str, bitrate: u32, height: Option<u32>| {
        json!({
            "itag": itag, "url": url(itag), "mime_type": mime, "codecs": codecs, "bitrate": bitrate,
            "codec_family": if codecs == "vp9" { "vp9" } else if height.is_some() { "avc1" } else { "aac" },
            "kind": if height.is_some() { "video_only" } else { "audio_only" },
            "height": height, "target_duration_sec": SEGMENT_MS as f64 / 1000.0,
        })
    };
    serde_json::from_value(json!({
        "video": TubeVideoSummary { video_id: VIDEO.into(), ..Default::default() },
        "expires_at": "2030-01-01T00:00:00Z",
        "is_live": on_air,
        "formats": [
            format(137, "video/mp4", "avc1.640028", 4_000_000, Some(1080)),
            format(160, "video/mp4", "avc1.42c00b", 100_000, Some(144)),
            format(247, "video/webm", "vp9", 900_000, Some(720)),
            format(140, "audio/mp4", "mp4a.40.2", 140_000, None),
        ],
        "live": {
            "on_air": on_air, "dvr": dvr, "low_latency": false,
            "segment_secs": SEGMENT_MS as f64 / 1000.0, "max_dvr_secs": 43_200,
        },
    }))
    .unwrap()
}

fn profile() -> ClientProfile {
    let registry = ClientRegistry::builtin().unwrap();
    registry.get("visionos").unwrap().clone()
}

fn source(minted: u32, lifetime_secs: i64, on_air: bool, dvr: bool) -> Source {
    let player = player(minted, lifetime_secs, on_air, dvr);
    let mut source = Source::new(&player, &profile(), 0).unwrap();
    source.facts.captions = vec![LiveCaption {
        id: CAPTIONS.into(),
        lang: "en".into(),
        label: "English".into(),
        is_auto: false,
        url: format!("https://rr1---sn-x.googlevideo.com/videoplayback?minted={minted}&itag=386"),
    }];
    source
}

struct Script {
    stage: watch::Sender<Stage>,
    /// `HEAD`, `probe 7`, `160 7`, `player`, `playlist`: every request, in order.
    log: Mutex<Vec<String>>,
}

impl Script {
    /// A broadcast that has been running for `count` even segments.
    fn running(count: u64) -> Arc<Self> {
        Self::with((0..=count).map(|i| i * SEGMENT_MS).collect())
    }

    fn with(bounds: Vec<u64>) -> Arc<Self> {
        Arc::new(Self {
            stage: watch::Sender::new(Stage {
                bounds,
                on_air: true,
                dvr: true,
                lifetime_secs: 21_600,
                ..Default::default()
            }),
            log: Mutex::new(Vec::new()),
        })
    }

    /// 2000 segments of which every hundredth is short. The playlist lists the last 720.
    fn irregular() -> Arc<Self> {
        let lengths: Vec<u64> = (0..2000)
            .map(|i| if i % 100 == 50 { 1_200 } else { 5_000 })
            .collect();
        let mut bounds = vec![70_000];
        for length in &lengths {
            bounds.push(bounds[bounds.len() - 1] + length);
        }
        let script = Self::with(bounds);
        script.set(|s| s.playlist = Some((1280, lengths[1280..1999].to_vec())));
        script
    }

    fn set(&self, change: impl FnOnce(&mut Stage)) {
        self.stage.send_modify(change);
    }

    fn note(&self, entry: String) {
        self.log.lock().unwrap().push(entry);
    }

    fn calls(&self, prefix: &str) -> usize {
        let log = self.log.lock().unwrap();
        log.iter().filter(|l| l.starts_with(prefix)).count()
    }

    fn forget(&self) {
        self.log.lock().unwrap().clear();
    }

    fn broadcast(self: &Arc<Self>) -> Arc<Broadcast> {
        let source = self.stage.borrow().source();
        let origin: Arc<dyn Origin> = Arc::new(ScriptedOrigin(Arc::clone(self)));
        Broadcast::new(VIDEO, source, origin, MediaCache::new(64 * 1024 * 1024))
    }
}

struct ScriptedOrigin(Arc<Script>);

impl Origin for ScriptedOrigin {
    fn get(
        &self,
        url: &str,
        _profile: &ClientProfile,
        seq: Option<u64>,
        part: Part,
    ) -> BoxFuture<'static, Result<Answer, MediaFetchError>> {
        let script = Arc::clone(&self.0);
        let url = url::Url::parse(url).unwrap();
        let param = |name: &str| {
            let found = url.query_pairs().find(|(k, _)| k == name).unwrap().1;
            found.parse::<u32>().unwrap()
        };
        let (minted, itag) = (param("minted"), param("itag"));
        Box::pin(async move {
            script.note(match (seq, part) {
                (None, _) => "HEAD".into(),
                (Some(seq), Part::Start(_)) => format!("probe {seq}"),
                (Some(seq), Part::From(0)) => format!("{itag} {seq}"),
                (Some(seq), _) => format!("resume {itag} {seq}"),
            });
            // Like YouTube: the segment after the newest one is worth waiting for.
            let wanted = seq.unwrap_or(0);
            let mut stage = script.stage.subscribe();
            let refused = minted < stage.borrow().valid_from;
            let held = !refused && stage.borrow().newest() + 1 >= wanted;
            if held {
                let _ = stage.wait_for(|s| s.newest() >= wanted).await;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
            let stage = stage.borrow().clone();
            let newest = stage.newest();
            let mut answer = Answer {
                status: 200,
                len: None,
                head_seq: Some(newest),
                head_ms: stage.segment(newest).map(|(start, _)| start),
                seq,
                body: futures::stream::empty().boxed(),
            };
            if minted < stage.valid_from {
                answer.status = 403;
                return Ok(answer);
            }
            let Some(seq) = seq else {
                return Ok(answer);
            };
            let Some((start, duration)) = stage.segment(seq) else {
                answer.status = 404;
                return Ok(answer);
            };
            let mdat = match itag {
                386 => {
                    b"<timedtext><body><p t=\"0\" d=\"2000\">hello</p></body></timedtext>".to_vec()
                }
                _ => vec![seq as u8; 3000],
            };
            let mut bytes = segment_bytes(start, duration, &mdat);
            match part {
                Part::Head => bytes.clear(),
                Part::Start(len) => bytes.truncate(len as usize),
                Part::From(at) => {
                    bytes.drain(..at as usize);
                    answer.status = if at > 0 { 206 } else { 200 };
                }
            }
            answer.len = Some(bytes.len() as u64);
            let mut chunks = vec![];
            match stage.cut_at.filter(|_| part == Part::From(0)) {
                Some(cut) => {
                    bytes.truncate(cut);
                    chunks.push(Ok(Bytes::from(bytes)));
                    chunks.push(Err(MediaFetchError::Upstream("connection reset".into())));
                }
                None => chunks.push(Ok(Bytes::from(bytes))),
            }
            answer.body = futures::stream::iter(chunks).boxed();
            Ok(answer)
        })
    }

    fn durations(&self, _source: &Source) -> BoxFuture<'static, Option<(u64, Vec<u64>)>> {
        self.0.note("playlist".into());
        let playlist = self.0.stage.borrow().playlist.clone();
        Box::pin(async move { playlist })
    }

    fn refused(&self, _video_id: &str, _source: &Source, url: &str) {
        self.0.note(format!("refused {url}"));
    }

    fn refresh(
        &self,
        _video_id: &str,
        _awaited: bool,
    ) -> BoxFuture<'static, Result<Refreshed, YouTubeError>> {
        self.0.note("player".into());
        self.0.set(|stage| stage.minted += 1);
        let stage = self.0.stage.borrow().clone();
        Box::pin(async move {
            // Long enough for others to run into the same expired URL.
            tokio::time::sleep(Duration::from_millis(50)).await;
            if stage.gone {
                return Err(YouTubeError::Playability {
                    status: "UNPLAYABLE".into(),
                    reason: "This live stream recording is not available.".into(),
                });
            }
            Ok(Refreshed {
                on_air: stage.on_air,
                source: Some(stage.source()),
            })
        })
    }
}

async fn manifest(broadcast: &Arc<Broadcast>) -> String {
    broadcast.manifest(now_unix(), false, None).await.unwrap()
}

/// What a player that loaded `xml` gets when it asks again.
async fn refreshed(broadcast: &Arc<Broadcast>, xml: &str) -> String {
    let from = xml.split_once("<Location>?from=").unwrap().1;
    let from = from.split('<').next().unwrap().parse().unwrap();
    let again = broadcast.manifest(now_unix(), false, Some(from)).await;
    again.unwrap()
}

/// `(startNumber, number of segments)` of a manifest.
fn listed(xml: &str) -> (u64, u64) {
    let number = |text: &str, name: &str| -> Option<u64> {
        let rest = text.split_once(&format!(" {name}=\""))?.1;
        rest.split('"').next()?.parse().ok()
    };
    let count = xml
        .split("<S ")
        .skip(1)
        .map(|s| {
            let s = format!(" {}", s.split("/>").next().unwrap());
            1 + number(&s, "r").unwrap_or(0)
        })
        .sum();
    (number(xml, "startNumber").unwrap(), count)
}

#[tokio::test(start_paused = true)]
async fn a_hundred_viewers_cost_as_much_as_one() {
    let script = Script::running(4000);
    let broadcast = script.broadcast();
    let views = (0..100).map(|_| async {
        let xml = manifest(&broadcast).await;
        let body = broadcast.segment(PICTURE, 3990).await.unwrap();
        (listed(&xml), body.bytes().await.unwrap().len())
    });
    let views = futures::future::join_all(views).await;
    assert!(views.iter().all(|v| *v == views[0]));
    // Four hours of even segments, known from four headers.
    assert_eq!(views[0].0, (1120, 2880));
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(script.calls("HEAD"), 1);
    assert_eq!(script.calls("playlist"), 0);
    assert_eq!(script.calls("160 3990"), 1);
    assert_eq!(script.calls("160 3991"), 1, "the next one is on its way");
    assert_eq!(script.calls("160"), 2);
    assert!(script.calls("probe") <= 6, "{:?}", script.log);
}

#[tokio::test(start_paused = true)]
async fn segments_are_listed_the_moment_they_exist() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    assert_eq!(listed(&manifest(&broadcast).await), (0, 1000));
    // A viewer may ask for the next one before it exists and gets it when it does.
    let early = tokio::spawn({
        let broadcast = Arc::clone(&broadcast);
        async move { broadcast.segment(SOUND, 1000).await.unwrap().bytes().await }
    });
    for n in 1001..=1003 {
        tokio::time::sleep(Duration::from_millis(SEGMENT_MS)).await;
        script.set(|s| s.bounds.push(n * SEGMENT_MS));
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(listed(&manifest(&broadcast).await), (0, n));
    }
    assert!(early.await.unwrap().is_ok());
    assert!(matches!(
        broadcast.segment(PICTURE, 1010).await,
        Err(MediaFetchError::NotFound)
    ));
    assert!(matches!(
        broadcast.segment("999", 1000).await,
        Err(MediaFetchError::NotFound)
    ));
    assert_eq!(script.calls("HEAD"), 1);
}

#[tokio::test(start_paused = true)]
async fn expired_urls_are_renewed_once_for_everybody() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    manifest(&broadcast).await;
    script.set(|s| s.valid_from = 1);
    let viewers = (980..990).map(|seq| broadcast.segment(PICTURE, seq));
    for body in futures::future::join_all(viewers).await {
        body.unwrap().bytes().await.unwrap();
    }
    assert_eq!(script.calls("player"), 1);
    // The session behind the URLs may be a limited one; it is judged before new ones are made.
    let log = script.log.lock().unwrap().clone();
    let first = |prefix: &str| log.iter().position(|l| l.starts_with(prefix));
    assert!(first("refused https://").is_some_and(|at| Some(at) < first("player")));

    // When YouTube really has nothing better, viewers are told, and the player is left alone.
    script.set(|s| {
        s.valid_from = u32::MAX;
        s.gone = true;
    });
    for seq in 900..905 {
        assert!(matches!(
            broadcast.segment(PICTURE, seq).await,
            Err(MediaFetchError::Expired)
        ));
    }
    assert_eq!(script.calls("player"), 2);
}

#[tokio::test(start_paused = true)]
async fn urls_are_renewed_before_they_expire() {
    let script = Script::running(1000);
    script.set(|s| s.lifetime_secs = 60);
    let broadcast = script.broadcast();
    script.set(|s| s.lifetime_secs = 21_600);
    manifest(&broadcast).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(script.calls("player"), 1);
    assert_eq!(script.calls("refused"), 0, "nobody refused anything");
    assert!(broadcast.source().expires_at > now_unix() + 20_000);
}

#[tokio::test(start_paused = true)]
async fn a_quiet_broadcast_ends_only_when_the_player_says_so() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    assert!(manifest(&broadcast).await.contains(r#"type="dynamic""#));
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(script.calls("player") >= 1);
    assert!(manifest(&broadcast).await.contains(r#"type="dynamic""#));

    script.set(|s| s.gone = true);
    for _ in 0..4 {
        tokio::time::sleep(Duration::from_secs(100)).await;
        broadcast.watch();
    }
    let xml = manifest(&broadcast).await;
    assert!(xml.contains(r#"type="static""#), "{xml}");
    assert!(
        xml.contains(r#"presentationTimeOffset="0""#),
        "a viewer who saw it live keeps their place"
    );
    assert!(broadcast.outlook().unwrap().ended);
    assert!(script.calls("player") < 8);
    script.forget();
    tokio::time::sleep(Duration::from_secs(300)).await;
    manifest(&broadcast).await;
    assert_eq!(script.log.lock().unwrap().len(), 0, "nothing left to poll");
}

#[tokio::test(start_paused = true)]
async fn the_end_is_noticed_while_the_last_segments_play() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    manifest(&broadcast).await;
    script.set(|s| s.gone = true);
    let ended = tokio::time::Instant::now();
    while manifest(&broadcast).await.contains(r#"type="dynamic""#) {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
    let after = ended.elapsed().as_secs();
    assert!((20..40).contains(&after), "{after} s");
}

#[tokio::test(start_paused = true)]
async fn an_ending_leaves_everybody_where_they_are() {
    let script = Script::running(2000);
    let broadcast = script.broadcast();
    let loaded = manifest(&broadcast).await;
    assert_eq!(listed(&loaded), (0, 2000));
    // Four hours later the beginning has been forgotten.
    let bounds = (2001..=5000).map(|i| i * SEGMENT_MS);
    script.set(|s| {
        s.bounds.extend(bounds);
        s.gone = true;
    });
    let mut xml = loaded.clone();
    while xml.contains(r#"type="dynamic""#) {
        tokio::time::sleep(Duration::from_secs(5)).await;
        xml = refreshed(&broadcast, &xml).await;
    }
    assert!(xml.contains(r#"type="static" mediaPresentationDuration="PT24999.999S""#));
    assert!(xml.contains(r#"presentationTimeOffset="0""#));
    let (first, count) = listed(&xml);
    assert_eq!(first + count, 5000);

    // Somebody whose window began later has another zero.
    let from = 3000 * SEGMENT_MS;
    let xml = broadcast.manifest(now_unix(), false, Some(from)).await;
    let xml = xml.unwrap();
    assert!(xml.contains(r#"type="static" mediaPresentationDuration="PT9999.999S""#));
    assert!(xml.contains(r#"presentationTimeOffset="15000000" startNumber="3000""#));
}

#[tokio::test(start_paused = true)]
async fn whoever_comes_after_the_end_gets_the_whole_recording() {
    let script = Script::running(1000);
    script.set(|s| s.dvr = false);
    let broadcast = script.broadcast();
    let loaded = manifest(&broadcast).await;
    script.set(|s| s.on_air = false);
    for _ in 0..12 {
        tokio::time::sleep(Duration::from_secs(5)).await;
        broadcast.watch();
    }
    // The tracker found out by itself, and has the URLs of the recording since.
    assert!(broadcast.outlook().unwrap().ended);
    assert!(!broadcast.source().facts.on_air);
    let watching = refreshed(&broadcast, &loaded).await;
    assert_eq!(listed(&watching), (994, 6));

    // At first YouTube does not say more about it.
    script.set(|s| s.valid_from = u32::MAX);
    let known = Source::clone(&broadcast.source());
    broadcast.offer(known.clone());
    let recording = || async {
        let xml = broadcast.manifest(now_unix(), true, None).await;
        listed(&xml.unwrap())
    };
    assert_eq!(recording().await, (994, 6), "better than nothing");
    script.set(|s| s.valid_from = 0);
    script.forget();
    // `/play` offers what it has twice.
    broadcast.offer(known.clone());
    let (listed_now, ()) = tokio::join!(recording(), async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        broadcast.offer(known.clone());
    });
    assert_eq!(listed_now, (0, 1000));
    broadcast.offer(known.clone());
    assert_eq!(recording().await, (0, 1000));
    assert_eq!(script.calls("HEAD"), 1, "one look is enough");
    assert_eq!(listed(&refreshed(&broadcast, &loaded).await), (994, 6));
}

#[tokio::test(start_paused = true)]
async fn urls_that_are_refused_when_new_are_not_renewed_all_the_time() {
    let script = Script::running(2000);
    let broadcast = script.broadcast();
    manifest(&broadcast).await;
    script.set(|s| s.valid_from = u32::MAX);
    for round in 0..120 {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let viewers = (0..4).map(|v| broadcast.segment(PICTURE, 1000 + v * 200 + round));
        for body in futures::future::join_all(viewers).await {
            assert!(matches!(body, Err(MediaFetchError::Expired)));
        }
    }
    let calls = script.calls("player");
    assert!((10..=25).contains(&calls), "{calls} in ten minutes");

    // Soon after YouTube takes its URLs back, everything goes on.
    let minted = script.stage.borrow().minted;
    script.set(|s| s.valid_from = minted + 1);
    tokio::time::sleep(Duration::from_secs(60)).await;
    broadcast.segment(PICTURE, 1999).await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn nobody_watching_means_no_requests() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    manifest(&broadcast).await;
    tokio::time::sleep(Duration::from_secs(200)).await;
    assert_eq!(broadcast.outlook(), None);
    script.forget();
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(script.log.lock().unwrap().len(), 0);

    script.set(|s| s.bounds.extend((1001..=1500).map(|i| i * SEGMENT_MS)));
    assert_eq!(listed(&manifest(&broadcast).await), (0, 1500));
}

#[tokio::test(start_paused = true)]
async fn irregular_hours_come_from_the_playlist_and_the_rest_from_headers() {
    let script = Script::irregular();
    let bounds = script.stage.borrow().bounds.clone();
    let broadcast = script.broadcast();
    let xml = manifest(&broadcast).await;
    assert_eq!(listed(&xml), (1280, 720));
    assert!(xml.contains(&format!(r#"t="{}""#, bounds[1280])));
    assert!(xml.contains(r#"d="1200"/>"#));
    assert_eq!(script.calls("playlist"), 1);

    // Later viewers can go further back, as far as a bounded number of lookups reached.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(
        listed(&refreshed(&broadcast, &xml).await),
        (1280, 720),
        "a player that is running keeps its window"
    );
    let (first, count) = listed(&manifest(&broadcast).await);
    assert!(first < 900, "{first}");
    assert_eq!(first + count, 2000);
    assert!(script.calls("probe") < 60);
}

#[tokio::test(start_paused = true)]
async fn an_interruption_is_not_papered_over() {
    // The encoder was off for ten minutes 300 segments ago. The playlist does not say so.
    let mut bounds: Vec<u64> = (0..=700).map(|i| i * SEGMENT_MS).collect();
    bounds.extend((1..=300).map(|i| 700 * SEGMENT_MS + 600_000 + i * SEGMENT_MS));
    let script = Script::with(bounds);
    script.set(|s| s.playlist = Some((280, vec![SEGMENT_MS; 720])));
    let broadcast = script.broadcast();
    manifest(&broadcast).await;
    tokio::time::sleep(Duration::from_secs(4)).await;
    let (first, count) = listed(&manifest(&broadcast).await);
    assert_eq!((first, count), (701, 299), "the longest verified stretch");
}

#[tokio::test(start_paused = true)]
async fn broadcasts_without_rewind_list_six_segments() {
    let script = Script::running(1000);
    script.set(|s| s.dvr = false);
    let broadcast = script.broadcast();
    assert_eq!(listed(&manifest(&broadcast).await), (994, 6));
    assert_eq!(broadcast.outlook().unwrap().window_ms, 30_000);
    tokio::time::sleep(Duration::from_secs(5)).await;
    script.set(|s| s.bounds.push(1001 * SEGMENT_MS));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(listed(&manifest(&broadcast).await), (995, 6));
}

#[tokio::test(start_paused = true)]
async fn a_finished_broadcast_plays_from_its_beginning() {
    let script = Script::running(500);
    script.set(|s| s.on_air = false);
    let broadcast = script.broadcast();
    let xml = broadcast.manifest(now_unix(), true, None).await.unwrap();
    assert!(xml.contains(r#"type="static" mediaPresentationDuration="PT2500.000S""#));
    assert_eq!(listed(&xml), (0, 500));
    script.forget();
    tokio::time::sleep(Duration::from_secs(60)).await;
    broadcast.manifest(now_unix(), true, None).await.unwrap();
    assert_eq!(script.log.lock().unwrap().len(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_recording_offered_while_people_watch_is_looked_at_once() {
    let script = Script::running(500);
    let broadcast = script.broadcast();
    manifest(&broadcast).await;
    script.forget();
    script.set(|s| {
        s.on_air = false;
        s.lifetime_secs += 60;
    });
    broadcast.offer(script.stage.borrow().source());
    let later = async {
        tokio::time::sleep(Duration::from_millis(1)).await;
        manifest(&broadcast).await
    };
    let (first, second) = tokio::join!(manifest(&broadcast), later);
    assert!(first.contains(r#"type="static""#), "{first}");
    assert_eq!(first, second);
    assert_eq!(script.calls("HEAD"), 1);
}

#[tokio::test(start_paused = true)]
async fn what_was_seen_stays_until_the_recording_can_be_read() {
    let script = Script::running(500);
    let broadcast = script.broadcast();
    manifest(&broadcast).await;
    script.set(|s| {
        s.on_air = false;
        s.lifetime_secs += 60;
        s.valid_from = u32::MAX;
    });
    broadcast.offer(script.stage.borrow().source());
    tokio::time::sleep(Duration::from_millis(1)).await;
    let xml = manifest(&broadcast).await;
    assert!(xml.contains(r#"type="static""#), "{xml}");
    assert_eq!(listed(&xml), (0, 500));
}

#[tokio::test(start_paused = true)]
async fn a_clock_that_starts_over_sends_viewers_back_to_the_start() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    let before = now_unix() - 5;
    broadcast.manifest(before, false, None).await.unwrap();
    script.set(|s| {
        s.first_seq = 1000;
        s.bounds = vec![0, SEGMENT_MS];
    });
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert_eq!(
        broadcast.manifest(before, false, None).await,
        Err(MediaFetchError::Expired)
    );
    let after = broadcast
        .manifest(now_unix() + 1, false, None)
        .await
        .unwrap();
    assert_eq!(listed(&after), (1000, 1));
}

#[tokio::test(start_paused = true)]
async fn a_broken_connection_is_picked_up_where_it_stopped() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    manifest(&broadcast).await;
    script.set(|s| s.cut_at = Some(700));
    let body = broadcast.segment(PICTURE, 990).await.unwrap();
    let expected = segment_bytes(990 * SEGMENT_MS, SEGMENT_MS, &[990u64 as u8; 3000]);
    assert_eq!(body.bytes().await.unwrap(), expected);
    assert_eq!(script.calls("resume 160 990"), 1);
}

#[tokio::test(start_paused = true)]
async fn caption_segments_arrive_as_webvtt() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    let body = broadcast.segment(CAPTIONS, 720).await.unwrap();
    let vtt = body.bytes().await.unwrap();
    assert_eq!(body.len(), Some(vtt.len() as u64));
    assert_eq!(
        vtt,
        "WEBVTT\n\n01:00:00.000 --> 01:00:02.000\nhello\n\n".as_bytes()
    );
}

#[tokio::test(start_paused = true)]
async fn warming_up_fetches_what_the_player_starts_with() {
    let script = Script::running(1000);
    let broadcast = script.broadcast();
    broadcast.warm(&Semaphore::new(MAX_WARMING)).await;
    // Behind the newest by the usual delay: the default sound and what a slow and a fast
    // connection begin with.
    for wanted in [
        "140 996", "140 997", "137 996", "160 996", "160 997", "247 996", "247 997",
    ] {
        assert_eq!(script.calls(wanted), 1, "{wanted}");
    }
    broadcast.segment(PICTURE, 996).await.unwrap();
    assert_eq!(script.calls("160 996"), 1);
}

#[tokio::test(start_paused = true)]
async fn warming_up_many_broadcasts_has_one_limit() {
    let script = Script::running(1000);
    let broadcasts: Vec<_> = (0..10).map(|_| script.broadcast()).collect();
    let slots = Semaphore::new(MAX_WARMING);
    futures::future::join_all(broadcasts.iter().map(|b| b.warm(&slots))).await;
    let media: usize = ["137", "140", "160", "247"]
        .map(|id| script.calls(id))
        .iter()
        .sum();
    assert_eq!(media, MAX_WARMING);
    assert_eq!(slots.available_permits(), MAX_WARMING);
}

#[tokio::test(start_paused = true)]
async fn a_guess_costs_one_look() {
    let script = Script::irregular();
    let broadcast = script.broadcast();
    broadcast.glance().await;
    assert!(broadcast.outlook().is_some(), "ready for whoever opens it");
    let looked = script.log.lock().unwrap().len();
    assert!(looked <= 8, "{:?}", script.log);
    tokio::time::sleep(Duration::from_secs(60)).await;
    let log = script.log.lock().unwrap().clone();
    let media = log
        .iter()
        .any(|l| !matches!(l.split(' ').next(), Some("HEAD" | "probe" | "playlist")));
    assert!(!media && log.len() <= looked + 4, "{log:?}");
    assert_eq!(broadcast.outlook(), None, "nobody came");

    // It is followed as usual when somebody opens it after all.
    broadcast.glance().await;
    script.forget();
    let first = listed(&manifest(&broadcast).await).0;
    assert_eq!(script.log.lock().unwrap().len(), 0, "all of it was known");
    tokio::time::sleep(Duration::from_secs(60)).await;
    assert!(listed(&manifest(&broadcast).await).0 < first);
}

#[tokio::test(start_paused = true)]
async fn the_hub_keeps_one_view_per_run_and_forgets_the_oldest() {
    let hub = LiveHub::default();
    let script = Script::running(100);
    let open = |video_id: &str, source: Source| {
        hub.open(video_id, source, |source| {
            let origin: Arc<dyn Origin> = Arc::new(ScriptedOrigin(Arc::clone(&script)));
            Broadcast::new(video_id, source, origin, MediaCache::new(0))
        })
    };
    let first = open(VIDEO, source(0, 1000, true, true));
    let again = open(VIDEO, source(7, 2000, true, true));
    assert!(Arc::ptr_eq(&first, &again));
    assert!(first.source().formats.video[0].url.contains("minted=7"));
    open(VIDEO, source(3, 1500, true, true));
    assert!(
        first.source().formats.video[0].url.contains("minted=7"),
        "older URLs never replace newer ones"
    );
    let mut second_run = source(8, 2000, true, true);
    second_run.run = format!("{VIDEO}.2");
    assert!(!Arc::ptr_eq(&first, &open(VIDEO, second_run)));

    for n in 0..2 * MAX_BROADCASTS {
        tokio::time::sleep(Duration::from_secs(1)).await;
        open(&format!("video{n}"), source(0, 1000, true, true));
    }
    assert_eq!(hub.lock().len(), MAX_BROADCASTS);
    assert!(hub.get(VIDEO).is_none() && hub.get("video127").is_some());
}

/// Knows one broadcast. What else belongs to its page never arrives.
struct SlowPage;

impl Transport for SlowPage {
    fn send(&self, request: HttpRequest) -> BoxFuture<'static, Result<HttpReply, YouTubeError>> {
        Box::pin(async move {
            if !request.url.contains("/player?") {
                std::future::pending::<()>().await;
            }
            let expire = now_unix() + 20_000;
            let format = |itag: u32, mime: &str| {
                json!({
                    "itag": itag, "mimeType": mime, "bitrate": 100_000, "height": 720,
                    "url": format!("https://rr1---sn-x.googlevideo.com/videoplayback?id={VIDEO}.1&expire={expire}&itag={itag}"),
                    "targetDurationSec": 5.0, "maxDvrDurationSec": 43_200.0,
                })
            };
            let answer = json!({
                "playabilityStatus": {"status": "OK"},
                "videoDetails": {
                    "videoId": VIDEO, "title": "On air", "isLive": true, "isLiveContent": true,
                    "channelId": "UCabcdefghijklmnopqrstuv", "author": "A channel",
                },
                "streamingData": {
                    "expiresInSeconds": "21540",
                    "adaptiveFormats": [
                        format(136, "video/mp4; codecs=\"avc1.4d401f\""),
                        format(140, "audio/mp4; codecs=\"mp4a.40.2\""),
                    ],
                },
            });
            Ok(HttpReply {
                status: 200,
                body: answer.to_string().into(),
                ..Default::default()
            })
        })
    }
}

#[tokio::test(start_paused = true)]
async fn a_forgotten_broadcast_goes_on_without_the_rest_of_its_page() {
    let temp = tempfile::tempdir().unwrap();
    let addr = "127.0.0.1:0".parse().unwrap();
    let config = Config::default_for_tests(addr, temp.path().join("data"), temp.path().into());
    let anonymous = mchub_youtube::YouTubeEngineConfig::anonymous();
    let engine = YouTubeEngine::with_transport(anonymous, Arc::new(SlowPage)).unwrap();
    let visitor = engine.visitor_session();
    assert!(visitor.seed_visitor_data("CgtWaXNpdG9yMTIz", chrono::Utc::now()));
    let state = AppState::with_youtube(config, Some(engine)).unwrap();
    let engine = &state.tube.engine;
    let watch = engine.extract_play(VIDEO, Lane::Playback).await.unwrap();
    let url = manifest_url(&state, "ann", &watch).unwrap();
    let sealed = url.split('/').rev().nth(1).unwrap();

    // Both the view and the extraction are gone, as after a restart.
    state.tube.live.lock().clear();
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(engine.cached_watch(VIDEO).is_none());

    let ann = TubeAuthUser {
        user_id: "ann".into(),
        token_hash: String::new(),
        user: UserSummary {
            id: "ann".into(),
            username: "ann".into(),
            display_name: "Ann".into(),
            is_admin: false,
            has_avatar: false,
            avatar_url: None,
        },
    };
    let begun = tokio::time::Instant::now();
    let found = authorize(&state, &ann, sealed).await;
    assert!(found.is_ok_and(|(_, broadcast)| broadcast.video_id == VIDEO));
    assert_eq!(begun.elapsed(), Duration::ZERO);
}

#[tokio::test]
async fn a_guess_keeps_its_turn_until_the_look_is_over() {
    let temp = tempfile::tempdir().unwrap();
    let addr = SocketAddr::from(([127, 0, 0, 1], 0));
    let config = Config::default_for_tests(addr, temp.path().join("data"), temp.path().into());
    let state = AppState::new(config).unwrap();
    let script = Script::running(1000);
    let hub = &state.tube.live;
    let broadcast = hub.open(VIDEO, source(0, 9000, true, true), |_| script.broadcast());
    let watch = ExtractedWatch {
        player: player(0, 9000, true, true),
        selection: Default::default(),
        audio_tracks: Vec::new(),
        qualities: Vec::new(),
        client_profile: profile(),
        complete: false,
    };
    crate::tube::warm::warm_guess(&state, &watch, &Default::default(), 0.0).await;
    assert!(broadcast.outlook().is_some());
    assert_eq!(script.calls("1"), 0, "no pictures and no sound for a guess");
}

#[tokio::test]
async fn routes_serve_only_the_viewer_the_token_names() {
    let temp = tempfile::tempdir().unwrap();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let origin = format!("http://{addr}");
    let mut config = Config::default_for_tests(addr, temp.path().join("data"), temp.path().into());
    config.public_origin = Some(origin.clone());
    config.demo_mode = true;
    let state = AppState::new(config).unwrap();
    state.db.seed_demo_data().unwrap();
    let app = crate::build_router(Arc::clone(&state));
    tokio::spawn(async move {
        let app = app.into_make_service_with_connect_info::<SocketAddr>();
        axum::serve(listener, app).await.unwrap();
    });

    let script = Script::running(1000);
    let broadcast = state
        .tube
        .live
        .open(VIDEO, source(0, 9000, true, true), |_| script.broadcast());
    let http = reqwest::Client::builder().no_gzip().build().unwrap();
    let login = http
        .post(format!("{origin}/api/hub/auth/login"))
        .header("Origin", &origin)
        .json(&json!({ "username": "alex", "password": "demo" }))
        .send()
        .await
        .unwrap();
    let cookie = login.headers()["set-cookie"].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_string();
    let me: serde_json::Value = login.json().await.unwrap();
    let my_id = me["user"]["id"].as_str().unwrap();

    let token = |uid: &str, run: &str, exp: i64| {
        let now = now_unix();
        let token = SealedLive {
            k: TOKEN_KIND.into(),
            uid: uid.into(),
            vid: VIDEO.into(),
            run: run.into(),
            rec: false,
            iat: now,
            exp: now + exp,
        };
        seal_json(&state.crypto, &token).unwrap()
    };
    let get = |path: String, signed_in: bool| {
        let mut request = http.get(format!("{origin}{ROUTE_PREFIX}/{path}"));
        if signed_in {
            request = request.header("Cookie", &cookie);
        }
        async move {
            request
                .header("Accept-Encoding", "gzip")
                .send()
                .await
                .unwrap()
        }
    };
    let mine = token(my_id, &broadcast.run, 60);

    let manifest = get(format!("{mine}/manifest.mpd"), true).await;
    assert_eq!(manifest.status(), 200);
    assert_eq!(manifest.headers()["content-type"], "application/dash+xml");
    assert_eq!(manifest.headers()["cache-control"], "no-store");
    assert_eq!(manifest.headers()["content-encoding"], "gzip");
    assert!(manifest.bytes().await.unwrap().len() < 1500);
    let again = http
        .get(format!(
            "{origin}{ROUTE_PREFIX}/{mine}/manifest.mpd?from=4000000"
        ))
        .header("Cookie", &cookie);
    let again = again.send().await.unwrap().text().await.unwrap();
    assert_eq!(listed(&again), (800, 200));

    let segment = get(format!("{mine}/{SOUND}/990"), true).await;
    assert_eq!(segment.status(), 200);
    assert_eq!(segment.headers()["content-type"], "audio/mp4");
    assert_eq!(segment.headers()["cache-control"], SEGMENT_CACHE);
    assert!(segment.headers().get("content-encoding").is_none());
    let len: usize = segment.headers()["content-length"]
        .to_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(segment.bytes().await.unwrap().len(), len);

    // A caption segment that cannot be had is silence, not an error.
    let captions = get(format!("{mine}/{CAPTIONS}/5000"), true).await;
    assert_eq!(captions.headers()["cache-control"], "no-store");
    assert_eq!(captions.text().await.unwrap(), "WEBVTT\n\n");

    for (path, signed_in, status) in [
        (format!("{mine}/manifest.mpd"), false, 401),
        (format!("{mine}/{SOUND}/990"), false, 401),
        (format!("{mine}/{SOUND}/5000"), true, 404),
        (format!("{mine}/999/990"), true, 404),
        (
            format!("{}/{SOUND}/990", token("somebody", &broadcast.run, 60)),
            true,
            403,
        ),
        (
            format!("{}/manifest.mpd", token(my_id, &broadcast.run, -1)),
            true,
            410,
        ),
        (
            format!("{}/{SOUND}/990", token(my_id, "abcdefghijk.0", 60)),
            true,
            410,
        ),
        ("nonsense/manifest.mpd".to_string(), true, 404),
    ] {
        let response = get(path.clone(), signed_in).await;
        assert_eq!(response.status().as_u16(), status, "{path}");
        assert_eq!(
            response.headers().contains_key("x-tube-reextract"),
            status == 410
        );
    }
}
