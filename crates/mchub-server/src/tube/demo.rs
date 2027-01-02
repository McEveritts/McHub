//! Deterministic `MCHUB_DEMO_MODE=true` YouTube fixtures: an original fictional catalog of
//! channels, videos (standard 1080p/4K, Shorts, live, upcoming, members-only), chapters,
//! captions, storyboards, SponsorBlock segments, comments, playlists, search, autocomplete and
//! watch bundles that stream the embedded synthetic clip via `/api/hub/tube/demo-media/{id}`.
//!
//! Content is fixed; timestamps are relative to "now" so the feed always looks fresh.

use super::cache::TubeCache;
use super::demo_live;
use super::{
    now_unix, relative_time_text, unix_to_iso, video_thumbnail_url, DEMO_MEDIA_ROUTE_PREFIX,
    IMG_KIND_DEMO_AVATAR, IMG_KIND_DEMO_BANNER, IMG_KIND_VIDEO,
};
use crate::crypto::Crypto;
use crate::error::ApiResult;
use mchub_models::{
    SponsorSegment, TubeAudioTrackOption, TubeCaptionTrack, TubeChannelDetail, TubeChannelSummary,
    TubeChapter, TubeComment, TubeCommentsResponse, TubeImportKind, TubeLiveInfo,
    TubeQualityOption, TubeRemotePlaylistDetail, TubeRemotePlaylistSummary, TubeSearchItem,
    TubeSearchResponse, TubeStoryboardSpec, TubeSuggestionsResponse, TubeVideoKind,
    TubeVideoSummary, TubeWatchResponse,
};

pub use super::signed_img_url;

pub const DEMO_MP4: &[u8] = include_bytes!("../../assets/demo-player/demo.mp4");
pub const DEMO_EN_VTT: &[u8] = include_bytes!("../../assets/demo-player/demo.en.vtt");
pub const DEMO_STORYBOARD_JPG: &[u8] =
    include_bytes!("../../assets/demo-player/demo-trickplay-320.jpg");
/// Real duration of the embedded clip every demo video plays.
pub const DEMO_MEDIA_DURATION_SECS: f64 = 45.0;
pub const DEMO_CAPTIONS_ASSET: &str = "captions.en.vtt";
pub const DEMO_STORYBOARD_ASSET: &str = "storyboard.jpg";
const DEMO_WATCH_TTL_SECS: i64 = 6 * 3_600;

struct DemoChannel {
    id: &'static str,
    name: &'static str,
    handle: &'static str,
    subscribers: &'static str,
    verified: bool,
    hue: u16,
    description: &'static str,
}

struct DemoVideo {
    id: &'static str,
    channel: usize,
    title: &'static str,
    dearrow_title: Option<&'static str>,
    duration_secs: u64,
    /// Minutes since publication (negative = scheduled in the future).
    age_minutes: i64,
    views: u64,
    kind: TubeVideoKind,
    members_only: bool,
    max_height: u16,
    tags: &'static str,
}

struct DemoPlaylist {
    id: &'static str,
    title: &'static str,
    channel: usize,
    videos: &'static [usize],
}

const CHANNELS: &[DemoChannel] = &[
    DemoChannel {
        id: "UCmcDemoAuroraLabs000001",
        name: "Aurora Labs",
        handle: "@auroralabs",
        subscribers: "1.2M subscribers",
        verified: true,
        hue: 200,
        description:
            "Hands-on science explainers, home experiments and the physics of everyday wonders.",
    },
    DemoChannel {
        id: "UCmcDemoPixelForge000002",
        name: "Pixel Forge",
        handle: "@pixelforge",
        subscribers: "348K subscribers",
        verified: true,
        hue: 280,
        description: "Indie game development devlogs, shader breakdowns and game-jam postmortems.",
    },
    DemoChannel {
        id: "UCmcDemoQuietKitchen0003",
        name: "Quiet Kitchen",
        handle: "@quietkitchen",
        subscribers: "2.7M subscribers",
        verified: true,
        hue: 30,
        description: "Slow, silent cooking videos. No talking, just good food and calm sounds.",
    },
    DemoChannel {
        id: "UCmcDemoTrailheadAtlas04",
        name: "Trailhead Atlas",
        handle: "@trailheadatlas",
        subscribers: "512K subscribers",
        verified: false,
        hue: 140,
        description: "Solo hiking, ultralight gear and long walks through wild places.",
    },
    DemoChannel {
        id: "UCmcDemoSynthGarden00005",
        name: "Synth Garden",
        handle: "@synthgarden",
        subscribers: "89K subscribers",
        verified: false,
        hue: 320,
        description: "Music production from found sounds, modular synthesis and lo-fi sketches.",
    },
    DemoChannel {
        id: "UCmcDemoByteSized0000006",
        name: "Byte Sized",
        handle: "@bytesized",
        subscribers: "640K subscribers",
        verified: true,
        hue: 100,
        description: "Programming tips in under a minute, plus the occasional deep dive.",
    },
    DemoChannel {
        id: "UCmcDemoOrbitLive0000007",
        name: "Orbit Live",
        handle: "@orbitlive",
        subscribers: "1.9M subscribers",
        verified: true,
        hue: 230,
        description: "Live launch coverage, mission premieres and a weekly roundup of space news.",
    },
];

/// Unlisted channel used to serve Demo Mode trailer URLs from `requests/demo.rs` and
/// `library/demo.rs` without polluting `CHANNELS`, `VIDEOS`, feed, or search fixtures.
const TRAILER_CHANNEL_IDX: usize = usize::MAX;
const TRAILER_CHANNEL: DemoChannel = DemoChannel {
    id: "UCmcDemoTrailers00000008",
    name: "McHub Trailers",
    handle: "@mchubtrailers",
    subscribers: "1.8M subscribers",
    verified: true,
    hue: 220,
    description: "Official theatrical trailers and previews for demo library and request titles.",
};

const TRAILER_VIDEOS: &[DemoVideo] = &[
    DemoVideo {
        id: "Way9Dexny3w",
        channel: TRAILER_CHANNEL_IDX,
        title: "Dune: Part Two — Official Trailer",
        dearrow_title: None,
        duration_secs: 185,
        age_minutes: 90 * 1_440,
        views: 24_000_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "dune part two official trailer sci-fi",
    },
    DemoVideo {
        id: "67vbA5ZJdKQ",
        channel: TRAILER_CHANNEL_IDX,
        title: "The Wild Robot — Official Trailer",
        dearrow_title: None,
        duration_secs: 168,
        age_minutes: 120 * 1_440,
        views: 15_200_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "the wild robot official trailer animation",
    },
    DemoVideo {
        id: "zSWdZVtXT7E",
        channel: TRAILER_CHANNEL_IDX,
        title: "Interstellar — Official Trailer",
        dearrow_title: None,
        duration_secs: 174,
        age_minutes: 200 * 1_440,
        views: 31_500_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "interstellar official trailer sci-fi",
    },
    DemoVideo {
        id: "JX9jasdi3ic",
        channel: TRAILER_CHANNEL_IDX,
        title: "Conclave — Official Trailer",
        dearrow_title: None,
        duration_secs: 156,
        age_minutes: 150 * 1_440,
        views: 8_400_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "conclave official trailer thriller",
    },
    DemoVideo {
        id: "tFMo3UJ4B4g",
        channel: TRAILER_CHANNEL_IDX,
        title: "Arrival — Official Trailer",
        dearrow_title: None,
        duration_secs: 161,
        age_minutes: 240 * 1_440,
        views: 18_700_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "arrival official trailer sci-fi",
    },
    DemoVideo {
        id: "gCcx85zbxz4",
        channel: TRAILER_CHANNEL_IDX,
        title: "Blade Runner 2049 — Official Trailer",
        dearrow_title: None,
        duration_secs: 172,
        age_minutes: 260 * 1_440,
        views: 22_100_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "blade runner 2049 official trailer sci-fi",
    },
    DemoVideo {
        id: "osYpGSz_0i4",
        channel: TRAILER_CHANNEL_IDX,
        title: "Mickey 17 — Official Trailer",
        dearrow_title: None,
        duration_secs: 149,
        age_minutes: 60 * 1_440,
        views: 11_300_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "mickey 17 official trailer sci-fi",
    },
    DemoVideo {
        id: "rUSdPQGNWjE",
        channel: TRAILER_CHANNEL_IDX,
        title: "The Gorge — Official Trailer",
        dearrow_title: None,
        duration_secs: 158,
        age_minutes: 75 * 1_440,
        views: 9_600_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "the gorge official trailer action",
    },
    DemoVideo {
        id: "bKGxHflevuk",
        channel: TRAILER_CHANNEL_IDX,
        title: "Sinners — Official Trailer",
        dearrow_title: None,
        duration_secs: 152,
        age_minutes: 45 * 1_440,
        views: 14_800_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "sinners official trailer drama",
    },
    DemoVideo {
        id: "mcvLKldPM08",
        channel: TRAILER_CHANNEL_IDX,
        title: "28 Years Later — Official Trailer",
        dearrow_title: None,
        duration_secs: 138,
        age_minutes: 30 * 1_440,
        views: 19_400_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "28 years later official trailer horror",
    },
    DemoVideo {
        id: "xEQP4VVuyrY",
        channel: TRAILER_CHANNEL_IDX,
        title: "Severance — Official Trailer",
        dearrow_title: None,
        duration_secs: 164,
        age_minutes: 180 * 1_440,
        views: 12_900_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "severance official trailer series",
    },
    DemoVideo {
        id: "_UXKlYvLGJY",
        channel: TRAILER_CHANNEL_IDX,
        title: "Severance — Season 2 Trailer",
        dearrow_title: None,
        duration_secs: 151,
        age_minutes: 40 * 1_440,
        views: 10_500_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "severance season 2 trailer series",
    },
    DemoVideo {
        id: "8ZYhuvIv1pA",
        channel: TRAILER_CHANNEL_IDX,
        title: "Silo — Official Trailer",
        dearrow_title: None,
        duration_secs: 147,
        age_minutes: 140 * 1_440,
        views: 7_800_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "silo official trailer series",
    },
    DemoVideo {
        id: "cKOegEuCcfw",
        channel: TRAILER_CHANNEL_IDX,
        title: "Andor — Official Trailer",
        dearrow_title: None,
        duration_secs: 162,
        age_minutes: 170 * 1_440,
        views: 16_100_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "andor official trailer series",
    },
    DemoVideo {
        id: "yAN5uspO_hk",
        channel: TRAILER_CHANNEL_IDX,
        title: "Shogun — Official Trailer",
        dearrow_title: None,
        duration_secs: 155,
        age_minutes: 130 * 1_440,
        views: 13_400_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "shogun official trailer series",
    },
    DemoVideo {
        id: "O9ZJChzPn0U",
        channel: TRAILER_CHANNEL_IDX,
        title: "Slow Horses — Official Trailer",
        dearrow_title: None,
        duration_secs: 143,
        age_minutes: 160 * 1_440,
        views: 6_200_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "slow horses official trailer series",
    },
    DemoVideo {
        id: "V-mugKDQDlg",
        channel: TRAILER_CHANNEL_IDX,
        title: "Fallout — Official Trailer",
        dearrow_title: None,
        duration_secs: 179,
        age_minutes: 110 * 1_440,
        views: 21_700_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "fallout official trailer series",
    },
];

const VIDEOS: &[DemoVideo] = &[
    DemoVideo {
        id: "mcdAurora01",
        channel: 0,
        title: "How Auroras Actually Work (Filmed in 4K)",
        dearrow_title: None,
        duration_secs: 872,
        age_minutes: 120,
        views: 184_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "aurora borealis northern lights physics science solar wind",
    },
    DemoVideo {
        id: "mcdAurora02",
        channel: 0,
        title: "I Built a Cloud Chamber and SAW Cosmic Rays?!",
        dearrow_title: Some("Building a Diffusion Cloud Chamber to See Cosmic Ray Tracks"),
        duration_secs: 1_085,
        age_minutes: 3 * 1_440,
        views: 412_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "cloud chamber cosmic rays particle physics diy experiment",
    },
    DemoVideo {
        id: "mcdAurora03",
        channel: 0,
        title: "Why the Sky Isn't Purple",
        dearrow_title: None,
        duration_secs: 48,
        age_minutes: 1_440,
        views: 2_100_000,
        kind: TubeVideoKind::Short,
        members_only: false,
        max_height: 1080,
        tags: "sky color rayleigh scattering short",
    },
    DemoVideo {
        id: "mcdPixelF01",
        channel: 1,
        title: "I Made a Game in 48 Hours (IT BROKE ME)",
        dearrow_title: Some("Game Jam Devlog: A Puzzle Platformer in 48 Hours"),
        duration_secs: 1_361,
        age_minutes: 300,
        views: 96_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1440,
        tags: "game jam devlog indie game development godot",
    },
    DemoVideo {
        id: "mcdPixelF02",
        channel: 1,
        title: "Shaders Explained with Coffee",
        dearrow_title: None,
        duration_secs: 680,
        age_minutes: 9 * 1_440,
        views: 58_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "shaders glsl graphics programming tutorial",
    },
    DemoVideo {
        id: "mcdPixelF03",
        channel: 1,
        title: "Members: Full Source Code Walkthrough",
        dearrow_title: None,
        duration_secs: 2_110,
        age_minutes: 2 * 1_440,
        views: 4_300,
        kind: TubeVideoKind::Video,
        members_only: true,
        max_height: 1080,
        tags: "source code walkthrough members",
    },
    DemoVideo {
        id: "mcdKitchn01",
        channel: 2,
        title: "Silent Cooking: Wild Mushroom Risotto",
        dearrow_title: None,
        duration_secs: 764,
        age_minutes: 1_200,
        views: 1_300_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "risotto mushroom recipe silent cooking asmr",
    },
    DemoVideo {
        id: "mcdKitchn02",
        channel: 2,
        title: "Knife Skills in 60 Seconds",
        dearrow_title: None,
        duration_secs: 59,
        age_minutes: 4 * 1_440,
        views: 870_000,
        kind: TubeVideoKind::Short,
        members_only: false,
        max_height: 1080,
        tags: "knife skills cooking tips short",
    },
    DemoVideo {
        id: "mcdKitchn03",
        channel: 2,
        title: "You've Been Making Sourdough WRONG",
        dearrow_title: Some("Sourdough From Scratch, Start to Finish (No Talking)"),
        duration_secs: 1_563,
        age_minutes: 15 * 1_440,
        views: 2_450_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "sourdough bread starter baking recipe",
    },
    DemoVideo {
        id: "mcdTrail001",
        channel: 3,
        title: "Three Days Alone in the Fjords (4K)",
        dearrow_title: None,
        duration_secs: 2_477,
        age_minutes: 1_500,
        views: 233_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 2160,
        tags: "solo hiking fjords norway camping 4k",
    },
    DemoVideo {
        id: "mcdTrail002",
        channel: 3,
        title: "My Ultralight Packing List (Under 4 kg)",
        dearrow_title: None,
        duration_secs: 1_010,
        age_minutes: 12 * 1_440,
        views: 77_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "ultralight backpacking gear packing list",
    },
    DemoVideo {
        id: "mcdSynth001",
        channel: 4,
        title: "Making a Track Entirely from Rain Sounds",
        dearrow_title: None,
        duration_secs: 1_170,
        age_minutes: 360,
        views: 41_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "music production field recording rain ambient",
    },
    DemoVideo {
        id: "mcdSynth002",
        channel: 4,
        title: "Modular Synth Basics: Oscillators",
        dearrow_title: None,
        duration_secs: 1_452,
        age_minutes: 25 * 1_440,
        views: 29_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 720,
        tags: "modular synth eurorack oscillators tutorial",
    },
    DemoVideo {
        id: "mcdSynth003",
        channel: 4,
        title: "Lo-fi Beat in 30 Seconds",
        dearrow_title: None,
        duration_secs: 30,
        age_minutes: 2 * 1_440,
        views: 156_000,
        kind: TubeVideoKind::Short,
        members_only: false,
        max_height: 1080,
        tags: "lofi beat music short",
    },
    DemoVideo {
        id: "mcdBytes001",
        channel: 5,
        title: "Rust Iterators in 45 Seconds",
        dearrow_title: None,
        duration_secs: 45,
        age_minutes: 180,
        views: 63_000,
        kind: TubeVideoKind::Short,
        members_only: false,
        max_height: 1080,
        tags: "rust iterators programming short",
    },
    DemoVideo {
        id: "mcdBytes002",
        channel: 5,
        title: "Git Rebase Without Fear",
        dearrow_title: None,
        duration_secs: 485,
        age_minutes: 6 * 1_440,
        views: 188_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "git rebase version control tutorial",
    },
    DemoVideo {
        id: "mcdBytes003",
        channel: 5,
        title: "One-Line Python Tricks",
        dearrow_title: None,
        duration_secs: 38,
        age_minutes: 8 * 1_440,
        views: 512_000,
        kind: TubeVideoKind::Short,
        members_only: false,
        max_height: 1080,
        tags: "python tricks one liner short",
    },
    DemoVideo {
        id: "mcdOrbit001",
        channel: 6,
        title: "LIVE: Heavy-Lift Rocket Launch Coverage",
        dearrow_title: None,
        duration_secs: 0,
        age_minutes: 30,
        views: 18_400,
        kind: TubeVideoKind::Live,
        members_only: false,
        max_height: 1080,
        tags: "rocket launch live stream space",
    },
    DemoVideo {
        id: "mcdOrbit002",
        channel: 6,
        title: "Premiere: Mapping the Moon's South Pole",
        dearrow_title: None,
        duration_secs: 0,
        age_minutes: -1_440,
        views: 0,
        kind: TubeVideoKind::Upcoming,
        members_only: false,
        max_height: 2160,
        tags: "moon south pole premiere mapping lunar",
    },
    DemoVideo {
        id: "mcdOrbit003",
        channel: 6,
        title: "This Week in Space #112",
        dearrow_title: None,
        duration_secs: 1_308,
        age_minutes: 7 * 1_440,
        views: 301_000,
        kind: TubeVideoKind::Video,
        members_only: false,
        max_height: 1080,
        tags: "space news weekly roundup",
    },
];

const PLAYLISTS: &[DemoPlaylist] = &[
    DemoPlaylist {
        id: "PLmcDemoAuroraBest01",
        title: "Aurora Labs: Best Experiments",
        channel: 0,
        videos: &[0, 1, 2],
    },
    DemoPlaylist {
        id: "PLmcDemoCozyCooking02",
        title: "Cozy Cooking Marathon",
        channel: 2,
        videos: &[6, 7, 8],
    },
    DemoPlaylist {
        id: "PLmcDemoDevlogs0003",
        title: "Indie Devlogs",
        channel: 1,
        videos: &[3, 4],
    },
    DemoPlaylist {
        id: "PLmcDemoChillMix0004",
        title: "Focus & Chill Mix",
        channel: 4,
        videos: &[11, 12, 13, 6],
    },
];

const SUGGESTION_EXTRAS: &[&str] = &[
    "aurora borealis explained",
    "cloud chamber diy",
    "game jam devlog",
    "silent cooking risotto",
    "sourdough starter guide",
    "ultralight backpacking gear",
    "lofi beats to study to",
    "rust iterators tutorial",
    "git rebase interactive",
    "rocket launch live",
    "moon south pole mapping",
    "modular synth for beginners",
];

const COMMENT_AUTHORS: &[&str] = &[
    "Mira Okafor",
    "devon_builds",
    "Lena Fischer",
    "quietcoder",
    "Tomás Rivera",
    "nightowl_42",
    "Priya S.",
    "Sam Holloway",
];

const COMMENT_TEXTS: &[&str] = &[
    "The explanation halfway through finally made this click for me.",
    "Watching this with my morning coffee. Perfect pacing as always.",
    "Could you do a follow-up on the parts you skipped over?",
    "The editing on this one is next level.",
    "I've rewatched this three times and still notice new details.",
    "Saving this for my weekend project, thank you!",
    "That transition at the end was so smooth.",
    "Underrated channel, glad this showed up in my feed.",
];

const DEMO_CHAPTERS: &[(&str, f64)] = &[
    ("Cold Open", 0.0),
    ("Intro", 3.0),
    ("Feature Preview", 12.0),
    ("Outro", 38.0),
];

fn channel_for(video: &DemoVideo) -> &'static DemoChannel {
    if video.channel == TRAILER_CHANNEL_IDX {
        &TRAILER_CHANNEL
    } else {
        &CHANNELS[video.channel]
    }
}

fn find_video(video_id: &str) -> Option<&'static DemoVideo> {
    VIDEOS
        .iter()
        .find(|v| v.id == video_id)
        .or_else(|| TRAILER_VIDEOS.iter().find(|v| v.id == video_id))
}

fn find_channel(channel_id: &str) -> Option<(usize, &'static DemoChannel)> {
    CHANNELS
        .iter()
        .enumerate()
        .find(|(_, c)| c.id == channel_id)
        .or_else(|| {
            (TRAILER_CHANNEL.id == channel_id).then_some((TRAILER_CHANNEL_IDX, &TRAILER_CHANNEL))
        })
}

pub fn is_demo_video(video_id: &str) -> bool {
    find_video(video_id).is_some()
}

/// Is `video_id` the demo broadcast?
pub fn is_demo_live(video_id: &str) -> bool {
    find_video(video_id).is_some_and(|v| v.kind == TubeVideoKind::Live)
}

pub fn is_demo_channel(channel_id: &str) -> bool {
    find_channel(channel_id).is_some()
}

fn stable_hash(input: &str) -> u64 {
    // FNV-1a: deterministic across runs and platforms.
    input.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |acc, b| {
        (acc ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Demo stand-in for an official artist lookup: the catalog channels are fixed, any other id
/// gets a stable made-up answer (about 70% artists, 28% others, 2% gone).
pub fn demo_channel_kind(channel_id: &str) -> TubeImportKind {
    if let Some((_, channel)) = find_channel(channel_id) {
        return if channel.name == "Synth Garden" {
            TubeImportKind::Artist
        } else {
            TubeImportKind::Other
        };
    }
    // The high half: FNV's low bits barely differ between similar ids.
    match (stable_hash(channel_id) >> 32) % 100 {
        0..70 => TubeImportKind::Artist,
        70..98 => TubeImportKind::Other,
        _ => TubeImportKind::Unavailable,
    }
}

fn format_count(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

fn format_clock(secs: f64) -> String {
    let total = secs.max(0.0) as u64;
    let (h, m, s) = (total / 3_600, (total / 60) % 60, total % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn published_text(video: &DemoVideo, published: i64, now: i64) -> String {
    match video.kind {
        TubeVideoKind::Live => "Streaming now".to_string(),
        TubeVideoKind::Upcoming => {
            let hours = ((published - now).max(0) + 3_599) / 3_600;
            if hours >= 24 {
                let days = hours / 24;
                format!(
                    "Premieres in {days} day{}",
                    if days == 1 { "" } else { "s" }
                )
            } else {
                format!(
                    "Premieres in {hours} hour{}",
                    if hours == 1 { "" } else { "s" }
                )
            }
        }
        _ => relative_time_text(published, now),
    }
}

fn channel_summary(crypto: &Crypto, channel: &DemoChannel) -> TubeChannelSummary {
    TubeChannelSummary {
        channel_id: channel.id.to_string(),
        name: channel.name.to_string(),
        handle: Some(channel.handle.to_string()),
        avatar_url: Some(signed_img_url(crypto, IMG_KIND_DEMO_AVATAR, channel.id)),
        verified: channel.verified,
        is_artist: false,
        subscriber_count_text: Some(channel.subscribers.to_string()),
        description_snippet: Some(channel.description.to_string()),
        subscribed: false,
    }
}

fn video_summary(crypto: &Crypto, video: &DemoVideo, now: i64) -> TubeVideoSummary {
    let channel = channel_for(video);
    let published = now - video.age_minutes * 60;
    let has_duration = matches!(video.kind, TubeVideoKind::Video | TubeVideoKind::Short);
    TubeVideoSummary {
        video_id: video.id.to_string(),
        title: video.title.to_string(),
        dearrow_title: None,
        channel_id: channel.id.to_string(),
        channel_name: channel.name.to_string(),
        channel_verified: channel.verified,
        channel_avatar_url: Some(signed_img_url(crypto, IMG_KIND_DEMO_AVATAR, channel.id)),
        thumbnail_url: video_thumbnail_url(crypto, video.id),
        dearrow_thumbnail_url: None,
        duration_secs: has_duration.then_some(video.duration_secs),
        published_text: Some(published_text(video, published, now)),
        published_at: unix_to_iso(published),
        views: (video.kind != TubeVideoKind::Upcoming).then_some(video.views),
        kind: video.kind,
        is_members_only: video.members_only,
        watched_secs: None,
        completed: false,
        branding_pending: false,
    }
}

fn sorted_newest(mut videos: Vec<TubeVideoSummary>) -> Vec<TubeVideoSummary> {
    videos.sort_by(|a, b| {
        b.published_at
            .cmp(&a.published_at)
            .then_with(|| a.video_id.cmp(&b.video_id))
    });
    videos
}

/// All demo channels.
pub fn demo_channels(crypto: &Crypto) -> Vec<TubeChannelSummary> {
    CHANNELS
        .iter()
        .map(|c| channel_summary(crypto, c))
        .collect()
}

/// Looks up a demo channel by `@handle` (case-insensitive).
pub fn demo_channel_by_handle(crypto: &Crypto, handle: &str) -> Option<TubeChannelSummary> {
    let wanted = format!("@{}", handle.trim().trim_start_matches('@')).to_ascii_lowercase();
    CHANNELS
        .iter()
        .find(|c| c.handle.eq_ignore_ascii_case(&wanted))
        .or_else(|| {
            TRAILER_CHANNEL
                .handle
                .eq_ignore_ascii_case(&wanted)
                .then_some(&TRAILER_CHANNEL)
        })
        .map(|c| channel_summary(crypto, c))
}

/// All demo videos, newest first (upcoming premieres sort first).
pub fn demo_videos(crypto: &Crypto) -> Vec<TubeVideoSummary> {
    let now = now_unix();
    sorted_newest(
        VIDEOS
            .iter()
            .map(|v| video_summary(crypto, v, now))
            .collect(),
    )
}

pub fn demo_video(crypto: &Crypto, video_id: &str) -> Option<TubeVideoSummary> {
    find_video(video_id).map(|v| video_summary(crypto, v, now_unix()))
}

/// Subscription feed for the given channels (all demo channels when `None`), newest first.
pub fn demo_feed(crypto: &Crypto, channel_ids: Option<&[String]>) -> Vec<TubeVideoSummary> {
    let now = now_unix();
    sorted_newest(
        VIDEOS
            .iter()
            .filter(|v| channel_ids.is_none_or(|ids| ids.iter().any(|id| id == channel_for(v).id)))
            .map(|v| video_summary(crypto, v, now))
            .collect(),
    )
}

/// Home / trending shelf: most viewed public, already-published videos.
pub fn demo_trending(crypto: &Crypto) -> Vec<TubeVideoSummary> {
    let now = now_unix();
    let mut videos: Vec<&DemoVideo> = VIDEOS
        .iter()
        .filter(|v| !v.members_only && v.kind != TubeVideoKind::Upcoming)
        .collect();
    videos.sort_by(|a, b| b.views.cmp(&a.views).then_with(|| a.id.cmp(b.id)));
    videos
        .into_iter()
        .map(|v| video_summary(crypto, v, now))
        .collect()
}

/// Channel page for `tab` (`videos` | `shorts` | `live` | `playlists`; default `videos`).
pub fn demo_channel_detail(
    crypto: &Crypto,
    channel_id: &str,
    tab: &str,
) -> Option<TubeChannelDetail> {
    let (idx, channel) = find_channel(channel_id)?;
    let now = now_unix();
    let tab = match tab.trim().to_ascii_lowercase().as_str() {
        "shorts" => "shorts",
        "live" | "streams" => "live",
        "playlists" => "playlists",
        _ => "videos",
    };
    let videos = if tab == "playlists" {
        Vec::new()
    } else {
        let source = if idx == TRAILER_CHANNEL_IDX {
            TRAILER_VIDEOS
        } else {
            VIDEOS
        };
        sorted_newest(
            source
                .iter()
                .filter(|v| v.channel == idx)
                .filter(|v| match tab {
                    "shorts" => v.kind == TubeVideoKind::Short,
                    "live" => matches!(v.kind, TubeVideoKind::Live | TubeVideoKind::Upcoming),
                    _ => v.kind == TubeVideoKind::Video,
                })
                .map(|v| video_summary(crypto, v, now))
                .collect(),
        )
    };
    let playlists = if tab == "playlists" && idx != TRAILER_CHANNEL_IDX {
        PLAYLISTS
            .iter()
            .filter(|p| p.channel == idx)
            .map(|p| playlist_summary(crypto, p))
            .collect()
    } else {
        Vec::new()
    };
    Some(TubeChannelDetail {
        channel: channel_summary(crypto, channel),
        banner_url: Some(signed_img_url(crypto, IMG_KIND_DEMO_BANNER, channel.id)),
        description: format!(
            "{}\n\nThis is a fictional McHub demo channel. All media is synthetic.",
            channel.description
        ),
        tab: tab.to_string(),
        videos,
        playlists,
        next_cursor: None,
    })
}

fn playlist_summary(crypto: &Crypto, playlist: &DemoPlaylist) -> TubeRemotePlaylistSummary {
    let channel = &CHANNELS[playlist.channel];
    TubeRemotePlaylistSummary {
        playlist_id: playlist.id.to_string(),
        title: playlist.title.to_string(),
        channel_id: Some(channel.id.to_string()),
        channel_name: Some(channel.name.to_string()),
        thumbnail_url: playlist
            .videos
            .first()
            .map(|&i| video_thumbnail_url(crypto, VIDEOS[i].id)),
        video_count: Some(playlist.videos.len() as u64),
        saved: false,
    }
}

pub fn demo_remote_playlists(crypto: &Crypto) -> Vec<TubeRemotePlaylistSummary> {
    PLAYLISTS
        .iter()
        .map(|p| playlist_summary(crypto, p))
        .collect()
}

pub fn demo_remote_playlist(
    crypto: &Crypto,
    playlist_id: &str,
) -> Option<TubeRemotePlaylistDetail> {
    let playlist = PLAYLISTS.iter().find(|p| p.id == playlist_id)?;
    let now = now_unix();
    Some(TubeRemotePlaylistDetail {
        playlist: playlist_summary(crypto, playlist),
        items: playlist
            .videos
            .iter()
            .map(|&i| video_summary(crypto, &VIDEOS[i], now))
            .collect(),
        next_cursor: None,
    })
}

fn tokens(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .map(|t| t.to_lowercase())
        .filter(|t| !t.is_empty())
        .take(8)
        .collect()
}

fn matches_all(haystack: &str, words: &[String]) -> bool {
    let hay = haystack.to_lowercase();
    words.iter().all(|w| hay.contains(w.as_str()))
}

/// Searches channels, videos and playlists. `filter`: `all` (default) | `video` | `channel` |
/// `playlist`.
pub fn demo_search(crypto: &Crypto, query: &str, filter: &str) -> TubeSearchResponse {
    let words = tokens(query);
    let filter_norm = match filter.trim().to_ascii_lowercase().as_str() {
        "video" | "videos" => "video",
        "channel" | "channels" => "channel",
        "playlist" | "playlists" => "playlist",
        _ => "all",
    };
    let mut items = Vec::new();
    if !words.is_empty() {
        let now = now_unix();
        if matches!(filter_norm, "all" | "channel") {
            for channel in CHANNELS {
                let hay = format!(
                    "{} {} {}",
                    channel.name, channel.handle, channel.description
                );
                if matches_all(&hay, &words) {
                    items.push(TubeSearchItem::Channel(channel_summary(crypto, channel)));
                }
            }
        }
        if matches!(filter_norm, "all" | "video") {
            let mut hits: Vec<&DemoVideo> = VIDEOS
                .iter()
                .filter(|v| {
                    let hay = format!("{} {} {}", v.title, channel_for(v).name, v.tags);
                    matches_all(&hay, &words)
                })
                .collect();
            hits.sort_by(|a, b| b.views.cmp(&a.views).then_with(|| a.id.cmp(b.id)));
            items.extend(
                hits.into_iter()
                    .map(|v| TubeSearchItem::Video(video_summary(crypto, v, now))),
            );
        }
        if matches!(filter_norm, "all" | "playlist") {
            for playlist in PLAYLISTS {
                let hay = format!("{} {}", playlist.title, CHANNELS[playlist.channel].name);
                if matches_all(&hay, &words) {
                    items.push(TubeSearchItem::Playlist(playlist_summary(crypto, playlist)));
                }
            }
        }
    }
    TubeSearchResponse {
        query: query.trim().to_string(),
        filter: filter_norm.to_string(),
        items,
        next_cursor: None,
        filtered_out: 0,
    }
}

/// Autocomplete: prefix matches first, then substring matches (max 10).
pub fn demo_suggestions(query: &str) -> TubeSuggestionsResponse {
    let q = query.trim().to_lowercase();
    let mut pool: Vec<String> = SUGGESTION_EXTRAS.iter().map(|s| s.to_string()).collect();
    pool.extend(VIDEOS.iter().map(|v| v.title.to_lowercase()));
    pool.extend(CHANNELS.iter().map(|c| c.name.to_lowercase()));
    let mut seen = std::collections::HashSet::new();
    pool.retain(|s| seen.insert(s.clone()));
    let suggestions: Vec<String> = if q.is_empty() {
        SUGGESTION_EXTRAS
            .iter()
            .take(8)
            .map(|s| s.to_string())
            .collect()
    } else {
        let mut prefix: Vec<String> = pool.iter().filter(|s| s.starts_with(&q)).cloned().collect();
        let contains = pool
            .iter()
            .filter(|s| !s.starts_with(&q) && s.contains(&q))
            .cloned();
        prefix.sort();
        prefix.extend(contains);
        prefix.truncate(10);
        prefix
    };
    TubeSuggestionsResponse {
        query: query.trim().to_string(),
        suggestions,
    }
}

/// SponsorBlock segments aligned to the 45-second demo clip (none for Shorts / live).
pub fn demo_sponsor_segments(video_id: &str) -> Vec<SponsorSegment> {
    let Some(video) = find_video(video_id) else {
        return Vec::new();
    };
    if video.kind != TubeVideoKind::Video {
        return Vec::new();
    }
    let seg =
        |n: u8, category: &str, action: &str, start: f64, end: f64, votes: i64| SponsorSegment {
            uuid: format!("demo-{}-{n}", video.id),
            category: category.to_string(),
            action_type: action.to_string(),
            start_secs: start,
            end_secs: end,
            video_duration: DEMO_MEDIA_DURATION_SECS,
            votes,
            locked: n == 1,
            description: None,
        };
    vec![
        seg(1, "intro", "skip", 3.0, 12.0, 14),
        seg(2, "sponsor", "skip", 14.0, 22.0, 37),
        seg(3, "poi_highlight", "poi", 24.0, 24.0, 9),
        seg(4, "selfpromo", "skip", 38.0, 44.0, 5),
    ]
}

fn demo_media_url(video_id: &str, asset: Option<&str>) -> String {
    match asset {
        Some(a) => format!("{DEMO_MEDIA_ROUTE_PREFIX}/{video_id}/{a}"),
        None => format!("{DEMO_MEDIA_ROUTE_PREFIX}/{video_id}"),
    }
}

fn qualities_for(max_height: u16) -> Vec<TubeQualityOption> {
    let cap = max_height.max(360);
    let mut out = Vec::new();
    for height in [2160u16, 1440, 1080, 720, 480, 360] {
        if height > cap {
            continue;
        }
        if height == 1080 {
            out.push(TubeQualityOption {
                height: 1080,
                fps: 60,
                codec: "av01".to_string(),
                label: "1080p60 Premium · AV1".to_string(),
                is_premium: true,
            });
        }
        out.push(TubeQualityOption {
            height,
            fps: if height >= 1080 { 60 } else { 30 },
            codec: if height > 1080 { "vp9" } else { "avc1" }.to_string(),
            label: match height {
                2160 => "2160p60 4K".to_string(),
                1440 => "1440p60 HD".to_string(),
                1080 => "1080p60 HD".to_string(),
                h => format!("{h}p"),
            },
            is_premium: false,
        });
    }
    out
}

fn related_for(crypto: &Crypto, video: &DemoVideo, now: i64) -> Vec<TubeVideoSummary> {
    let seed = stable_hash(video.id);
    if video.channel == TRAILER_CHANNEL_IDX {
        let mut trailers: Vec<&DemoVideo> =
            TRAILER_VIDEOS.iter().filter(|v| v.id != video.id).collect();
        trailers.sort_by_key(|v| stable_hash(v.id) ^ seed);
        return trailers
            .into_iter()
            .take(10)
            .map(|v| video_summary(crypto, v, now))
            .collect();
    }
    let same = VIDEOS
        .iter()
        .filter(|v| v.id != video.id && v.channel == video.channel);
    let mut others: Vec<&DemoVideo> = VIDEOS
        .iter()
        .filter(|v| v.channel != video.channel && v.kind != TubeVideoKind::Upcoming)
        .collect();
    others.sort_by_key(|v| stable_hash(v.id) ^ seed);
    same.chain(others)
        .take(10)
        .map(|v| video_summary(crypto, v, now))
        .collect()
}

/// Related list of a demo video, empty for unknown ids.
pub fn demo_related(crypto: &Crypto, video_id: &str) -> Vec<TubeVideoSummary> {
    find_video(video_id).map_or_else(Vec::new, |v| related_for(crypto, v, now_unix()))
}

/// Full demo watch bundle (media served by `/api/hub/tube/demo-media/{id}[/asset]`).
pub fn demo_watch(crypto: &Crypto, video_id: &str) -> Option<TubeWatchResponse> {
    let video = find_video(video_id)?;
    let channel = channel_for(video);
    let now = now_unix();
    let summary = video_summary(crypto, video, now);
    let upcoming = video.kind == TubeVideoKind::Upcoming;
    let live = video.kind == TubeVideoKind::Live;
    let chapters: Vec<TubeChapter> = if video.kind == TubeVideoKind::Video {
        DEMO_CHAPTERS
            .iter()
            .map(|(title, start)| TubeChapter {
                title: (*title).to_string(),
                start_secs: *start,
                thumbnail_url: None,
            })
            .collect()
    } else {
        Vec::new()
    };
    let mut description = format!(
        "{}\n\nAll footage in McHub demo mode is synthetic; every video plays the same \
         45-second clip.",
        channel.description
    );
    if !chapters.is_empty() {
        description.push_str("\n\nChapters:\n");
        for chapter in &chapters {
            description.push_str(&format!(
                "{} {}\n",
                format_clock(chapter.start_secs),
                chapter.title
            ));
        }
    }
    let published = now - video.age_minutes * 60;
    // The broadcast is a stream of its own; everything else plays the clip.
    let clip = |asset: Option<&str>| (!upcoming && !live).then(|| demo_media_url(video.id, asset));
    Some(TubeWatchResponse {
        description,
        like_count: (!upcoming).then_some(video.views / 25),
        dislike_count: (!upcoming).then_some(demo_dislike_count(video.id)),
        upload_date: unix_to_iso(published).map(|iso| iso[..10].to_string()),
        is_live: live,
        is_made_for_kids: false,
        client_used: "demo".to_string(),
        quality_note: Some(if upcoming {
            "This premiere hasn't started yet.".to_string()
        } else if live {
            "Demo mode broadcasts a synthetic 360p clip on repeat.".to_string()
        } else {
            "Demo mode streams the same 45-second synthetic 360p clip for every quality."
                .to_string()
        }),
        mpd_url: live.then(|| demo_media_url(video.id, Some(demo_live::MANIFEST))),
        hls_url: None,
        progressive_url: clip(None),
        audio_only_url: clip(None),
        expires_at: unix_to_iso(now + DEMO_WATCH_TTL_SECS).unwrap_or_default(),
        audio_tracks: if upcoming {
            Vec::new()
        } else if video.kind == TubeVideoKind::Video {
            vec![
                TubeAudioTrackOption {
                    id: "en.original".to_string(),
                    lang: "en".to_string(),
                    label: "English".to_string(),
                    is_original: true,
                    is_drc: false,
                },
                TubeAudioTrackOption {
                    id: "es.dub".to_string(),
                    lang: "es".to_string(),
                    label: "Spanish".to_string(),
                    is_original: false,
                    is_drc: false,
                },
            ]
        } else {
            vec![TubeAudioTrackOption {
                id: "en.original".to_string(),
                lang: "en".to_string(),
                label: "English".to_string(),
                is_original: true,
                is_drc: false,
            }]
        },
        qualities: if upcoming {
            Vec::new()
        } else {
            qualities_for(if live { 360 } else { video.max_height })
        },
        chapters,
        captions: if upcoming || live {
            Vec::new()
        } else {
            let url = demo_media_url(video.id, Some(DEMO_CAPTIONS_ASSET));
            vec![
                TubeCaptionTrack {
                    lang: "en".to_string(),
                    label: "English".to_string(),
                    is_auto: false,
                    vtt_url: url.clone(),
                },
                TubeCaptionTrack {
                    lang: "en".to_string(),
                    label: "English".to_string(),
                    is_auto: true,
                    vtt_url: url,
                },
            ]
        },
        storyboard: (!upcoming && !live).then(|| TubeStoryboardSpec {
            frame_width: 320,
            frame_height: 180,
            cols: 5,
            rows: 5,
            interval_secs: 2.0,
            sheet_urls: vec![demo_media_url(video.id, Some(DEMO_STORYBOARD_ASSET))],
        }),
        sponsor_segments: demo_sponsor_segments(video.id),
        ssai_suspected: false,
        resume_secs: None,
        related: related_for(crypto, video, now),
        subscribed: false,
        in_watch_later: false,
        liked: false,
        playlist_ids: Vec::new(),
        up_next_id: None,
        live: live.then(|| TubeLiveInfo {
            on_air: true,
            dvr: true,
            window_secs: demo_live::WINDOW_SECS as f64,
            segment_secs: demo_live::SEGMENT_SECS as f64,
            latency_secs: demo_live::DELAY_SECS as f64,
            started_at: unix_to_iso(demo_live::started_at(now)),
        }),
        partial: false,
        extras_pending: false,
        video: summary,
    })
}

/// Deterministic comment thread (pinned creator comment first).
pub fn demo_comments(video_id: &str) -> Option<TubeCommentsResponse> {
    let video = find_video(video_id)?;
    let channel = channel_for(video);
    let seed = stable_hash(video.id) as usize;
    let mut comments = vec![TubeComment {
        id: format!("demo-{}-pinned", video.id),
        author: channel.name.to_string(),
        author_channel_id: Some(channel.id.to_string()),
        author_avatar_url: None,
        is_channel_owner: true,
        is_pinned: true,
        is_hearted: false,
        text: "Thanks for watching! Timestamps are in the description.".to_string(),
        published_text: "2 hours ago".to_string(),
        like_count_text: Some(format_count(video.views / 200 + 12)),
        reply_count: 3,
        replies_cursor: None,
    }];
    for i in 0..7usize {
        let author = COMMENT_AUTHORS[(seed + i) % COMMENT_AUTHORS.len()];
        let text = COMMENT_TEXTS[(seed / 7 + i) % COMMENT_TEXTS.len()];
        let likes = (stable_hash(&format!("{}-{i}", video.id)) % 4_000) + 3;
        comments.push(TubeComment {
            id: format!("demo-{}-{i}", video.id),
            author: author.to_string(),
            author_channel_id: None,
            author_avatar_url: None,
            is_channel_owner: false,
            is_pinned: false,
            is_hearted: i == 1,
            text: text.to_string(),
            published_text: format!("{} days ago", i + 1),
            like_count_text: Some(format_count(likes)),
            reply_count: (likes % 5) as u64,
            replies_cursor: None,
        });
    }
    Some(TubeCommentsResponse {
        video_id: video.id.to_string(),
        total_count_text: Some(format!("{} comments", comments.len() * 37)),
        comments,
        next_cursor: None,
    })
}

/// Demo DeArrow replacement title for deliberately clickbaity fixtures.
pub fn demo_dearrow_title(video_id: &str) -> Option<&'static str> {
    find_video(video_id).and_then(|v| v.dearrow_title)
}

/// Deterministic Return-YouTube-Dislike style count.
pub fn demo_dislike_count(video_id: &str) -> u64 {
    find_video(video_id)
        .map(|v| v.views / 400 + stable_hash(v.id) % 50)
        .unwrap_or(0)
}

/// Seeds `tube_branding_cache` with demo DeArrow titles and dislike counts so the regular
/// branding pipeline works unchanged in demo mode.
pub fn seed_demo_branding(cache: &TubeCache) -> ApiResult<usize> {
    let now = now_unix();
    for video in VIDEOS {
        cache.upsert_branding(video.id, video.dearrow_title, None, now)?;
        cache.upsert_dislikes(video.id, Some(demo_dislike_count(video.id)), now)?;
    }
    Ok(VIDEOS.len())
}

/// A demo media payload served by `/api/hub/tube/demo-media/{video_id}[/asset]`.
#[derive(Clone, Copy, Debug)]
pub struct DemoMediaAsset {
    pub bytes: &'static [u8],
    pub content_type: &'static str,
}

/// Resolves a demo media request: no asset = the MP4, or `captions.en.vtt` / `storyboard.jpg`.
pub fn demo_media_asset(video_id: &str, asset: Option<&str>) -> Option<DemoMediaAsset> {
    if !is_demo_video(video_id) {
        return None;
    }
    match asset.map(str::trim).filter(|a| !a.is_empty()) {
        None => Some(DemoMediaAsset {
            bytes: DEMO_MP4,
            content_type: "video/mp4",
        }),
        Some(DEMO_CAPTIONS_ASSET) => Some(DemoMediaAsset {
            bytes: DEMO_EN_VTT,
            content_type: "text/vtt; charset=utf-8",
        }),
        Some(DEMO_STORYBOARD_ASSET) => Some(DemoMediaAsset {
            bytes: DEMO_STORYBOARD_JPG,
            content_type: "image/jpeg",
        }),
        Some(_) => None,
    }
}

fn xml_escape(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c if c.is_control() => out.push(' '),
            c => out.push(c),
        }
    }
    out
}

fn initials(name: &str) -> String {
    name.split_whitespace()
        .filter_map(|w| w.chars().next())
        .take(2)
        .collect::<String>()
        .to_uppercase()
}

/// Deterministic SVG artwork for demo images: `vi` (video thumbnail), `dav` (channel avatar),
/// `dbn` (channel banner). Served with `image/svg+xml` by the image route in demo mode.
pub fn demo_image_svg(kind: &str, id: &str) -> Option<String> {
    match kind {
        IMG_KIND_VIDEO => {
            let video = find_video(id)?;
            let channel = channel_for(video);
            let h_val = stable_hash(video.id);
            let hue = (channel.hue + (h_val % 36) as u16) % 360;
            let hue2 = (hue + 48) % 360;
            let accent = (hue + 140) % 360;
            let (w, h) = if video.kind == TubeVideoKind::Short {
                (270, 480)
            } else {
                (480, 270)
            };
            let title: String = video.title.chars().take(48).collect();
            let pattern = h_val % 4;
            let motif = match pattern {
                0 => format!(
                    "<circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"hsl({accent},75%,65%)\" fill-opacity=\"0.18\"/>\
                     <circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"none\" stroke=\"rgba(255,255,255,0.22)\" stroke-width=\"2\"/>\
                     <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"12\" fill=\"rgba(255,255,255,0.08)\"/>",
                    w * 7 / 10, h * 4 / 10, h * 3 / 8,
                    w * 7 / 10, h * 4 / 10, h * 5 / 16,
                    w / 12, h / 5, w / 3, h / 2,
                ),
                1 => format!(
                    "<path d=\"M0 {} Q {} {} {} {} L {} {} L 0 {} Z\" fill=\"rgba(255,255,255,0.09)\"/>\
                     <circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"hsl({accent},80%,68%)\" fill-opacity=\"0.22\"/>\
                     <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"6\" rx=\"3\" fill=\"rgba(255,255,255,0.24)\"/>",
                    h * 2 / 3, w / 2, h / 4, w, h * 3 / 5, w, h, h,
                    w / 4, h * 2 / 5, h / 5,
                    w / 10, h / 5, w / 4,
                ),
                2 => format!(
                    "<polygon points=\"{},{} {},{} {},{}\" fill=\"rgba(255,255,255,0.10)\"/>\
                     <circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"none\" stroke=\"hsl({accent},80%,70%)\" stroke-opacity=\"0.35\" stroke-width=\"16\"/>",
                    w / 6, h, w * 5 / 8, h / 6, w, h,
                    w * 3 / 4, h * 2 / 5, h / 4,
                ),
                _ => format!(
                    "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"16\" fill=\"rgba(255,255,255,0.09)\"/>\
                     <rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"16\" fill=\"hsl({accent},70%,60%)\" fill-opacity=\"0.16\"/>\
                     <circle cx=\"{}\" cy=\"{}\" r=\"{}\" fill=\"rgba(255,255,255,0.16)\"/>",
                    w / 10, h / 6, w * 2 / 5, h * 2 / 3,
                    w * 9 / 20, h / 4, w * 9 / 20, h / 2,
                    w * 7 / 10, h / 2, h / 6,
                ),
            };
            Some(format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{w}\" height=\"{h}\" viewBox=\"0 0 {w} {h}\">\
                 <title>{} — {}</title>\
                 <defs><linearGradient id=\"g\" x1=\"0\" y1=\"0\" x2=\"1\" y2=\"1\">\
                 <stop offset=\"0\" stop-color=\"hsl({hue},58%,36%)\"/>\
                 <stop offset=\"1\" stop-color=\"hsl({hue2},52%,15%)\"/></linearGradient></defs>\
                 <rect width=\"{w}\" height=\"{h}\" fill=\"url(#g)\"/>{motif}</svg>",
                xml_escape(&title),
                xml_escape(channel.name),
            ))
        }
        IMG_KIND_DEMO_AVATAR => {
            let (_, channel) = find_channel(id)?;
            Some(format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"176\" height=\"176\" viewBox=\"0 0 176 176\">\
                 <circle cx=\"88\" cy=\"88\" r=\"88\" fill=\"hsl({},56%,40%)\"/>\
                 <text x=\"88\" y=\"114\" text-anchor=\"middle\" font-family=\"system-ui,sans-serif\" \
                 font-size=\"76\" font-weight=\"600\" fill=\"#fff\">{}</text></svg>",
                channel.hue,
                xml_escape(&initials(channel.name)),
            ))
        }
        IMG_KIND_DEMO_BANNER => {
            let (_, channel) = find_channel(id)?;
            let hue = channel.hue;
            let hue2 = (hue + 44) % 360;
            let accent = (hue + 150) % 360;
            Some(format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"1280\" height=\"212\" viewBox=\"0 0 1280 212\">\
                 <title>{}</title>\
                 <defs><linearGradient id=\"b\" x1=\"0\" y1=\"0\" x2=\"1\" y2=\"0\">\
                 <stop offset=\"0\" stop-color=\"hsl({hue},50%,24%)\"/>\
                 <stop offset=\"1\" stop-color=\"hsl({hue2},56%,38%)\"/></linearGradient></defs>\
                 <rect width=\"1280\" height=\"212\" fill=\"url(#b)\"/>\
                 <circle cx=\"220\" cy=\"106\" r=\"160\" fill=\"rgba(255,255,255,0.06)\"/>\
                 <circle cx=\"980\" cy=\"90\" r=\"210\" fill=\"hsl({accent},70%,62%)\" fill-opacity=\"0.12\"/>\
                 <path d=\"M0 170 Q 340 90 680 155 T 1280 120 L 1280 212 L 0 212 Z\" fill=\"rgba(255,255,255,0.07)\"/></svg>",
                xml_escape(channel.name),
            ))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn crypto() -> Crypto {
        crate::tube::test_crypto()
    }

    #[test]
    fn demo_channel_kinds_are_stable_and_mostly_artists() {
        for c in CHANNELS {
            let expected = if c.name == "Synth Garden" {
                TubeImportKind::Artist
            } else {
                TubeImportKind::Other
            };
            assert_eq!(demo_channel_kind(c.id), expected, "{}", c.name);
        }
        let mut counts = std::collections::HashMap::new();
        for n in 0..10_000 {
            let id = format!("UC{n:022}");
            assert_eq!(demo_channel_kind(&id), demo_channel_kind(&id));
            *counts.entry(demo_channel_kind(&id)).or_insert(0) += 1;
        }
        assert!((6_700..7_300).contains(&counts[&TubeImportKind::Artist]));
        assert!((2_500..3_100).contains(&counts[&TubeImportKind::Other]));
        assert!((100..300).contains(&counts[&TubeImportKind::Unavailable]));
    }

    #[test]
    fn catalog_ids_are_valid_unique_and_cover_all_kinds() {
        assert!(CHANNELS.len() >= 6);
        assert!(VIDEOS.len() >= 15);
        let mut ids = HashSet::new();
        for c in CHANNELS {
            assert!(mchub_models::is_valid_yt_channel_id(c.id), "{}", c.id);
            assert!(mchub_models::is_valid_yt_handle(c.handle), "{}", c.handle);
            assert!(ids.insert(c.id));
        }
        for v in VIDEOS {
            assert!(mchub_models::is_valid_yt_video_id(v.id), "{}", v.id);
            assert!(v.channel < CHANNELS.len());
            assert!(ids.insert(v.id));
        }
        for p in PLAYLISTS {
            assert!(mchub_models::is_valid_yt_playlist_id(p.id), "{}", p.id);
            assert!(p.videos.iter().all(|&i| i < VIDEOS.len()));
        }
        let kinds: HashSet<_> = VIDEOS.iter().map(|v| v.kind).collect();
        for kind in [
            TubeVideoKind::Video,
            TubeVideoKind::Short,
            TubeVideoKind::Live,
            TubeVideoKind::Upcoming,
        ] {
            assert!(kinds.contains(&kind));
        }
        assert!(VIDEOS.iter().any(|v| v.members_only));
        assert!(VIDEOS.iter().any(|v| v.max_height >= 2160));
        assert!(VIDEOS.iter().any(|v| v.max_height == 1080));
    }

    #[test]
    fn feed_trending_and_channel_pages() {
        let c = crypto();
        let all = demo_videos(&c);
        assert_eq!(all.len(), VIDEOS.len());
        assert_eq!(
            all[0].kind,
            TubeVideoKind::Upcoming,
            "future premiere sorts first"
        );
        assert!(all
            .iter()
            .all(|v| v.thumbnail_url.starts_with("/api/hub/tube/img/vi/")));
        let feed = demo_feed(&c, Some(&["UCmcDemoQuietKitchen0003".to_string()]));
        assert_eq!(feed.len(), 3);
        assert_eq!(feed[0].video_id, "mcdKitchn01");
        let trending = demo_trending(&c);
        assert_eq!(trending[0].video_id, "mcdKitchn03");
        assert!(trending.iter().all(|v| !v.is_members_only));

        let shorts = demo_channel_detail(&c, "UCmcDemoAuroraLabs000001", "shorts").unwrap();
        assert_eq!(shorts.videos.len(), 1);
        let live = demo_channel_detail(&c, "UCmcDemoOrbitLive0000007", "live").unwrap();
        assert_eq!(live.videos.len(), 2);
        let lists = demo_channel_detail(&c, "UCmcDemoAuroraLabs000001", "playlists").unwrap();
        assert_eq!(lists.playlists.len(), 1);
        assert!(demo_channel_detail(&c, "UCnope", "videos").is_none());
        assert!(demo_channel_by_handle(&c, "PixelForge").is_some());
        assert_eq!(demo_channels(&c).len(), CHANNELS.len());
        let upcoming = demo_video(&c, "mcdOrbit002").unwrap();
        assert_eq!(
            upcoming.published_text.as_deref(),
            Some("Premieres in 1 day")
        );
        assert!(upcoming.views.is_none());
    }

    #[test]
    fn watch_bundle_is_complete() {
        let c = crypto();
        let watch = demo_watch(&c, "mcdAurora01").unwrap();
        assert_eq!(
            watch.progressive_url.as_deref(),
            Some("/api/hub/tube/demo-media/mcdAurora01")
        );
        assert_eq!(watch.chapters.len(), 4);
        assert_eq!(watch.captions.len(), 2);
        assert!(watch.captions[0].vtt_url.ends_with("/captions.en.vtt"));
        assert_eq!(watch.qualities[0].height, 2160);
        assert!(watch
            .qualities
            .iter()
            .any(|q| q.height == 1080 && q.is_premium));
        assert!(watch
            .qualities
            .iter()
            .any(|q| q.height == 1080 && !q.is_premium));
        assert!(watch.storyboard.is_some());
        let cats: HashSet<_> = watch
            .sponsor_segments
            .iter()
            .map(|s| s.category.as_str())
            .collect();
        for cat in ["sponsor", "intro", "selfpromo", "poi_highlight"] {
            assert!(cats.contains(cat));
        }
        assert!(watch
            .sponsor_segments
            .iter()
            .all(|s| s.end_secs <= DEMO_MEDIA_DURATION_SECS));
        assert!(!watch.related.is_empty());
        assert!(watch.related.iter().all(|r| r.video_id != "mcdAurora01"));
        assert!(watch.description.contains("0:12 Feature Preview"));
        assert!(watch.dislike_count.is_some());

        let short = demo_watch(&c, "mcdBytes001").unwrap();
        assert!(short.chapters.is_empty() && short.sponsor_segments.is_empty());
        let premiere = demo_watch(&c, "mcdOrbit002").unwrap();
        assert!(premiere.progressive_url.is_none());
        assert!(premiere.qualities.is_empty());
        let live = demo_watch(&c, "mcdOrbit001").unwrap();
        assert!(live.is_live);
        assert!(live.live.is_some_and(|l| l.on_air && l.dvr));
        assert_eq!(
            live.mpd_url.as_deref(),
            Some("/api/hub/tube/demo-media/mcdOrbit001/live.mpd")
        );
        assert!(live.progressive_url.is_none() && live.captions.is_empty());
        assert!(demo_watch(&c, "dQw4w9WgXcQ").is_none());
    }

    #[test]
    fn search_suggestions_comments_playlists_and_media() {
        let c = crypto();
        let res = demo_search(&c, "Sourdough", "");
        assert_eq!(res.filter, "all");
        assert!(
            matches!(res.items[0], TubeSearchItem::Video(ref v) if v.video_id == "mcdKitchn03")
        );
        let channels = demo_search(&c, "kitchen", "channels");
        assert!(channels
            .items
            .iter()
            .all(|i| matches!(i, TubeSearchItem::Channel(_))));
        assert_eq!(channels.items.len(), 1);
        assert!(demo_search(&c, "", "all").items.is_empty());
        let lists = demo_search(&c, "mix", "playlist");
        assert_eq!(lists.items.len(), 1);

        let sugg = demo_suggestions("ru");
        assert!(sugg
            .suggestions
            .iter()
            .any(|s| s == "rust iterators tutorial"));
        assert!(sugg.suggestions.len() <= 10);
        assert_eq!(demo_suggestions("").suggestions.len(), 8);

        let comments = demo_comments("mcdAurora01").unwrap();
        assert_eq!(comments.comments.len(), 8);
        assert!(comments.comments[0].is_pinned && comments.comments[0].is_channel_owner);
        assert_eq!(demo_comments("mcdAurora01"), Some(comments));

        assert_eq!(demo_remote_playlists(&c).len(), PLAYLISTS.len());
        let detail = demo_remote_playlist(&c, "PLmcDemoChillMix0004").unwrap();
        assert_eq!(detail.items.len(), 4);
        assert!(demo_remote_playlist(&c, "PLnope000000").is_none());

        assert_eq!(
            demo_media_asset("mcdAurora01", None).unwrap().content_type,
            "video/mp4"
        );
        assert!(demo_media_asset("mcdAurora01", Some("captions.en.vtt"))
            .unwrap()
            .bytes
            .starts_with(b"WEBVTT"));
        assert!(demo_media_asset("mcdAurora01", Some("storyboard.jpg")).is_some());
        assert!(demo_media_asset("mcdAurora01", Some("../secret")).is_none());
        assert!(demo_media_asset("dQw4w9WgXcQ", None).is_none());
    }

    #[test]
    fn images_branding_and_signing() {
        let c = crypto();
        let svg = demo_image_svg(IMG_KIND_VIDEO, "mcdTrail002").unwrap();
        assert!(svg.starts_with("<svg") && svg.ends_with("</svg>"));
        assert!(svg.contains("Ultralight Packing List"));
        assert!(demo_image_svg(IMG_KIND_VIDEO, "mcdKitchn03")
            .unwrap()
            .contains("You&#39;ve Been"));
        assert!(
            demo_image_svg(IMG_KIND_DEMO_AVATAR, "UCmcDemoQuietKitchen0003")
                .unwrap()
                .contains(">QK<")
        );
        assert!(demo_image_svg(IMG_KIND_DEMO_BANNER, "UCmcDemoQuietKitchen0003").is_some());
        assert!(demo_image_svg("other", "x").is_none());

        let url = signed_img_url(&c, IMG_KIND_DEMO_AVATAR, "UCmcDemoQuietKitchen0003");
        assert!(url.starts_with("/api/hub/tube/img/dav/UCmcDemoQuietKitchen0003?sig="));

        let dir = tempfile::tempdir().unwrap();
        let cache = TubeCache::open(dir.path()).unwrap();
        assert_eq!(seed_demo_branding(&cache).unwrap(), VIDEOS.len());
        let row = cache.get_branding("mcdPixelF01").unwrap().unwrap();
        assert_eq!(
            row.dearrow_title.as_deref(),
            demo_dearrow_title("mcdPixelF01")
        );
        assert_eq!(row.dislike_count, Some(demo_dislike_count("mcdPixelF01")));
    }

    #[test]
    fn unlisted_demo_trailers_play_without_polluting_catalog() {
        let c = crypto();
        assert!(mchub_models::is_valid_yt_channel_id(TRAILER_CHANNEL.id));
        assert!(mchub_models::is_valid_yt_handle(TRAILER_CHANNEL.handle));
        assert_eq!(demo_videos(&c).len(), VIDEOS.len());
        assert_eq!(demo_channels(&c).len(), CHANNELS.len());
        assert!(demo_watch(&c, "dQw4w9WgXcQ").is_none());

        assert!(demo_channel_by_handle(&c, TRAILER_CHANNEL.handle).is_some());
        let ch = demo_channel_detail(&c, TRAILER_CHANNEL.id, "videos").unwrap();
        assert_eq!(ch.videos.len(), TRAILER_VIDEOS.len());
        assert!(demo_channel_detail(&c, TRAILER_CHANNEL.id, "playlists")
            .unwrap()
            .playlists
            .is_empty());
        assert!(demo_image_svg(IMG_KIND_DEMO_AVATAR, TRAILER_CHANNEL.id).is_some());
        assert!(demo_image_svg(IMG_KIND_DEMO_BANNER, TRAILER_CHANNEL.id).is_some());

        for trailer in TRAILER_VIDEOS {
            assert!(
                mchub_models::is_valid_yt_video_id(trailer.id),
                "invalid trailer video id: {}",
                trailer.id
            );
            let watch = demo_watch(&c, trailer.id)
                .unwrap_or_else(|| panic!("missing demo watch for {}", trailer.id));
            assert_eq!(watch.video.channel_id, TRAILER_CHANNEL.id);
            assert!(watch.progressive_url.is_some());
            assert!(!watch.related.is_empty());
            assert!(watch
                .related
                .iter()
                .all(|v| v.channel_id == TRAILER_CHANNEL.id && v.video_id != trailer.id));
            assert!(demo_media_asset(trailer.id, None).is_some());
            assert!(demo_image_svg(IMG_KIND_VIDEO, trailer.id).is_some());
        }
    }
}
