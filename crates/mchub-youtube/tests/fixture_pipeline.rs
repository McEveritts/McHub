//! Offline integration tests over synthetic fixtures shaped like current
//! InnerTube / feed / manifest responses (all names, ids and tokens are
//! fictional). They exercise the public API end to end: parse → decipher
//! splice → select → DASH synthesis, plus every metadata parser.

use mchub_models::{TubeSearchItem, TubeVideoKind};
use mchub_youtube::clients::ClientRegistry;
use mchub_youtube::innertube::browse::{
    parse_channel_page, parse_playlist_page, resolve_url_locally, ChannelTab, LocalResolve,
};
use mchub_youtube::innertube::comments::{
    extract_comments_count_from_next, extract_comments_token_from_next, parse_comments_response,
};
use mchub_youtube::innertube::player::{
    check_playability, finalize_formats, parse_next_response, parse_player_response,
};
use mchub_youtube::innertube::search::parse_search_response;
use mchub_youtube::jsc::JscSolution;
use mchub_youtube::{
    normalize_youtube_vtt, parse_youtube_atom_feed, select_formats, synthesize_dash_mpd, HlsMaster,
    MediaFormat, MpdTextTrack,
};
use quick_xml::events::Event;
use quick_xml::Reader;
use serde_json::Value;
use std::collections::HashMap;
use url::Url;

const VID: &str = "AbCdEfGhIjK";
const CH: &str = "UCabcdefghijklmnopqrstuv";

fn fixture(name: &str) -> String {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {path}: {e}"))
}

fn json_fixture(name: &str) -> Value {
    serde_json::from_str(&fixture(name)).unwrap_or_else(|e| panic!("parse {name}: {e}"))
}

/// Deterministic stand-in for the EJS solver output.
fn fake_solution(n: &[String], sig: &[String]) -> JscSolution {
    JscSolution {
        n: n.iter()
            .map(|c| (c.clone(), format!("solvedN{}", c.len())))
            .collect(),
        sig: sig
            .iter()
            .map(|c| (c.clone(), format!("SOLVED{}", c.replace('_', ""))))
            .collect(),
    }
}

fn deciphered_formats() -> Vec<MediaFormat> {
    let json = json_fixture("player_tv_cipher.json");
    check_playability(&json).expect("playable");
    let player = parse_player_response(&json, VID).expect("player parses");
    let solution = fake_solution(&player.n_challenges(), &player.sig_challenges());
    finalize_formats(&player.formats, Some(&solution), None, true)
}

#[test]
fn player_response_metadata_captions_and_storyboard() {
    let json = json_fixture("player_tv_cipher.json");
    let player = parse_player_response(&json, VID).expect("player parses");
    assert_eq!(player.video.video_id, VID);
    assert_eq!(player.video.channel_id, CH);
    assert_eq!(player.video.duration_secs, Some(213));
    assert_eq!(player.video.views, Some(1_234_567));
    assert!(player.video.title.contains("<Tiny> Engine & Friends"));
    assert!(
        player
            .video
            .thumbnail_url
            .starts_with("https://i.ytimg.com/vi/"),
        "non-allowlisted thumbnail host must lose even when larger: {}",
        player.video.thumbnail_url
    );
    assert!(!player.is_live && !player.is_made_for_kids);
    assert_eq!(player.expires_in_secs, 21_540);

    // Challenges: one n per URL family, one sig per ciphered format (deduped).
    let mut n = player.n_challenges();
    n.sort();
    assert_eq!(
        n,
        vec!["nChallengeA".to_string(), "nChallengeB".to_string()]
    );
    assert!(player
        .sig_challenges()
        .contains(&"SIG_PROG_0123456789".to_string()));

    // Captions: absolute, forced to WebVTT, foreign hosts dropped.
    assert_eq!(player.captions.len(), 2, "{:?}", player.captions);
    for track in &player.captions {
        assert!(
            track
                .vtt_url
                .starts_with("https://www.youtube.com/api/timedtext?"),
            "{}",
            track.vtt_url
        );
        assert!(
            track.vtt_url.contains("fmt=vtt") && !track.vtt_url.contains("srv3"),
            "{}",
            track.vtt_url
        );
    }
    let de = player
        .captions
        .iter()
        .find(|c| c.lang == "de")
        .expect("asr track");
    assert!(de.is_auto);

    let sb = player.storyboard.as_ref().expect("storyboard");
    assert_eq!(
        (sb.frame_width, sb.frame_height, sb.cols, sb.rows),
        (160, 90, 5, 5)
    );
    assert!(!sb.sheet_urls.is_empty());
    let first = &sb.sheet_urls[0];
    assert!(
        first.starts_with(&format!(
            "https://i.ytimg.com/sb/{VID}/storyboard3_L2/M0.jpg"
        )),
        "{first}"
    );
    assert!(
        first.contains("sigh=rs$AOn4CCC") || first.contains("sigh=rs%24AOn4CCC"),
        "{first}"
    );
}

#[test]
fn deciphered_urls_keep_raw_query_and_splice_solutions() {
    let formats = deciphered_formats();
    let f137 = formats.iter().find(|f| f.itag == 137).expect("itag 137");
    let url = &f137.url;
    assert!(url.contains("sig=SOLVEDSIG137abcdefghij"), "{url}");
    assert!(url.contains("n=solvedN11"), "{url}");
    assert!(!url.contains("nChallengeA"), "{url}");
    // Signed parameters keep their exact encoding.
    assert!(
        url.contains("sparams=expire%2Cei%2Cip%2Cid%2Citag"),
        "{url}"
    );
    assert!(url.contains("mime=video%2Fmp4"), "{url}");
    assert!(url.contains("&lsig=LSIG137"), "{url}");

    // Without solutions, ciphered formats are dropped when solutions are required.
    let json = json_fixture("player_tv_cipher.json");
    let player = parse_player_response(&json, VID).unwrap();
    assert!(finalize_formats(&player.formats, None, None, true).is_empty());
}

#[test]
fn format_selection_and_dash_synthesis() {
    let formats = deciphered_formats();
    let selection = select_formats(&formats, 0);

    // OTF (400) and invalid-SegmentBase (399, clen 0) are excluded.
    let video: Vec<u32> = selection.video.iter().map(|f| f.itag).collect();
    assert_eq!(video.len(), 3, "{video:?}");
    assert!(
        video[..2].contains(&137) && video[..2].contains(&248),
        "1080p first: {video:?}"
    );
    assert_eq!(video[2], 136);

    // Audio: exact duplicate removed, IAMF excluded, original before dub,
    // non-DRC before DRC.
    let audio: Vec<(u32, bool, String)> = selection
        .audio
        .iter()
        .map(|f| (f.itag, f.is_drc, f.language()))
        .collect();
    assert_eq!(audio.len(), 4, "{audio:?}");
    assert!(!audio.iter().any(|(itag, _, _)| *itag == 773));
    assert!(
        selection.audio[0].is_original_audio() && !selection.audio[0].is_drc,
        "{audio:?}"
    );
    let first_drc = audio
        .iter()
        .position(|a| a.1)
        .expect("drc kept as alternate");
    let last_plain_original = audio.iter().rposition(|a| !a.1 && a.2 == "en").unwrap();
    assert!(last_plain_original < first_drc, "{audio:?}");
    assert!(audio.iter().any(|a| a.2 == "es"));

    assert_eq!(selection.progressive.as_ref().map(|f| f.itag), Some(18));
    let m4a = selection
        .audio_only_m4a
        .as_ref()
        .expect("itag 140 fallback");
    assert_eq!((m4a.itag, m4a.language().as_str()), (140, "en"));

    // DRC ("stable volume") is offered as its own option of the original track.
    let tracks = selection.audio_tracks();
    assert_eq!(tracks.len(), 3, "{tracks:?}");
    assert!(tracks
        .iter()
        .any(|t| t.is_original && t.lang == "en" && !t.is_drc));
    assert!(tracks.iter().any(|t| t.is_original && t.is_drc));
    assert!(tracks.iter().any(|t| !t.is_original && t.lang == "es"));
    let qualities = selection.qualities();
    assert_eq!(qualities.first().map(|q| q.height), Some(1080));

    // Height cap keeps only 720p and records it.
    let capped = select_formats(&formats, 720);
    assert!(capped.capped_by_max_height);
    assert_eq!(
        capped.video.iter().map(|f| f.itag).collect::<Vec<_>>(),
        vec![136]
    );

    // MPD: well-formed, escaped BaseURLs, SegmentBase for every
    // representation, one main audio role, WebVTT text sets.
    let json = json_fixture("player_tv_cipher.json");
    let player = parse_player_response(&json, VID).unwrap();
    let text = MpdTextTrack::from_captions(&player.captions, |c| {
        format!("/api/hub/tube/captions?lang={}&x=1", c.lang)
    });
    let mpd = synthesize_dash_mpd(213.0, &selection.video, &selection.audio, &text, |f| {
        format!("/api/hub/tube/stream/{}?k={}&x=1", f.itag, f.xtags_hash())
    });
    assert!(
        mpd.contains("mediaPresentationDuration=\"PT213.000S\""),
        "{mpd}"
    );
    assert!(mpd.contains("&amp;x=1"), "BaseURL must be XML-escaped");

    let mut reader = Reader::from_str(&mpd);
    let (mut reps, mut segment_bases, mut inits, mut text_sets, mut main_roles) = (0, 0, 0, 0, 0);
    let mut in_audio = false;
    loop {
        match reader.read_event().expect("well-formed MPD") {
            Event::Start(e) | Event::Empty(e) => {
                let attrs: HashMap<String, String> = e
                    .attributes()
                    .flatten()
                    .map(|a| (a.key.as_ref().to_string(), a.value.to_string()))
                    .collect();
                match e.name().as_ref() {
                    "AdaptationSet" => {
                        let kind = attrs
                            .get("contentType")
                            .or_else(|| attrs.get("mimeType"))
                            .cloned()
                            .unwrap_or_default();
                        in_audio = kind.starts_with("audio");
                        if kind.starts_with("text") {
                            text_sets += 1;
                        }
                    }
                    "Representation" => reps += 1,
                    "SegmentBase" => {
                        segment_bases += 1;
                        assert!(attrs.contains_key("indexRange"), "{attrs:?}");
                    }
                    "Initialization" => inits += 1,
                    "Role"
                        if in_audio && attrs.get("value").map(String::as_str) == Some("main") =>
                    {
                        main_roles += 1
                    }
                    _ => {}
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    let media_reps = selection.video.len() + selection.audio.len();
    assert!(reps >= media_reps, "{reps} < {media_reps}");
    assert_eq!(segment_bases, media_reps);
    assert_eq!(inits, media_reps);
    assert_eq!(text_sets, 2);
    assert!(
        main_roles >= 1,
        "an original audio set must be Role=main:\n{mpd}"
    );
}

#[test]
fn premium_video_pipeline_preserves_356_and_721_in_mpd_and_qualities() {
    let mut json = json_fixture("player_tv_cipher.json");
    let adaptive = json["streamingData"]["adaptiveFormats"]
        .as_array_mut()
        .expect("adaptiveFormats");
    let base_url =
        "https://rr1---sn-test.googlevideo.com/videoplayback?expire=1900000000&n=nChallengeA&clen=48000000";
    adaptive.push(serde_json::json!({
        "itag": 356,
        "url": base_url,
        "mimeType": "video/webm; codecs=\"vp9\"",
        "bitrate": 4_800_000,
        "width": 1920,
        "height": 1080,
        "fps": 30,
        "qualityLabel": "1080p Premium",
        "contentLength": "48000000",
        "approxDurationMs": "213000",
        "initRange": {"start": "0", "end": "219"},
        "indexRange": {"start": "220", "end": "1400"}
    }));
    adaptive.push(serde_json::json!({
        "itag": 721,
        "url": base_url,
        "mimeType": "video/mp4; codecs=\"av01.0.09M.08\"",
        "bitrate": 2_400_000,
        "width": 1920,
        "height": 1080,
        "fps": 60,
        "qualityLabel": "1080p60 Premium",
        "contentLength": "48000000",
        "approxDurationMs": "213000",
        "initRange": {"start": "0", "end": "699"},
        "indexRange": {"start": "700", "end": "1400"}
    }));
    adaptive.push(serde_json::json!({
        "itag": 356,
        "url": base_url,
        "mimeType": "video/webm; codecs=\"vp9\"",
        "bitrate": 5_000_000,
        "width": 1920,
        "height": 1080,
        "fps": 30,
        "qualityLabel": "1080p Premium",
        "drmFamilies": ["WIDEVINE"]
    }));

    check_playability(&json).expect("playable");
    let player = parse_player_response(&json, VID).expect("player parses");
    let solution = fake_solution(&player.n_challenges(), &player.sig_challenges());
    let formats = finalize_formats(&player.formats, Some(&solution), None, true);
    let selection = select_formats(&formats, 0);

    // DRM duplicate was skipped; both 721 and 356 survived and rank ahead of standard 1080p.
    let video_itags: Vec<u32> = selection.video.iter().map(|f| f.itag).collect();
    assert_eq!(video_itags[0], 721, "{video_itags:?}");
    assert_eq!(video_itags[1], 356, "{video_itags:?}");
    assert_eq!(
        video_itags.iter().filter(|&&id| id == 356).count(),
        1,
        "DRM 356 must be dropped"
    );

    let qualities = selection.qualities();
    assert_eq!(qualities[0].label, "1080p60 Premium · AV1");
    assert!(qualities[0].is_premium);
    assert_eq!(qualities[1].label, "1080p Premium · VP9");
    assert!(qualities[1].is_premium);
    assert!(qualities
        .iter()
        .any(|q| q.label == "1080p · VP9" && !q.is_premium));

    let mpd = synthesize_dash_mpd(213.0, &selection.video, &selection.audio, &[], |f| {
        format!("/api/hub/tube/s/{}", f.representation_id())
    });
    assert_eq!(mpd.matches("<Label>Premium</Label>").count(), 2, "{mpd}");
    assert!(mpd.contains(r#"id="356""#));
    assert!(mpd.contains(r#"id="721""#));
}

#[test]
fn search_initial_page_reads_primary_contents_despite_response_commands() {
    let json = json_fixture("search_initial.json");
    let page = parse_search_response(&json, "rust", "all");
    let videos: Vec<&str> = page
        .items
        .iter()
        .filter_map(|i| match i {
            TubeSearchItem::Video(v) => Some(v.video_id.as_str()),
            _ => None,
        })
        .collect();
    assert!(videos.contains(&"Vid00000001"), "{:?}", page.items);
    assert!(!videos.contains(&"AdAdAdAdAd1"), "ads must be skipped");
    assert_eq!(
        videos.iter().filter(|v| **v == "Vid00000001").count(),
        1,
        "deduplicated"
    );

    let v = page
        .items
        .iter()
        .find_map(|i| match i {
            TubeSearchItem::Video(v) if v.video_id == "Vid00000001" => Some(v),
            _ => None,
        })
        .unwrap();
    assert_eq!(v.channel_id, CH);
    assert!(v.channel_verified);
    assert_eq!(v.duration_secs, Some(754));
    assert_eq!(v.views, Some(1234));

    let short = page.items.iter().find_map(|i| match i {
        TubeSearchItem::Video(v) if v.video_id == "Short000001" => Some(v),
        _ => None,
    });
    assert_eq!(
        short.map(|s| s.kind),
        Some(TubeVideoKind::Short),
        "{:?}",
        page.items
    );

    assert!(page.items.iter().any(
        |i| matches!(i, TubeSearchItem::Channel(c) if c.channel_id == "UCzyxwvutsrqponmlkjihgfe")
    ));
    assert!(page
        .items
        .iter()
        .any(|i| matches!(i, TubeSearchItem::Playlist(p) if p.playlist_id == "PLfixture0000000000000000000000001")));
    assert!(page
        .next_cursor
        .as_deref()
        .is_some_and(|c| c.starts_with("EpMD")));

    let cont = parse_search_response(&json_fixture("search_continuation.json"), "rust", "all");
    assert_eq!(cont.items.len(), 1);
    assert_eq!(
        cont.next_cursor.as_deref(),
        Some("EpMDEgRydXN0GoYDU0JTQ0FRdFNjM1Z6WkVWa0xVRkRSUUFTR3ROcF9TRUFSQ2hfcGFnZTM")
    );
}

#[test]
fn next_response_metadata_related_chapters_and_comments_entry() {
    let json = json_fixture("next.json");
    let info = parse_next_response(&json);
    assert_eq!(info.channel_id.as_deref(), Some(CH));
    assert_eq!(info.channel_name.as_deref(), Some("Fixture Channel"));
    assert!(info.channel_verified);
    assert_eq!(
        info.subscriber_count_text.as_deref(),
        Some("98.7K subscribers")
    );
    assert_eq!(info.like_count, Some(45_678));
    assert_eq!(info.view_count, Some(1_234_567));
    assert!(info
        .description
        .as_deref()
        .is_some_and(|d| d.contains("1:05 Parsing & tokens")));

    let chapters: Vec<(String, f64)> = info
        .chapters
        .iter()
        .map(|c| (c.title.clone(), c.start_secs))
        .collect();
    assert_eq!(
        chapters,
        vec![
            ("Intro".into(), 0.0),
            ("Parsing & tokens".into(), 65.0),
            ("Wrap-up".into(), 150.0)
        ]
    );

    let related: Vec<&str> = info.related.iter().map(|v| v.video_id.as_str()).collect();
    assert!(
        related.contains(&"Rel00000001") && related.contains(&"Rel00000002"),
        "{related:?}"
    );
    let rel2 = info
        .related
        .iter()
        .find(|v| v.video_id == "Rel00000002")
        .unwrap();
    assert_eq!(rel2.duration_secs, Some(3723));
    assert_eq!(
        rel2.views,
        Some(3456),
        "accessibility label beats the abbreviated count"
    );
    let rel1 = info
        .related
        .iter()
        .find(|v| v.video_id == "Rel00000001")
        .unwrap();
    assert_eq!(rel1.views, Some(2_000_000));
    assert_eq!(rel1.published_text.as_deref(), Some("2 months ago"));

    assert!(info
        .comments_cursor
        .as_deref()
        .is_some_and(|t| t.starts_with("Eg0SC0FiQ2RFZkdoSWpL")));
    assert_eq!(info.comments_count_text.as_deref(), Some("1.2K"));
    assert_eq!(
        extract_comments_count_from_next(&json).as_deref(),
        Some("1.2K")
    );
    assert_eq!(
        extract_comments_token_from_next(&json),
        info.comments_cursor
    );
}

#[test]
fn comments_from_entity_mutations() {
    let page = parse_comments_response(&json_fixture("comments.json"), VID);
    assert_eq!(page.video_id, VID);
    assert_eq!(page.comments.len(), 2, "{:?}", page.comments);
    let pinned = &page.comments[0];
    assert_eq!(pinned.id, "UgzPinned0001");
    assert!(pinned.is_pinned && pinned.is_channel_owner);
    assert_eq!(pinned.text, "Welcome! Read the <docs> & enjoy.");
    assert_eq!(pinned.author_channel_id.as_deref(), Some(CH));
    let regular = &page.comments[1];
    assert_eq!(regular.reply_count, 4);
    assert!(regular.replies_cursor.is_some());
    assert_eq!(regular.like_count_text.as_deref(), Some("37"));
    assert!(page.next_cursor.is_some());
}

#[test]
fn channel_and_playlist_browse_pages() {
    let detail = parse_channel_page(
        &json_fixture("browse_channel_videos.json"),
        ChannelTab::Videos,
        CH,
    );
    assert_eq!(detail.channel.channel_id, CH);
    assert_eq!(detail.channel.name, "Fixture Channel");
    assert_eq!(detail.channel.handle.as_deref(), Some("@fixture"));
    assert!(detail.channel.avatar_url.is_some());
    assert!(
        detail
            .banner_url
            .as_deref()
            .is_some_and(|b| b.contains("w2560")),
        "{:?}",
        detail.banner_url
    );
    assert_eq!(detail.tab, "videos");
    let ids: Vec<&str> = detail.videos.iter().map(|v| v.video_id.as_str()).collect();
    assert_eq!(ids, vec!["Chv00000001", "Chv00000002"]);
    assert!(
        detail.videos.iter().all(|v| v.channel_id == CH),
        "fallback channel id applied"
    );
    assert!(detail.next_cursor.is_some());

    let playlist = parse_playlist_page(
        &json_fixture("browse_playlist.json"),
        "PLfixture0000000000000000000000001",
    )
    .expect("playlist parses");
    assert_eq!(playlist.playlist.title, "Fixture Playlist");
    assert_eq!(playlist.items.len(), 2);
    assert_eq!(playlist.items[0].duration_secs, Some(61));
    assert_eq!(playlist.items[1].duration_secs, Some(245));
    assert!(playlist.next_cursor.is_some());
}

#[test]
fn atom_feed_entries() {
    let entries = parse_youtube_atom_feed(&fixture("rss_channel.xml")).expect("feed parses");
    assert_eq!(entries.len(), 2, "malformed entry skipped: {entries:?}");
    let short = &entries[0];
    assert_eq!(short.video_id, "Short000001");
    assert_eq!(short.kind, TubeVideoKind::Short);
    assert_eq!(short.title, "Tiny tip \u{1F980} in 30s");
    assert_eq!(short.views, Some(4321));
    let video = &entries[1];
    assert_eq!(video.title, "Rust & WebAssembly — deep dive");
    assert_eq!(video.channel_id, CH);
    assert_eq!(video.channel_name, "Fixture Channel");
    assert_eq!(video.kind, TubeVideoKind::Video);
    assert!(video
        .published_at
        .as_deref()
        .is_some_and(|p| p.starts_with("2026-12-10T12:00:00")));
    let summary = video.to_summary();
    assert_eq!(summary.video_id, "Vid00000001");
    assert!(
        summary.thumbnail_url.starts_with("https://i.ytimg.com/"),
        "{}",
        summary.thumbnail_url
    );
}

#[test]
fn hls_rewrite_and_vtt_normalization() {
    let base = Url::parse("https://manifest.googlevideo.com/api/manifest/hls_variant/expire/1781000000/id/o-SYNTH/file/index.m3u8")
        .unwrap();
    let master = HlsMaster::parse(&fixture("hls_master.m3u8"), &base).unwrap();
    let ids: Vec<&str> = master.renditions.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["234", "232", "231"], "{}", master.text);
    assert_eq!(
        master.rendition("231").unwrap().url.as_str(),
        "https://manifest.googlevideo.com/api/manifest/hls_variant/expire/1781000000/id/o-SYNTH/file/relative/itag/231/index.m3u8",
        "relative URIs resolve against the playlist URL"
    );
    assert!(!master.text.contains("https://"), "{}", master.text);
    assert_eq!(
        master.text.matches("#EXT-X-STREAM-INF").count(),
        2,
        "orphaned STREAM-INF dropped: {}",
        master.text
    );

    let vtt = normalize_youtube_vtt(&fixture("asr_captions.vtt"));
    assert!(vtt.starts_with("WEBVTT"));
    assert!(!vtt.contains("<c>") && !vtt.contains("<00:"), "{vtt}");
    assert!(!vtt.contains("position:0%"), "{vtt}");
    assert!(
        !vtt.contains("00:00:02.000 --> 00:00:02.010"),
        "10 ms transition cue dropped: {vtt}"
    );
    assert!(vtt.contains("second line"), "{vtt}");
}

#[test]
fn local_url_resolution() {
    let cases = [
        (
            "https://youtu.be/AbCdEfGhIjK?t=90",
            "/tube/watch/AbCdEfGhIjK?t=90",
        ),
        (
            "https://www.youtube.com/watch?v=AbCdEfGhIjK&t=1m5s",
            "/tube/watch/AbCdEfGhIjK?t=65",
        ),
        (
            "https://www.youtube.com/shorts/AbCdEfGhIjK",
            "/tube/watch/AbCdEfGhIjK",
        ),
        (
            "https://m.youtube.com/channel/UCabcdefghijklmnopqrstuv",
            "/tube/channel/UCabcdefghijklmnopqrstuv",
        ),
        (
            "https://www.youtube.com/playlist?list=PLfixture0000000000000000000000001",
            "/tube/playlist/PLfixture0000000000000000000000001",
        ),
    ];
    for (input, expected) in cases {
        match resolve_url_locally(input) {
            Ok(LocalResolve::Done(r)) => assert_eq!(r.target_path, expected, "{input}"),
            other => panic!("{input}: {other:?}"),
        }
    }
    assert!(matches!(
        resolve_url_locally("https://www.youtube.com/@fixture"),
        Ok(LocalResolve::NeedsNetwork(_))
    ));
    assert!(resolve_url_locally("https://evil.example/watch?v=AbCdEfGhIjK").is_err());
    assert!(resolve_url_locally("javascript:alert(1)").is_err());
}

#[test]
fn client_registry_override_hot_load() {
    let base = ClientRegistry::builtin().expect("builtin registry");
    let downgraded = base.get("tv_downgraded").expect("tv_downgraded");
    assert!(downgraded.reextract_unstable && downgraded.needs_js);
    assert_eq!(downgraded.effective_sts(20796), 20_796_001);

    let mut patched = serde_json::to_value(base.get("ios_producer").unwrap()).unwrap();
    patched["client_version"] = "0.222.2".into();
    let override_json =
        serde_json::json!({ "schema": 1, "revision": "override-test", "clients": [patched] });
    let merged = base
        .with_override_json(&override_json.to_string())
        .expect("override applies");
    assert_eq!(merged.revision(), "override-test");
    assert_eq!(
        merged.get("ios_producer").unwrap().client_version,
        "0.222.2"
    );
    assert_eq!(
        merged.get("visionos"),
        base.get("visionos"),
        "untouched profiles survive"
    );

    let mut evil = serde_json::to_value(base.get("visionos").unwrap()).unwrap();
    evil["user_agent"] = "ua\r\nX-Injected: 1".into();
    let bad = serde_json::json!({ "schema": 1, "clients": [evil] });
    assert!(
        base.with_override_json(&bad.to_string()).is_err(),
        "header injection rejected"
    );
    let traversal =
        serde_json::json!({ "schema": 1, "player_variants": { "x": "../../etc/passwd" } });
    assert!(base.with_override_json(&traversal.to_string()).is_err());
}
