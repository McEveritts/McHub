//! Deterministic `MCHUB_DEMO_MODE=true` Music catalog, synthesized AAC `.m4a` loops,
//! square SVG artwork (`demo_art`), and SQLite v18 demo seeder.
//!
//! Fictional names only; zero live YouTube calls.

use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use crate::music::demo_art;
use crate::music::library::MusicLibraryQuery;
use crate::music::store::{self, TrackMintInput};
use crate::music::MusicAuthUser;
use crate::state::AppState;
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use chrono::{Datelike, Duration as ChronoDuration, SecondsFormat, Utc};
use mchub_models::{
    cmp_album_track_order, cmp_music_sort_keys, music_label_bucket, music_sort_key, MusicAlbumKind,
    MusicAlbumPage, MusicAlbumRef, MusicAlbumSummary, MusicArt, MusicArtistPage, MusicArtistRef,
    MusicArtistSummary, MusicChartCountry, MusicChartsPage, MusicComposerSummary,
    MusicCreditSection, MusicCredits, MusicForYouPage, MusicFriendActivity, MusicGenreSummary,
    MusicItem, MusicLibraryExportPayload, MusicLibraryPage, MusicLibrarySearchResponse,
    MusicLyricLine, MusicLyrics, MusicMix, MusicOnboardingArtist, MusicOnboardingArtistsResponse,
    MusicPin, MusicPinKind, MusicPlayHistoryEntry, MusicPlayHistoryPage, MusicPlayback,
    MusicPlaylistFolder, MusicPlaylistItem, MusicPlaylistKind, MusicPlaylistMember,
    MusicPlaylistPage, MusicPlaylistSource, MusicPlaylistSummary, MusicPrefs, MusicPrefsEnvelope,
    MusicQueueEntry, MusicQueueState, MusicRadioPage, MusicRepeatMode, MusicReplay,
    MusicReplayEntry, MusicReplayMilestone, MusicResolveResponse, MusicSearchResponse,
    MusicSectionToken, MusicShelf, MusicShelfPage, MusicShelfStyle, MusicSmartField, MusicSmartOp,
    MusicSmartRule, MusicSmartRules, MusicSort, MusicStation, MusicSuggestions, MusicTrack,
    MusicTrackState, SortDir, UserSummary,
};
use rusqlite::{params, OptionalExtension};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, OnceLock};

// Six synthesized AAC-LC .m4a loops (26-34s, distinct keys and loudness levels).
const LOOP_01_M4A: &[u8] = include_bytes!("../../assets/demo-music/loop_01.m4a");
const LOOP_02_M4A: &[u8] = include_bytes!("../../assets/demo-music/loop_02.m4a");
const LOOP_03_M4A: &[u8] = include_bytes!("../../assets/demo-music/loop_03.m4a");
const LOOP_04_M4A: &[u8] = include_bytes!("../../assets/demo-music/loop_04.m4a");
const LOOP_05_M4A: &[u8] = include_bytes!("../../assets/demo-music/loop_05.m4a");
const LOOP_06_M4A: &[u8] = include_bytes!("../../assets/demo-music/loop_06.m4a");

struct DemoAudioClip {
    id: &'static str,
    bytes: &'static [u8],
    duration_ms: u64,
    loudness_centi_db: i32,
}

const DEMO_CLIPS: &[DemoAudioClip] = &[
    DemoAudioClip {
        id: "loop_01",
        bytes: LOOP_01_M4A,
        duration_ms: 28_000,
        loudness_centi_db: -1200,
    },
    DemoAudioClip {
        id: "loop_02",
        bytes: LOOP_02_M4A,
        duration_ms: 30_000,
        loudness_centi_db: -1600,
    },
    DemoAudioClip {
        id: "loop_03",
        bytes: LOOP_03_M4A,
        duration_ms: 26_000,
        loudness_centi_db: -2100,
    },
    DemoAudioClip {
        id: "loop_04",
        bytes: LOOP_04_M4A,
        duration_ms: 32_000,
        loudness_centi_db: -1400,
    },
    DemoAudioClip {
        id: "loop_05",
        bytes: LOOP_05_M4A,
        duration_ms: 27_000,
        loudness_centi_db: -1800,
    },
    DemoAudioClip {
        id: "loop_06",
        bytes: LOOP_06_M4A,
        duration_ms: 34_000,
        loudness_centi_db: -1500,
    },
];

/// Demo audio and square SVG artwork endpoints merged into `/api/hub/music`.
pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/demo-audio/{id}", get(demo_audio_handler))
        .route("/demo-art/{kind}/{id}", get(demo_art_handler))
}

struct DemoArtistSpec {
    id: &'static str,
    name: &'static str,
    genre: &'static str,
    listeners: &'static str,
    bio: &'static str,
}

const ARTISTS: &[DemoArtistSpec] = &[
    DemoArtistSpec {
        id: "art_midnight_signal",
        name: "The Midnight Signal",
        genre: "Synthwave",
        listeners: "1.4M monthly listeners",
        bio: "Analog synth duo recording late-night radio transmissions from coastal towers.",
    },
    DemoArtistSpec {
        id: "art_quiet_harbor",
        name: "A Quiet Harbor",
        genre: "Ambient",
        listeners: "620K monthly listeners",
        bio: "Field recordings, felt piano and slow tidal guitars written on rainbound ferries.",
    },
    DemoArtistSpec {
        id: "art_elan_noir",
        name: "Élan Noir",
        genre: "Neo-Soul",
        listeners: "2.1M monthly listeners",
        bio: "Velvet Rhodes keys, crisp live drums and nocturnal jazz-inflected vocal harmonies.",
    },
    DemoArtistSpec {
        id: "art_404_orchestra",
        name: "404 Orchestra",
        genre: "Electronic",
        listeners: "410K monthly listeners",
        bio: "Chamber strings wired through modular tape loops and glitch percussion.",
    },
    DemoArtistSpec {
        id: "UCmcDemoSynthGarden00005",
        name: "Synth Garden",
        genre: "Lo-Fi",
        listeners: "890K monthly listeners",
        bio: "Found-sound percussion, warm tape saturation and modular synth sketches.",
    },
    DemoArtistSpec {
        id: "art_analog_dream",
        name: "An Analog Dream",
        genre: "Dream Pop",
        listeners: "530K monthly listeners",
        bio: "Shimmering chorus guitars and cassette-warped melodies from the Pacific Northwest.",
    },
    DemoArtistSpec {
        id: "art_kira_sato",
        name: "Kira Sato",
        genre: "Indie Pop",
        listeners: "1.8M monthly listeners",
        bio: "Neon-lit city pop arrangements pairing slap bass with soaring brass hooks.",
    },
    DemoArtistSpec {
        id: "art_solaris_trio",
        name: "Solaris Trio",
        genre: "Jazz",
        listeners: "340K monthly listeners",
        bio: "Acoustic upright bass, brushed drums and electric vibraphone recorded live to tape.",
    },
    DemoArtistSpec {
        id: "art_velvet_static",
        name: "Velvet Static",
        genre: "Indie Rock",
        listeners: "970K monthly listeners",
        bio: "Driving post-punk rhythms and hazy fuzz riffs built for late highway drives.",
    },
    DemoArtistSpec {
        id: "art_cinder_line",
        name: "Cinder Line",
        genre: "Hip-Hop",
        listeners: "3.2M monthly listeners",
        bio: "Dusty MPC breaks, brass samples and razor-sharp storytelling from the Midwest.",
    },
    DemoArtistSpec {
        id: "art_nordic_glass",
        name: "Nordic Glass",
        genre: "Classical",
        listeners: "460K monthly listeners",
        bio: "Minimalist cello and grand piano studies shaped by winter light and glass acoustics.",
    },
    DemoArtistSpec {
        id: "art_harbor_choir",
        name: "Harbor Choir",
        genre: "Folk",
        listeners: "290K monthly listeners",
        bio: "Close-mic acoustic harmonies and fingerpicked cedar guitars.",
    },
    DemoArtistSpec {
        id: "art_bronze_horizon",
        name: "Bronze Horizon",
        genre: "Funk",
        listeners: "780K monthly listeners",
        bio: "Clavinet grooves, horn stabs and roller-rink basslines.",
    },
    DemoArtistSpec {
        id: "art_various",
        name: "Various Artists",
        genre: "Compilation",
        listeners: "Editorial compilation",
        bio: "Curated multi-artist collections across genres and late-night sessions.",
    },
];

struct DemoAlbumSpec {
    id: &'static str,
    title: &'static str,
    artist_idx: usize,
    kind: MusicAlbumKind,
    year: u16,
    genre: &'static str,
    explicit: bool,
    multi_disc: bool,
    missing_art: bool,
    track_count: usize,
    description: &'static str,
}

const ALBUMS: &[DemoAlbumSpec] = &[
    DemoAlbumSpec {
        id: "alb_01",
        title: "Frequency Atlas (Deluxe Edition)",
        artist_idx: 0,
        kind: MusicAlbumKind::Album,
        year: 2026,
        genre: "Synthwave",
        explicit: false,
        multi_disc: true,
        missing_art: false,
        track_count: 12,
        description:
            "Two-disc nocturnal synthwave odyssey spanning coastal relays and orbital echoes.",
    },
    DemoAlbumSpec {
        id: "alb_02",
        title: "Late Night Broadcasts, Vol. 1",
        artist_idx: 13,
        kind: MusicAlbumKind::Compilation,
        year: 2025,
        genre: "Electronic",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 8,
        description:
            "Household favorite compilation showcasing synth, soul and midnight instrumentals.",
    },
    DemoAlbumSpec {
        id: "alb_03",
        title: "Tidewater Sketches",
        artist_idx: 1,
        kind: MusicAlbumKind::Album,
        year: 2025,
        genre: "Ambient",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 10,
        description: "Ten calm ambient vignettes recorded beside fogbound docks at dawn.",
    },
    DemoAlbumSpec {
        id: "alb_04",
        title: "Blue Hour Static",
        artist_idx: 0,
        kind: MusicAlbumKind::Single,
        year: 2026,
        genre: "Synthwave",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 2,
        description: "Lead single ahead of the autumn rooftop tour.",
    },
    DemoAlbumSpec {
        id: "alb_05",
        title: "Tape Loops for Rainy Windows",
        artist_idx: 4,
        kind: MusicAlbumKind::Ep,
        year: 2026,
        genre: "Lo-Fi",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 5,
        description: "Five modular sketches built from kettle steam, raindrops and Juno chords.",
    },
    DemoAlbumSpec {
        id: "alb_06",
        title: "Iron & Ember",
        artist_idx: 9,
        kind: MusicAlbumKind::Album,
        year: 2025,
        genre: "Hip-Hop",
        explicit: true,
        multi_disc: false,
        missing_art: false,
        track_count: 9,
        description: "Unflinching boom-bap lyricism over live horns and dusty vinyl breaks.",
    },
    DemoAlbumSpec {
        id: "alb_07",
        title: "Velvet Meridian",
        artist_idx: 2,
        kind: MusicAlbumKind::Album,
        year: 2026,
        genre: "Neo-Soul",
        explicit: true,
        multi_disc: false,
        missing_art: false,
        track_count: 8,
        description: "Warm analog soul steeped in Paris-to-Montreal midnight club grooves.",
    },
    DemoAlbumSpec {
        id: "alb_08",
        title: "Packet Loss Symphony",
        artist_idx: 3,
        kind: MusicAlbumKind::Album,
        year: 2024,
        genre: "Electronic",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 8,
        description: "String quartet arrangements fractured through digital delay banks.",
    },
    DemoAlbumSpec {
        id: "alb_09",
        title: "Neon Overpass",
        artist_idx: 8,
        kind: MusicAlbumKind::Album,
        year: 2025,
        genre: "Indie Rock",
        explicit: true,
        multi_disc: false,
        missing_art: false,
        track_count: 8,
        description: "High-voltage guitar hooks and nocturnal chorus pedals.",
    },
    DemoAlbumSpec {
        id: "alb_10",
        title: "Shibuya Afterglow",
        artist_idx: 6,
        kind: MusicAlbumKind::Album,
        year: 2026,
        genre: "Indie Pop",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 8,
        description: "Glossy modern city pop built for midnight train windows.",
    },
    DemoAlbumSpec {
        id: "alb_11",
        title: "Sunlit Brass",
        artist_idx: 7,
        kind: MusicAlbumKind::Album,
        year: 2024,
        genre: "Jazz",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 7,
        description: "Recorded in one afternoon take with ribbon microphones.",
    },
    DemoAlbumSpec {
        id: "alb_12",
        title: "Cassette Drift",
        artist_idx: 5,
        kind: MusicAlbumKind::Ep,
        year: 2025,
        genre: "Dream Pop",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 5,
        description: "Reverb-soaked dream pop cut straight to four-track cassette.",
    },
    DemoAlbumSpec {
        id: "alb_13",
        title: "Winter Prism",
        artist_idx: 10,
        kind: MusicAlbumKind::Album,
        year: 2023,
        genre: "Classical",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 7,
        description: "Sparse piano and cello miniatures composed above the Arctic Circle.",
    },
    DemoAlbumSpec {
        id: "alb_14",
        title: "Lanterns on the Pier",
        artist_idx: 11,
        kind: MusicAlbumKind::Album,
        year: 2022,
        genre: "Folk",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 7,
        description: "Acoustic harmonies gathered around a single condenser microphone.",
    },
    DemoAlbumSpec {
        id: "alb_15",
        title: "Starlight Roller",
        artist_idx: 12,
        kind: MusicAlbumKind::Single,
        year: 2026,
        genre: "Funk",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 2,
        description: "Double-A-side disco funk 12-inch single.",
    },
    DemoAlbumSpec {
        id: "alb_16",
        title: "Modular Greenhouse",
        artist_idx: 4,
        kind: MusicAlbumKind::Album,
        year: 2024,
        genre: "Lo-Fi",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 8,
        description: "Full-length companion to Synth Garden's studio video sessions.",
    },
    DemoAlbumSpec {
        id: "alb_17",
        title: "Ghost Frequency",
        artist_idx: 0,
        kind: MusicAlbumKind::Album,
        year: 2023,
        genre: "Synthwave",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 6,
        description: "Early analog archive remastered from original DAT tapes.",
    },
    DemoAlbumSpec {
        id: "alb_18",
        title: "Nocturne in Violet",
        artist_idx: 2,
        kind: MusicAlbumKind::Ep,
        year: 2024,
        genre: "Neo-Soul",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 4,
        description: "Four stripped-down late-night acoustic soul arrangements.",
    },
    DemoAlbumSpec {
        id: "alb_19",
        title: "Subzero Sketches",
        artist_idx: 10,
        kind: MusicAlbumKind::Ep,
        year: 2026,
        genre: "Classical",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 4,
        description: "Four frozen solo cello études.",
    },
    DemoAlbumSpec {
        id: "alb_20",
        title: "Golden Groove Machine",
        artist_idx: 12,
        kind: MusicAlbumKind::Album,
        year: 2024,
        genre: "Funk",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 7,
        description: "Wall-to-wall brass, talkbox hooks and tight pocket drums.",
    },
    DemoAlbumSpec {
        id: "alb_21",
        title: "Unlabeled White-Label Pressing",
        artist_idx: 3,
        kind: MusicAlbumKind::Ep,
        year: 2021,
        genre: "Electronic",
        explicit: false,
        multi_disc: false,
        missing_art: true,
        track_count: 4,
        description: "Rare bootleg pressing distributed without cover artwork.",
    },
    DemoAlbumSpec {
        id: "alb_22",
        title: "Midnight Train to Osaka",
        artist_idx: 6,
        kind: MusicAlbumKind::Single,
        year: 2025,
        genre: "Indie Pop",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 2,
        description: "Breezy synth-brass single with instrumental B-side.",
    },
    DemoAlbumSpec {
        id: "alb_23",
        title: "Harbor Fog & Cedar",
        artist_idx: 1,
        kind: MusicAlbumKind::Album,
        year: 2022,
        genre: "Ambient",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 6,
        description: "Acoustic coastal soundscapes with wooden chimes and swells.",
    },
    DemoAlbumSpec {
        id: "alb_24",
        title: "Concrete Halo",
        artist_idx: 9,
        kind: MusicAlbumKind::Album,
        year: 2023,
        genre: "Hip-Hop",
        explicit: true,
        multi_disc: false,
        missing_art: false,
        track_count: 6,
        description: "Breakthrough LP blending jazz chords and gritty street chronicles.",
    },
    DemoAlbumSpec {
        id: "alb_25",
        title: "Afterhours Compilation, Vol. 2",
        artist_idx: 13,
        kind: MusicAlbumKind::Compilation,
        year: 2026,
        genre: "Ambient",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 6,
        description: "Curated focus and sleep soundscape compilation.",
    },
    DemoAlbumSpec {
        id: "alb_26",
        title: "Static in the Rearview",
        artist_idx: 8,
        kind: MusicAlbumKind::Ep,
        year: 2026,
        genre: "Indie Rock",
        explicit: false,
        multi_disc: false,
        missing_art: false,
        track_count: 5,
        description: "Five brisk garage-psych tracks cut live in an empty warehouse.",
    },
];

const TRACK_TITLES: &[&str] = &[
    "Beacon Over West Pier",
    "Transmissions From the Northern Observatory During the Longest Winter Solstice Broadcast (Extended Tape Mix)",
    "Glass Horizon",
    "Static Between Stations",
    "Copper Wire Lullaby",
    "Night Ferry to Kestrel Point",
    "Cobalt Rain",
    "Signal Fire",
    "Afterimage in 4/4",
    "Submarine Echoes",
    "Paper Lantern Drift",
    "Velvet Meridian",
    "Low Tide Reflection",
    "Salt Air & Felt Keys",
    "Foghorn Harmony",
    "Harbor Lights at 3 AM",
    "Driftwood Pulse",
    "Quiet Crossing",
    "Silver Wake",
    "Amber Streetlamps",
    "Espresso & Raindrops",
    "Midnight on Rue Saint-Denis",
    "Satin Chords",
    "Nocturne in Smoke",
    "Gold Leaf Tempo",
    "Violet Reflections",
    "Slow Burn Groove",
    "Blue Velvet Echo",
    "Warm Tape Hiss",
    "Patch Cable Waltz",
    "Kettle Steam Beats",
    "Greenhouse Arpeggio",
    "Dust on the Turntable",
    "Solstice Jam",
    "Bonsai Oscillator",
    "Rainwater Delay",
    "Iron & Ember",
    "Backstreet Brass",
    "Late Shift Cypher",
    "Skyline Silhouette",
    "Vinyl Crackle Blues",
    "Lost Signal (Archived Press)",
    "Corner Store Neon",
    "Concrete Crown",
    "Packet Loss Prelude",
    "Buffer Underrun",
    "Checksum Adagio",
    "Loopback Fantasia",
    "Zero-Day Scherzo",
    "Latency Waltz",
    "Broken Mirror Symphony",
    "Terminal Bell",
    "Neon Overpass",
    "Highway Sodium Glow",
    "Velvet Feedback",
    "Midnight Garage",
    "Chrome Bumper",
    "Broken Tail Light",
    "Rain on Windshield",
    "Exit 42",
    "Shibuya Afterglow",
    "Platform 9 Express",
    "Skyscraper Breeze",
    "Neon Vending Machine",
    "Summer Arcade",
    "Tokyo Bay Sunset",
    "Glass Elevator",
    "Midnight Ramen",
    "Sunlit Brass",
    "Vibraphone Breeze",
    "Espresso Swing",
    "Upright Stride",
    "Evening Quartet",
    "Warm Brushwork",
    "Blue Note Stroll",
    "Cassette Drift",
    "Polaroid Fade",
    "Cloudburst Chorus",
    "Daydream Reverb",
    "Faded Postcard",
    "Winter Prism",
    "Icebound Cello",
    "Aurora Prelude",
    "Glacier Resonance",
    "Frost on Birch",
    "Quiet Solitude",
    "Northern Light",
    "Lanterns on the Pier",
    "Cedar & Twine",
    "Campfire Harmony",
    "Autumn Creek",
    "Pinecone Trail",
    "Morning Porch",
    "Riverbend Hymn",
    "Starlight Roller",
    "Clavinet Fever",
    "Mirrorball Strut",
    "Velvet Bassline",
    "Golden Hour Funk",
    "Brass Section Bounce",
    "Midnight Skate",
    "The Longest Instrumental Jam Recorded Live in a Subterranean Power Station With Twelve Analog Synthesizers",
];

const COMPOSERS: &[&str] = &[
    "M. Vance",
    "H. Lindqvist",
    "C. Moreau",
    "K. Takahashi",
    "R. Delgado",
    "E. Okafor",
    "S. Kowalski",
    "T. Halvorsen",
];

const TUBE_MV_IDS: &[&str] = &[
    "mcdSynth001",
    "mcdSynth002",
    "mcdSynth003",
    "mcdAurora01",
    "mcdPixelF01",
    "mcdTrail001",
];

struct DemoCatalog {
    artists: Vec<MusicArtistSummary>,
    albums: Vec<MusicAlbumSummary>,
    tracks: Vec<MusicTrack>,
    album_tracks: HashMap<String, Vec<usize>>,
    artist_albums: HashMap<String, Vec<usize>>,
    track_by_ref: HashMap<String, usize>,
    track_by_vid: HashMap<String, usize>,
    track_clip: Vec<usize>,
    moods: Vec<(String, String, String, String, Vec<usize>)>, // id, title, tint, genre, track indices
}

fn demo_art_url(kind: &str, id: &str) -> String {
    format!("/api/hub/music/demo-art/{kind}/{id}")
}

/// Picture of a demo album, artist, playlist, mix, mood or station with its main colour.
pub(super) fn demo_art(kind: &str, id: &str) -> MusicArt {
    demo_art_at(demo_art_url(kind, id))
}

/// The same for a stored picture address.
fn demo_art_at(url: String) -> MusicArt {
    let mut parts = url.rsplit('/');
    let (id, kind) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""));
    let tint = Some(demo_art::main_color(kind, id).to_string());
    MusicArt {
        thumb_url: Some(url.clone()),
        tint,
        url,
    }
}

fn demo_audio_url(clip_id: &str) -> String {
    format!("/api/hub/music/demo-audio/{clip_id}")
}

fn catalog() -> &'static DemoCatalog {
    static CATALOG: OnceLock<DemoCatalog> = OnceLock::new();
    CATALOG.get_or_init(build_catalog)
}

fn build_catalog() -> DemoCatalog {
    let mut artists = Vec::with_capacity(ARTISTS.len());
    for a in ARTISTS {
        artists.push(MusicArtistSummary {
            id: a.id.to_string(),
            name: a.name.to_string(),
            art: Some(demo_art("artist", a.id)),
            subtitle: Some(format!("{} · {}", a.genre, a.listeners)),
            in_library: false,
            favorite: false,
        });
    }

    let mut albums = Vec::with_capacity(ALBUMS.len());
    let mut tracks = Vec::with_capacity(170);
    let mut album_tracks: HashMap<String, Vec<usize>> = HashMap::new();
    let mut artist_albums: HashMap<String, Vec<usize>> = HashMap::new();
    let mut track_by_ref: HashMap<String, usize> = HashMap::new();
    let mut track_by_vid: HashMap<String, usize> = HashMap::new();
    let mut track_clip: Vec<usize> = Vec::with_capacity(170);

    let mut global_seq: usize = 0;

    for (alb_idx, alb) in ALBUMS.iter().enumerate() {
        let primary_artist = &ARTISTS[alb.artist_idx];
        let alb_art = if alb.missing_art {
            None
        } else {
            Some(demo_art("album", alb.id))
        };
        albums.push(MusicAlbumSummary {
            id: alb.id.to_string(),
            title: alb.title.to_string(),
            artists: vec![MusicArtistRef {
                id: Some(primary_artist.id.to_string()),
                name: primary_artist.name.to_string(),
            }],
            kind: alb.kind,
            year: Some(alb.year),
            art: alb_art.clone(),
            explicit: alb.explicit,
            in_library: false,
            favorite: false,
            library_track_count: None,
            track_count: Some(alb.track_count as u32),
        });
        artist_albums
            .entry(primary_artist.id.to_string())
            .or_default()
            .push(alb_idx);

        let mut indices = Vec::with_capacity(alb.track_count);
        for t_pos in 0..alb.track_count {
            global_seq += 1;
            let trk_ref = format!("trk_demo_{global_seq:03}");
            let vid = format!("mdmAtv{global_seq:05}");
            let clip_idx = (global_seq - 1) % DEMO_CLIPS.len();
            let clip = &DEMO_CLIPS[clip_idx];

            // Compilation albums credit real artists per track while the album is Various Artists.
            let track_artist_idx = if alb.kind == MusicAlbumKind::Compilation {
                (alb_idx + t_pos) % (ARTISTS.len() - 1)
            } else {
                alb.artist_idx
            };
            let track_artist = &ARTISTS[track_artist_idx];

            let (disc_no, track_no) = if alb.multi_disc {
                let half = alb.track_count / 2;
                if t_pos < half {
                    (Some(1u16), Some((t_pos + 1) as u16))
                } else {
                    (Some(2u16), Some((t_pos - half + 1) as u16))
                }
            } else {
                (Some(1u16), Some((t_pos + 1) as u16))
            };

            let base_title = TRACK_TITLES[(global_seq - 1) % TRACK_TITLES.len()];
            let title = if global_seq == 2 {
                TRACK_TITLES[1].to_string()
            } else if global_seq == 102 {
                TRACK_TITLES[TRACK_TITLES.len() - 1].to_string()
            } else if global_seq == 42 {
                "Lost Signal (Unavailable Archive)".to_string()
            } else if global_seq > TRACK_TITLES.len() {
                format!("{base_title} (Pt. {})", (global_seq % 4) + 1)
            } else {
                base_title.to_string()
            };

            // Attach real Tube demo video IDs as OMV counterparts on 6 tracks (incl. Synth Garden).
            let music_video_id = match global_seq {
                1 => Some(TUBE_MV_IDS[3].to_string()),
                5 => Some(TUBE_MV_IDS[4].to_string()),
                13 => Some(TUBE_MV_IDS[5].to_string()),
                33 => Some(TUBE_MV_IDS[0].to_string()),
                34 => Some(TUBE_MV_IDS[1].to_string()),
                35 => Some(TUBE_MV_IDS[2].to_string()),
                _ => None,
            };

            let unavailable = global_seq == 42;
            let track_art = if alb.missing_art || global_seq == 88 {
                None
            } else {
                alb_art.clone()
            };

            let plays_num = 120_000 + ((global_seq * 73_917) % 8_900_000);
            let plays_text = if plays_num >= 1_000_000 {
                format!("{:.1}M plays", plays_num as f64 / 1_000_000.0)
            } else {
                format!("{}K plays", plays_num / 1_000)
            };

            let track = MusicTrack {
                track_ref: trk_ref.clone(),
                video_id: Some(vid.clone()),
                music_video_id,
                title,
                artists: vec![MusicArtistRef {
                    id: Some(track_artist.id.to_string()),
                    name: track_artist.name.to_string(),
                }],
                album: Some(MusicAlbumRef {
                    id: Some(alb.id.to_string()),
                    name: alb.title.to_string(),
                }),
                duration_ms: Some(clip.duration_ms),
                explicit: alb.explicit && (t_pos % 2 == 0),
                disc_no,
                track_no,
                year: Some(alb.year),
                genre: Some(alb.genre.to_string()),
                composer: Some(COMPOSERS[global_seq % COMPOSERS.len()].to_string()),
                art: track_art,
                is_video: false,
                plays_text: Some(plays_text),
                added_at: None,
                last_played_at: None,
                play_count: 0,
                state: MusicTrackState {
                    in_library: false,
                    favorite: false,
                    rating: None,
                    hidden: false,
                    unavailable,
                },
            };

            let idx = tracks.len();
            tracks.push(track);
            track_clip.push(clip_idx);
            track_by_ref.insert(trk_ref, idx);
            track_by_vid.insert(vid, idx);
            indices.push(idx);
        }
        album_tracks.insert(alb.id.to_string(), indices);
    }

    let mood_defs = [
        ("mood_chill", "Chill", "#134e4a", "Ambient"),
        ("mood_focus", "Focus", "#0c4a6e", "Classical"),
        ("mood_late_night", "Late Night", "#2e4078", "Synthwave"),
        ("mood_workout", "Workout", "#7c2d12", "Hip-Hop"),
        ("mood_electronic", "Electronic", "#78350f", "Electronic"),
        ("mood_indie", "Indie", "#581c87", "Indie Rock"),
        ("mood_jazz", "Jazz", "#064e3b", "Jazz"),
        ("mood_lofi", "Lo-Fi Beats", "#831843", "Lo-Fi"),
        ("mood_road_trip", "Road Trip", "#881337", "Indie Pop"),
        ("mood_groove", "Groove & Funk", "#713f12", "Funk"),
    ];
    let moods = mood_defs
        .into_iter()
        .map(|(id, title, tint, genre)| {
            let matching: Vec<usize> = tracks
                .iter()
                .enumerate()
                .filter(|(_, t)| t.genre.as_deref() == Some(genre))
                .map(|(i, _)| i)
                .take(16)
                .collect();
            (
                id.to_string(),
                title.to_string(),
                tint.to_string(),
                genre.to_string(),
                matching,
            )
        })
        .collect();

    DemoCatalog {
        artists,
        albums,
        tracks,
        album_tracks,
        artist_albums,
        track_by_ref,
        track_by_vid,
        track_clip,
        moods,
    }
}

fn lookup_track_idx(track_ref: &str) -> Option<usize> {
    let cat = catalog();
    if let Some(&idx) = cat.track_by_ref.get(track_ref) {
        return Some(idx);
    }
    if let Some(vid) = track_ref.strip_prefix("yt:") {
        return cat.track_by_vid.get(vid).copied();
    }
    cat.track_by_vid.get(track_ref).copied()
}

fn annotate_slice(db: &Db, user_id: &str, tracks: &mut [MusicTrack]) -> ApiResult<()> {
    let conn = db.conn()?;
    store::annotate(&conn, user_id, tracks)
}

fn annotate_albums(db: &Db, user_id: &str, albums: &mut [MusicAlbumSummary]) -> ApiResult<()> {
    if albums.is_empty() {
        return Ok(());
    }
    let conn = db.conn()?;
    let mut lib_counts: HashMap<String, u32> = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT t.album_id, COUNT(*)
             FROM music_library_tracks lt
             JOIN music_tracks t ON t.id = lt.track_id
             WHERE lt.user_id = ?1 AND t.album_id IS NOT NULL
             GROUP BY t.album_id",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u32))
        })?;
        for row in rows {
            let (aid, cnt) = row?;
            lib_counts.insert(aid, cnt);
        }
    }
    let mut favs: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id FROM music_entity_user WHERE user_id = ?1 AND kind = 'album' AND favorite = 1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            favs.insert(row?);
        }
    }
    for alb in albums.iter_mut() {
        if let Some(&cnt) = lib_counts.get(&alb.id) {
            alb.in_library = cnt > 0;
            alb.library_track_count = Some(cnt);
        }
        alb.favorite = favs.contains(&alb.id);
    }
    Ok(())
}

fn annotate_artists(db: &Db, user_id: &str, artists: &mut [MusicArtistSummary]) -> ApiResult<()> {
    if artists.is_empty() {
        return Ok(());
    }
    let conn = db.conn()?;
    let mut lib_set: HashSet<String> = HashSet::new();
    {
        let mut stmt =
            conn.prepare("SELECT artist_id FROM music_library_artists WHERE user_id = ?1")?;
        let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            lib_set.insert(row?);
        }
    }
    let mut favs: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id FROM music_entity_user WHERE user_id = ?1 AND kind = 'artist' AND favorite = 1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            favs.insert(row?);
        }
    }
    for art in artists.iter_mut() {
        art.in_library = lib_set.contains(&art.id);
        art.favorite = favs.contains(&art.id);
    }
    Ok(())
}

// =============================================================================================
// Demo Audio (HTTP 206 Range) & Square SVG Artwork handlers
// =============================================================================================

async fn demo_audio_handler(
    State(state): State<Arc<AppState>>,
    _auth: MusicAuthUser,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> ApiResult<Response> {
    if !state.config.demo_mode {
        return Err(ApiError::NotFound("Demo audio not available".into()));
    }
    let clip = DEMO_CLIPS
        .iter()
        .find(|c| c.id == id)
        .or_else(|| lookup_track_idx(&id).map(|idx| &DEMO_CLIPS[catalog().track_clip[idx]]))
        .ok_or_else(|| ApiError::NotFound("Unknown demo audio clip".into()))?;

    let bytes = clip.bytes;
    let total = bytes.len() as u64;
    let mut resp_headers = HeaderMap::new();
    resp_headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/mp4"));
    resp_headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    resp_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    resp_headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );

    if let Some(range_val) = headers.get(header::RANGE).and_then(|v| v.to_str().ok()) {
        if let Some(spec) = range_val.strip_prefix("bytes=") {
            let first_range = spec.split(',').next().unwrap_or("").trim();
            if let Some((start_s, end_s)) = first_range.split_once('-') {
                let parsed = if start_s.is_empty() {
                    end_s.parse::<u64>().ok().and_then(|suffix| {
                        if suffix == 0 {
                            None
                        } else {
                            Some((total.saturating_sub(suffix), total.saturating_sub(1)))
                        }
                    })
                } else {
                    let start = start_s.parse::<u64>().ok();
                    let end = if end_s.is_empty() {
                        Some(total.saturating_sub(1))
                    } else {
                        end_s.parse::<u64>().ok()
                    };
                    start
                        .zip(end)
                        .map(|(s, e)| (s, e.min(total.saturating_sub(1))))
                };
                match parsed {
                    Some((start, end)) if start < total && start <= end => {
                        let slice = &bytes[start as usize..=end as usize];
                        let len = slice.len() as u64;
                        resp_headers.insert(
                            header::CONTENT_LENGTH,
                            HeaderValue::from_str(&len.to_string()).unwrap(),
                        );
                        resp_headers.insert(
                            header::CONTENT_RANGE,
                            HeaderValue::from_str(&format!("bytes {start}-{end}/{total}")).unwrap(),
                        );
                        return Ok((
                            StatusCode::PARTIAL_CONTENT,
                            resp_headers,
                            Body::from(slice.to_vec()),
                        )
                            .into_response());
                    }
                    _ => {
                        resp_headers.insert(
                            header::CONTENT_RANGE,
                            HeaderValue::from_str(&format!("bytes */{total}")).unwrap(),
                        );
                        return Ok(
                            (StatusCode::RANGE_NOT_SATISFIABLE, resp_headers).into_response()
                        );
                    }
                }
            }
        }
    }

    resp_headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&total.to_string()).unwrap(),
    );
    Ok((StatusCode::OK, resp_headers, Body::from(bytes.to_vec())).into_response())
}

/// Cover picture of a demo album, artist, playlist, mix, mood or station.
fn render_demo_svg(kind: &str, id: &str) -> Option<String> {
    let (title, artist) = match kind {
        "album" => {
            let alb = ALBUMS.iter().find(|a| a.id == id)?;
            (alb.title, ARTISTS[alb.artist_idx].name)
        }
        "artist" => (ARTISTS.iter().find(|a| a.id == id)?.name, ""),
        "playlist" | "mix" | "station" | "mood" => ("On Air", ""),
        _ => return None,
    };
    Some(demo_art::render(kind, id, title, artist))
}

async fn demo_art_handler(
    State(state): State<Arc<AppState>>,
    _auth: MusicAuthUser,
    Path((kind, id)): Path<(String, String)>,
) -> ApiResult<Response> {
    if !state.config.demo_mode {
        return Err(ApiError::NotFound("Demo art not available".into()));
    }
    let svg = render_demo_svg(&kind, &id)
        .ok_or_else(|| ApiError::NotFound("Demo artwork not found".into()))?;
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=86400"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    Ok((StatusCode::OK, headers, svg).into_response())
}

// =============================================================================================
// SQLite v18 Demo Seeder
// =============================================================================================

/// Idempotently seeds the shared catalog tracks/albums/artists and rich per-user libraries,
/// favorites, ratings, nested folders, normal + smart + collaborative playlists (with a
/// duplicate track), pins, saved queues, prefs, and 220 plays/user over 14 months.
pub fn seed_demo_music_db(db: &Db) -> anyhow::Result<()> {
    let mut conn = db.conn()?;
    let existing_tracks: i64 =
        conn.query_row("SELECT COUNT(*) FROM music_tracks", [], |r| r.get(0))?;
    if existing_tracks > 0 {
        // Ensure upgraded demo databases still carry Sam's official artist subscription.
        let sam_exists: i64 = conn.query_row(
            "SELECT COUNT(*) FROM users WHERE id = 'demo-sam'",
            [],
            |r| r.get(0),
        )?;
        if sam_exists > 0 {
            let now_s = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
            conn.execute(
                "INSERT OR IGNORE INTO tube_subscriptions (
                     user_id, channel_id, channel_name, channel_handle, channel_avatar_url,
                     verified, notify, created_at
                 ) VALUES ('demo-sam', 'UCmcDemoSynthGarden00005', 'Synth Garden', '@synthgarden', ?1, 1, 0, ?2)",
                params![demo_art_url("artist", "UCmcDemoSynthGarden00005"), now_s],
            )?;
        }
        return Ok(());
    }

    let cat = catalog();
    let now = Utc::now();
    let iso_ago = |mins: i64| -> String {
        (now - ChronoDuration::minutes(mins)).to_rfc3339_opts(SecondsFormat::Millis, true)
    };
    let now_s = iso_ago(0);

    let tx = conn.transaction()?;

    // Ensure the three demo users exist if called standalone in tests.
    for (uid, uname, dname, is_admin) in [
        ("demo-admin", "admin", "Taylor (Admin)", 1i64),
        ("demo-alex", "alex", "Alex Rivera", 0i64),
        ("demo-sam", "sam", "Sam Chen", 0i64),
    ] {
        tx.execute(
            "INSERT OR IGNORE INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, NULL, ?5, ?5)",
            params![uid, uname, dname, is_admin, iso_ago(60 * 24 * 30)],
        )?;
    }

    // Seed Sam's YouTube subscription to Synth Garden so Music onboarding surfaces
    // "From your YouTube subscriptions" suggestions in demo mode.
    tx.execute(
        "INSERT OR IGNORE INTO tube_subscriptions (
             user_id, channel_id, channel_name, channel_handle, channel_avatar_url,
             verified, notify, created_at
         ) VALUES ('demo-sam', 'UCmcDemoSynthGarden00005', 'Synth Garden', '@synthgarden', ?1, 1, 0, ?2)",
        params![
            demo_art_url("artist", "UCmcDemoSynthGarden00005"),
            iso_ago(60 * 24 * 12),
        ],
    )?;

    // 1. Seed shared artists, albums, and tracks via resolve_or_mint_track.
    for art in &cat.artists {
        tx.execute(
            "INSERT OR IGNORE INTO music_artists (id, name, sort_name, art_url, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                &art.id,
                &art.name,
                music_sort_key(&art.name),
                art.art.as_ref().map(|a| a.url.as_str()),
                &now_s,
            ],
        )?;
    }

    for (alb_idx, alb) in cat.albums.iter().enumerate() {
        let primary = alb
            .artists
            .first()
            .map(|a| a.name.as_str())
            .unwrap_or("Unknown Artist");
        let is_comp = i64::from(alb.kind == MusicAlbumKind::Compilation);
        let audio_pl = format!("OLAK5uy_demo_{:02}", alb_idx + 1);
        tx.execute(
            "INSERT OR IGNORE INTO music_albums (
                 id, title, sort_title, kind, year, art_url, audio_playlist_id,
                 track_count, is_compilation, primary_artist, sort_artist, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                &alb.id,
                &alb.title,
                music_sort_key(&alb.title),
                alb.kind.as_str(),
                alb.year.map(i64::from),
                alb.art.as_ref().map(|a| a.url.as_str()),
                audio_pl,
                alb.track_count.map(i64::from),
                is_comp,
                primary,
                music_sort_key(primary),
                &now_s,
            ],
        )?;
    }

    for trk in &cat.tracks {
        let mut input = TrackMintInput::from_track(trk);
        input.preferred_id = Some(trk.track_ref.clone());
        let id = store::resolve_or_mint_track(&tx, &input)
            .map_err(|e| anyhow::anyhow!("seed resolve_or_mint_track failed: {e}"))?;
        if trk.state.unavailable {
            tx.execute(
                "UPDATE music_tracks SET unavailable_at = ?2 WHERE id = ?1",
                params![id, &now_s],
            )?;
        }
    }

    // 2. Seed per-user library, favorites, ratings, nested folders, playlists, pins, queue, prefs, and 220+ plays over 14 months.
    let demo_users = [
        ("demo-admin", 0usize, true),
        ("demo-alex", 3usize, true),
        ("demo-sam", 7usize, false),
    ];

    // Collaborative playlist owned by demo-admin, shared with demo-alex & demo-sam.
    tx.execute(
        "INSERT OR IGNORE INTO music_playlists (
             id, user_id, kind, title, description, art_url, folder_id, rules_json,
             source_playlist_id, collaborative, invite_code, revision, created_at, updated_at
         ) VALUES (?1, 'demo-admin', 'user', 'Household Road Trip',
                   'Shared highway picks everyone in the house can queue up.', ?2, NULL, NULL,
                   NULL, 1, 'ROAD26', 3, ?3, ?4)",
        params![
            "pl_demo_collab",
            demo_art_url("playlist", "pl_demo_collab"),
            iso_ago(60 * 24 * 25),
            iso_ago(45),
        ],
    )?;
    for (uid, role) in [
        ("demo-admin", "owner"),
        ("demo-alex", "editor"),
        ("demo-sam", "editor"),
    ] {
        tx.execute(
            "INSERT OR IGNORE INTO music_playlist_members (playlist_id, user_id, role, joined_at)
             VALUES ('pl_demo_collab', ?1, ?2, ?3)",
            params![uid, role, iso_ago(60 * 24 * 20)],
        )?;
    }
    let collab_items = [
        (0usize, "demo-admin"),
        (12usize, "demo-alex"),
        (21usize, "demo-sam"),
        (33usize, "demo-alex"),
        (0usize, "demo-sam"), // Intentional duplicate song with distinct item_id!
        (41usize, "demo-admin"), // Includes the unavailable track (trk_demo_042)
        (52usize, "demo-alex"),
        (60usize, "demo-sam"),
    ];
    for (pos, (t_idx, adder)) in collab_items.iter().enumerate() {
        let tid = &cat.tracks[*t_idx].track_ref;
        tx.execute(
            "INSERT OR IGNORE INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
             VALUES (?1, 'pl_demo_collab', ?2, ?3, ?4, ?5)",
            params![
                format!("pli_collab_{:02}", pos + 1),
                tid,
                ((pos + 1) * 1024) as i64,
                adder,
                iso_ago(60 * (20 - pos as i64)),
            ],
        )?;
    }

    for (uid, offset, onboarding_done) in demo_users {
        // Library tracks: include full alb_01 (multi-disc), alb_02 (compilation),
        // ONLY 4 of 10 tracks of alb_03 (partial album), alb_05 (Synth Garden EP),
        // alb_06 (explicit), alb_07 (Élan Noir), alb_08 (404 Orchestra), alb_21 (missing art),
        // plus trk_demo_042 (unavailable) and trk_demo_102 (long title).
        let mut lib_indices: Vec<usize> = Vec::new();
        for (aid, limit) in [
            ("alb_01", 12usize),
            ("alb_02", 8),
            ("alb_03", 4), // Partial album: 4 of 10!
            ("alb_05", 5),
            ("alb_06", 6),
            ("alb_07", 6),
            ("alb_08", 5),
            ("alb_10", 5),
            ("alb_21", 4),
        ] {
            if let Some(list) = cat.album_tracks.get(aid) {
                lib_indices.extend(list.iter().take(limit).copied());
            }
        }
        for extra in [41usize, 87, 101] {
            if extra < cat.tracks.len() && !lib_indices.contains(&extra) {
                lib_indices.push(extra);
            }
        }

        let mut lib_album_ids: HashSet<String> = HashSet::new();
        let mut lib_artist_ids: HashSet<String> = HashSet::new();
        for (i, &t_idx) in lib_indices.iter().enumerate() {
            let trk = &cat.tracks[t_idx];
            let added = iso_ago(60 * 24 * ((i + offset) as i64 % 90 + 1));
            tx.execute(
                "INSERT OR IGNORE INTO music_library_tracks (user_id, track_id, added_at)
                 VALUES (?1, ?2, ?3)",
                params![uid, &trk.track_ref, added],
            )?;
            if let Some(ref alb) = trk.album {
                if let Some(ref aid) = alb.id {
                    lib_album_ids.insert(aid.clone());
                }
            }
            if let Some(art) = trk.artists.first() {
                if let Some(ref arid) = art.id {
                    if arid != "art_various" {
                        lib_artist_ids.insert(arid.clone());
                    }
                }
            }
        }
        for aid in &lib_album_ids {
            tx.execute(
                "INSERT OR IGNORE INTO music_library_albums (user_id, album_id, added_at)
                 VALUES (?1, ?2, ?3)",
                params![uid, aid, iso_ago(60 * 24 * 12)],
            )?;
        }
        for arid in &lib_artist_ids {
            tx.execute(
                "INSERT OR IGNORE INTO music_library_artists (user_id, artist_id, added_at)
                 VALUES (?1, ?2, ?3)",
                params![uid, arid, iso_ago(60 * 24 * 15)],
            )?;
        }

        // Favorites & ratings
        for (i, &t_idx) in lib_indices.iter().take(16).enumerate() {
            let tid = &cat.tracks[t_idx].track_ref;
            let fav = i64::from(i < 10);
            let rating = Some(((i % 5) + 1) as i64);
            let fav_at = (fav == 1).then(|| iso_ago(60 * 24 * (i as i64 + 1)));
            tx.execute(
                "INSERT OR REPLACE INTO music_track_user (
                     user_id, track_id, favorite, favorited_at, rating, hidden,
                     play_count, skip_count, last_played_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6, ?7, ?8)",
                params![
                    uid,
                    tid,
                    fav,
                    fav_at,
                    rating,
                    (14 - (i as i64 % 10)).max(2),
                    (i as i64) % 3,
                    iso_ago(60 * (i as i64 + 1)),
                ],
            )?;
        }
        for aid in ["alb_01", "alb_03", "alb_07", "alb_10"] {
            tx.execute(
                "INSERT OR IGNORE INTO music_entity_user (user_id, kind, id, favorite, favorited_at)
                 VALUES (?1, 'album', ?2, 1, ?3)",
                params![uid, aid, iso_ago(60 * 24 * 5)],
            )?;
        }
        for arid in [
            "art_midnight_signal",
            "art_elan_noir",
            "UCmcDemoSynthGarden00005",
        ] {
            tx.execute(
                "INSERT OR IGNORE INTO music_entity_user (user_id, kind, id, favorite, favorited_at)
                 VALUES (?1, 'artist', ?2, 1, ?3)",
                params![uid, arid, iso_ago(60 * 24 * 7)],
            )?;
        }

        // Nested playlist folders
        let root_fld = format!("fld_{uid}_moods");
        let child_fld = format!("fld_{uid}_night");
        tx.execute(
            "INSERT OR IGNORE INTO music_playlist_folders (id, user_id, parent_id, title, sort_key, created_at, updated_at)
             VALUES (?1, ?2, NULL, 'Moods & Focus', 1024, ?3, ?3)",
            params![&root_fld, uid, iso_ago(60 * 24 * 30)],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO music_playlist_folders (id, user_id, parent_id, title, sort_key, created_at, updated_at)
             VALUES (?1, ?2, ?3, 'Late Night Sessions', 1024, ?4, ?4)",
            params![&child_fld, uid, &root_fld, iso_ago(60 * 24 * 20)],
        )?;

        // Normal user playlist (with a duplicate track!) inside nested child folder
        let pl_normal = format!("pl_{uid}_coding");
        tx.execute(
            "INSERT OR IGNORE INTO music_playlists (
                 id, user_id, kind, title, description, art_url, folder_id, rules_json,
                 source_playlist_id, collaborative, invite_code, revision, created_at, updated_at
             ) VALUES (?1, ?2, 'user', 'Late Night Coding',
                       'Analog synths and steady beats for deep focus.', ?3, ?4, NULL,
                       NULL, 0, NULL, 2, ?5, ?6)",
            params![
                &pl_normal,
                uid,
                demo_art_url("playlist", &pl_normal),
                &child_fld,
                iso_ago(60 * 24 * 18),
                iso_ago(90),
            ],
        )?;
        for (pos, t_idx) in [0usize, 3, 2, 0, 32, 33, 45].iter().enumerate() {
            let tid = &cat.tracks[*t_idx].track_ref;
            tx.execute(
                "INSERT OR IGNORE INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    format!("pli_{uid}_cod_{:02}", pos + 1),
                    &pl_normal,
                    tid,
                    ((pos + 1) * 1024) as i64,
                    uid,
                    iso_ago(60 * 24 * 10 + pos as i64 * 15),
                ],
            )?;
        }

        // Smart playlist
        let pl_smart = format!("pl_{uid}_smart_favs");
        let smart_rules = MusicSmartRules {
            match_all: true,
            rules: vec![
                MusicSmartRule {
                    field: MusicSmartField::Favorite,
                    op: MusicSmartOp::IsTrue,
                    value: "true".to_string(),
                },
                MusicSmartRule {
                    field: MusicSmartField::Rating,
                    op: MusicSmartOp::Gt,
                    value: "3".to_string(),
                },
            ],
            limit: Some(25),
            sort: MusicSort::Plays,
            dir: SortDir::Desc,
            live: true,
        };
        tx.execute(
            "INSERT OR IGNORE INTO music_playlists (
                 id, user_id, kind, title, description, art_url, folder_id, rules_json,
                 source_playlist_id, collaborative, invite_code, revision, created_at, updated_at
             ) VALUES (?1, ?2, 'smart', 'Top Rated Favorites',
                       'Auto-updated smart playlist of favorited songs rated 4 stars and up.', ?3, ?4, ?5,
                       NULL, 0, NULL, 1, ?6, ?6)",
            params![
                &pl_smart,
                uid,
                demo_art_url("playlist", &pl_smart),
                &root_fld,
                serde_json::to_string(&smart_rules)?,
                iso_ago(60 * 24 * 14),
            ],
        )?;

        // Pins (4 pinned items covering playlist, album, artist, track)
        for (pos, (kind, target)) in [
            ("playlist", pl_normal.as_str()),
            ("album", "alb_01"),
            ("artist", "art_midnight_signal"),
            ("track", "trk_demo_001"),
        ]
        .iter()
        .enumerate()
        {
            tx.execute(
                "INSERT OR IGNORE INTO music_pins (user_id, kind, target_id, sort_key)
                 VALUES (?1, ?2, ?3, ?4)",
                params![uid, kind, target, (pos as i64) * 1024],
            )?;
        }

        // Personal stations
        for (idx, (seed_kind, seed_id, title)) in [
            (
                "artist",
                "art_midnight_signal",
                "The Midnight Signal Station",
            ),
            ("track", "trk_demo_001", "Beacon Over West Pier Station"),
            ("artist", "UCmcDemoSynthGarden00005", "Synth Garden Station"),
        ]
        .iter()
        .enumerate()
        {
            let sid = format!("stn_{uid}_{}", idx + 1);
            tx.execute(
                "INSERT OR IGNORE INTO music_stations (id, user_id, seed_kind, seed_id, title, art_url, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    &sid,
                    uid,
                    seed_kind,
                    seed_id,
                    title,
                    match *seed_kind {
                        "artist" => demo_art_url("artist", seed_id),
                        _ => demo_art_url("album", "alb_01"),
                    },
                    iso_ago(60 * 24 * (idx as i64 + 3)),
                ],
            )?;
        }

        // Saved queue (5 tracks, paused at 8s on track 0)
        let queue_entries: Vec<MusicQueueEntry> = [0usize, 1, 12, 21, 32]
            .iter()
            .enumerate()
            .map(|(i, &ti)| MusicQueueEntry {
                entry_id: format!("qe_{uid}_{i}"),
                track: cat.tracks[ti].clone(),
                source: "album:alb_01".to_string(),
            })
            .collect();
        let queue_state = MusicQueueState {
            items: queue_entries,
            current: Some(0),
            position_ms: 8_000,
            repeat: MusicRepeatMode::Off,
            shuffle: false,
            autoplay: true,
            revision: 1,
            updated_by_device_id: format!("demo-dev-{uid}"),
            updated_at: iso_ago(10),
        };
        tx.execute(
            "INSERT OR IGNORE INTO music_queue_state (user_id, queue_json, revision, updated_by_device_id, updated_at)
             VALUES (?1, ?2, 1, ?3, ?4)",
            params![
                uid,
                serde_json::to_string(&queue_state)?,
                &queue_state.updated_by_device_id,
                &queue_state.updated_at,
            ],
        )?;

        // Preferences
        let prefs = MusicPrefs {
            crossfade_ms: 3_000,
            share_listening: true,
            onboarding_done,
            ..MusicPrefs::default()
        };
        tx.execute(
            "INSERT OR IGNORE INTO music_prefs (user_id, prefs_json, revision, updated_at)
             VALUES (?1, ?2, 1, ?3)",
            params![uid, serde_json::to_string(&prefs)?, &now_s],
        )?;

        // 220 plays spread over 14 months (~420 days), with Alex listening 3 minutes ago!
        for p in 0..220usize {
            let mins_ago = if p == 0 {
                match uid {
                    "demo-alex" => 3, // Listening 3 minutes ago for Friends!
                    "demo-sam" => 18,
                    _ => 42,
                }
            } else {
                // Spread deterministically across 420 days (~14 months).
                let day_spread = ((p as i64) * 420) / 220;
                day_spread * 1_440 + ((p as i64 * 79 + offset as i64 * 17) % 1_200)
            };
            // Weight toward user's favorite / library tracks so Replay has crisp top artists & songs.
            let t_idx = if p % 3 != 0 {
                lib_indices[(p + offset) % lib_indices.len()]
            } else {
                (p * 7 + offset * 11) % cat.tracks.len()
            };
            let trk = &cat.tracks[t_idx];
            let dur = trk.duration_ms.unwrap_or(28_000);
            let completed = i64::from(p % 9 != 0);
            let ms_played = if completed == 1 { dur } else { dur / 2 };
            tx.execute(
                "INSERT INTO music_plays (user_id, track_id, played_at, ms_played, completed, source_kind, source_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    uid,
                    &trk.track_ref,
                    iso_ago(mins_ago),
                    ms_played as i64,
                    completed,
                    if p % 2 == 0 { "album" } else { "playlist" },
                    trk.album.as_ref().and_then(|a| a.id.as_deref()).unwrap_or("alb_01"),
                ],
            )?;
        }

        tx.execute(
            "INSERT OR IGNORE INTO music_library_revision (user_id, revision, updated_at)
             VALUES (?1, 1, ?2)",
            params![uid, &now_s],
        )?;
    }

    tx.commit()?;
    Ok(())
}

// =============================================================================================
// Demo Endpoint Builders (used by stub GET routes when MCHUB_DEMO_MODE=true)
// =============================================================================================

pub fn home(db: &Db, user_id: &str) -> ApiResult<MusicShelfPage> {
    let cat = catalog();
    let mut hero_albums: Vec<MusicAlbumSummary> = [0usize, 6, 9, 2]
        .iter()
        .map(|&i| cat.albums[i].clone())
        .collect();
    annotate_albums(db, user_id, &mut hero_albums)?;

    let mut quick_songs: Vec<MusicTrack> = [0usize, 1, 12, 21, 32, 33, 45, 60]
        .iter()
        .map(|&i| cat.tracks[i].clone())
        .collect();
    annotate_slice(db, user_id, &mut quick_songs)?;

    let mut new_albums: Vec<MusicAlbumSummary> = cat
        .albums
        .iter()
        .filter(|a| a.year == Some(2026))
        .take(8)
        .cloned()
        .collect();
    annotate_albums(db, user_id, &mut new_albums)?;

    let mut top_artists: Vec<MusicArtistSummary> = cat.artists.iter().take(10).cloned().collect();
    annotate_artists(db, user_id, &mut top_artists)?;

    let mood_items: Vec<MusicItem> = cat
        .moods
        .iter()
        .map(|(id, title, tint, _, _)| {
            MusicItem::Mood(mchub_models::MusicMood {
                id: id.clone(),
                title: title.clone(),
                token: MusicSectionToken(id.clone()),
                tint: Some(tint.clone()),
                art: Some(demo_art("mood", id)),
            })
        })
        .collect();

    let mut grid_albums: Vec<MusicAlbumSummary> =
        cat.albums.iter().skip(4).take(8).cloned().collect();
    annotate_albums(db, user_id, &mut grid_albums)?;

    Ok(MusicShelfPage {
        title: Some("Home".to_string()),
        shelves: vec![
            MusicShelf {
                id: "home_hero".to_string(),
                title: "Featured Albums".to_string(),
                subtitle: Some("Editorial picks across the household".to_string()),
                style: MusicShelfStyle::Hero,
                items: hero_albums.into_iter().map(MusicItem::Album).collect(),
                see_all: None,
            },
            MusicShelf {
                id: "home_quick_picks".to_string(),
                title: "Quick Picks".to_string(),
                subtitle: Some("Start listening right away".to_string()),
                style: MusicShelfStyle::SongRows,
                items: quick_songs.into_iter().map(MusicItem::Track).collect(),
                see_all: None,
            },
            MusicShelf {
                id: "home_new_releases".to_string(),
                title: "New Releases".to_string(),
                subtitle: Some("Fresh 2026 albums, EPs and singles".to_string()),
                style: MusicShelfStyle::Cards,
                items: new_albums.into_iter().map(MusicItem::Album).collect(),
                see_all: Some(MusicSectionToken("new_releases".to_string())),
            },
            MusicShelf {
                id: "home_artists".to_string(),
                title: "Artists You'll Like".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Circles,
                items: top_artists.into_iter().map(MusicItem::Artist).collect(),
                see_all: None,
            },
            MusicShelf {
                id: "home_moods".to_string(),
                title: "Moods & Genres".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Chips,
                items: mood_items,
                see_all: Some(MusicSectionToken("moods".to_string())),
            },
            MusicShelf {
                id: "home_square_grid".to_string(),
                title: "Essential Listening".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SquareGrid,
                items: grid_albums.into_iter().map(MusicItem::Album).collect(),
                see_all: None,
            },
        ],
        next_cursor: None,
    })
}

pub fn new_releases(db: &Db, user_id: &str) -> ApiResult<MusicShelfPage> {
    let cat = catalog();
    let mut fresh: Vec<MusicAlbumSummary> = cat
        .albums
        .iter()
        .filter(|a| a.year.unwrap_or(0) >= 2025)
        .cloned()
        .collect();
    annotate_albums(db, user_id, &mut fresh)?;
    let mut singles: Vec<MusicTrack> = cat
        .tracks
        .iter()
        .filter(|t| t.year == Some(2026))
        .take(10)
        .cloned()
        .collect();
    annotate_slice(db, user_id, &mut singles)?;

    Ok(MusicShelfPage {
        title: Some("New".to_string()),
        shelves: vec![
            MusicShelf {
                id: "new_hero".to_string(),
                title: "Out This Week".to_string(),
                subtitle: Some("New albums and EPs".to_string()),
                style: MusicShelfStyle::Hero,
                items: fresh
                    .iter()
                    .take(4)
                    .cloned()
                    .map(MusicItem::Album)
                    .collect(),
                see_all: None,
            },
            MusicShelf {
                id: "new_tracks".to_string(),
                title: "Latest Songs".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SongRows,
                items: singles.into_iter().map(MusicItem::Track).collect(),
                see_all: None,
            },
            MusicShelf {
                id: "new_all_albums".to_string(),
                title: "Recent Albums & Singles".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SquareGrid,
                items: fresh.into_iter().map(MusicItem::Album).collect(),
                see_all: None,
            },
        ],
        next_cursor: None,
    })
}

pub fn radio_hub(db: &Db, user_id: &str) -> ApiResult<MusicShelfPage> {
    let user_stations = stations(db, user_id)?;
    let cat = catalog();
    let mut quick_radios: Vec<MusicTrack> = [0usize, 12, 21, 32, 44, 60]
        .iter()
        .map(|&i| cat.tracks[i].clone())
        .collect();
    annotate_slice(db, user_id, &mut quick_radios)?;

    Ok(MusicShelfPage {
        title: Some("Radio".to_string()),
        shelves: vec![
            MusicShelf {
                id: "radio_personal".to_string(),
                title: "Your Stations".to_string(),
                subtitle: Some("Endless mixes tuned to your artists and tracks".to_string()),
                style: MusicShelfStyle::Cards,
                items: user_stations.into_iter().map(MusicItem::Station).collect(),
                see_all: None,
            },
            MusicShelf {
                id: "radio_seeds".to_string(),
                title: "Start a Station From a Song".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SongRows,
                items: quick_radios.into_iter().map(MusicItem::Track).collect(),
                see_all: None,
            },
        ],
        next_cursor: None,
    })
}

pub fn charts(db: &Db, user_id: &str, country: Option<&str>) -> ApiResult<MusicChartsPage> {
    let countries = vec![
        MusicChartCountry {
            code: "US".to_string(),
            name: "United States".to_string(),
        },
        MusicChartCountry {
            code: "GB".to_string(),
            name: "United Kingdom".to_string(),
        },
        MusicChartCountry {
            code: "JP".to_string(),
            name: "Japan".to_string(),
        },
        MusicChartCountry {
            code: "DE".to_string(),
            name: "Germany".to_string(),
        },
        MusicChartCountry {
            code: "ZZ".to_string(),
            name: "Global".to_string(),
        },
    ];
    let selected = country
        .map(|c| c.trim().to_ascii_uppercase())
        .filter(|c| countries.iter().any(|x| x.code == *c))
        .unwrap_or_else(|| "US".to_string());
    let country_name = countries
        .iter()
        .find(|c| c.code == selected)
        .map(|c| c.name.as_str())
        .unwrap_or("United States");
    let shift = match selected.as_str() {
        "GB" => 7,
        "JP" => 15,
        "DE" => 23,
        "ZZ" => 31,
        _ => 0,
    };

    let cat = catalog();
    let is_us = selected == "US";
    let has_trending = selected != "ZZ";

    let demo_chart_pl = |id: String, title: String, track_count: u32| MusicPlaylistSummary {
        id: id.clone(),
        source: MusicPlaylistSource::Ytm,
        kind: MusicPlaylistKind::User,
        title,
        description: "Chart • YouTube Charts".to_string(),
        owner: Some("YouTube Charts".to_string()),
        art: Some(demo_art("playlist", &id)),
        cover_arts: Vec::new(),
        track_count,
        duration_ms: None,
        folder_id: None,
        pinned: false,
        collaborative: false,
        can_edit: false,
        is_owner: false,
        revision: 0,
        updated_at: None,
    };

    let mut shelves = Vec::new();

    // 1. Trending 20 (daily song ranking — absent on Global ZZ, matching live charts).
    if has_trending {
        let mut trending: Vec<MusicTrack> = (0..20)
            .map(|i| {
                let mut trk = cat.tracks[(i * 5 + shift) % cat.tracks.len()].clone();
                trk.track_no = Some((i + 1) as u16);
                trk
            })
            .collect();
        annotate_slice(db, user_id, &mut trending)?;
        shelves.push(MusicShelf {
            id: "charts_trending".to_string(),
            title: "Trending 20".to_string(),
            subtitle: Some("Today's daily ranking of trending songs on YouTube".to_string()),
            style: MusicShelfStyle::SongRows,
            items: trending.into_iter().map(MusicItem::Track).collect(),
            see_all: None,
        });
    }

    // 2. Ranked Top 100 (most-watched music videos on YouTube, played as songs).
    let top_100_len = cat.tracks.len().min(100);
    let mut top_100: Vec<MusicTrack> = (0..top_100_len)
        .map(|i| {
            let mut trk = cat.tracks[(i + shift + 3) % cat.tracks.len()].clone();
            trk.track_no = Some((i + 1) as u16);
            trk
        })
        .collect();
    annotate_slice(db, user_id, &mut top_100)?;
    shelves.push(MusicShelf {
        id: "charts_top_100".to_string(),
        title: "Top 100".to_string(),
        subtitle: Some("This week's most-watched music videos on YouTube".to_string()),
        style: MusicShelfStyle::SongRows,
        items: top_100.into_iter().map(MusicItem::Track).collect(),
        see_all: None,
    });

    // 3. Video charts playlists (4 on country charts, 2 on Global ZZ — matching live responses).
    let mut video_charts = Vec::new();
    if has_trending {
        video_charts.push(MusicItem::Playlist(demo_chart_pl(
            format!("PLdemo_live_{selected}"),
            format!("Top 100 Live Performances - {country_name}"),
            100,
        )));
        video_charts.push(MusicItem::Playlist(demo_chart_pl(
            format!("OLAK5uy_demo_trending_{selected}"),
            format!("Trending 20 {country_name}"),
            20,
        )));
    }
    video_charts.push(MusicItem::Playlist(demo_chart_pl(
        format!("PLdemo_daily_{selected}"),
        format!("Daily Top Music Videos - {country_name}"),
        100,
    )));
    video_charts.push(MusicItem::Playlist(demo_chart_pl(
        format!("PLdemo_top100_{selected}"),
        format!("Top 100 Music Videos {country_name}"),
        100,
    )));
    shelves.push(MusicShelf {
        id: "charts_video_charts".to_string(),
        title: "Video charts".to_string(),
        subtitle: None,
        style: MusicShelfStyle::Cards,
        items: video_charts,
        see_all: None,
    });

    // 4 & 5. Genres & Top albums (US only — matching live FEmusic_charts).
    if is_us {
        let genre_pls = ["Pop", "Hip-Hop", "Rock", "Electronic"]
            .iter()
            .map(|g| {
                MusicItem::Playlist(demo_chart_pl(
                    format!("PLdemo_genre_{}", g.to_ascii_lowercase().replace('-', "_")),
                    format!("Top 50 {g} Music Videos United States"),
                    50,
                ))
            })
            .collect();
        shelves.push(MusicShelf {
            id: "charts_genres".to_string(),
            title: "Genres".to_string(),
            subtitle: None,
            style: MusicShelfStyle::Cards,
            items: genre_pls,
            see_all: None,
        });

        let mut top_albums: Vec<MusicAlbumSummary> = (0..8)
            .map(|i| cat.albums[(i * 2 + shift) % cat.albums.len()].clone())
            .collect();
        annotate_albums(db, user_id, &mut top_albums)?;
        shelves.push(MusicShelf {
            id: "charts_albums".to_string(),
            title: "Top albums".to_string(),
            subtitle: None,
            style: MusicShelfStyle::Cards,
            items: top_albums.into_iter().map(MusicItem::Album).collect(),
            see_all: None,
        });
    }

    // 6. Top artists (all countries).
    let mut top_artists: Vec<MusicArtistSummary> = (0..8)
        .map(|i| cat.artists[(i + shift) % (cat.artists.len() - 1)].clone())
        .collect();
    annotate_artists(db, user_id, &mut top_artists)?;
    shelves.push(MusicShelf {
        id: "charts_artists".to_string(),
        title: "Top artists".to_string(),
        subtitle: None,
        style: MusicShelfStyle::Circles,
        items: top_artists.into_iter().map(MusicItem::Artist).collect(),
        see_all: None,
    });

    Ok(MusicChartsPage {
        country: selected,
        countries,
        shelves,
    })
}

pub fn moods() -> MusicShelfPage {
    let cat = catalog();
    let items: Vec<MusicItem> = cat
        .moods
        .iter()
        .map(|(id, title, tint, _, _)| {
            MusicItem::Mood(mchub_models::MusicMood {
                id: id.clone(),
                title: title.clone(),
                token: MusicSectionToken(id.clone()),
                tint: Some(tint.clone()),
                art: Some(demo_art("mood", id)),
            })
        })
        .collect();
    MusicShelfPage {
        title: Some("Moods & Genres".to_string()),
        shelves: vec![MusicShelf {
            id: "moods_all".to_string(),
            title: "Browse by Mood & Genre".to_string(),
            subtitle: None,
            style: MusicShelfStyle::Chips,
            items,
            see_all: None,
        }],
        next_cursor: None,
    }
}

pub fn mood_detail(db: &Db, user_id: &str, token: &str) -> ApiResult<MusicShelfPage> {
    let cat = catalog();
    let (_, title, _, _, indices) = cat
        .moods
        .iter()
        .find(|(id, _, _, _, _)| id == token)
        .ok_or_else(|| ApiError::NotFound("Mood not found".into()))?;
    let mut songs: Vec<MusicTrack> = indices.iter().map(|&i| cat.tracks[i].clone()).collect();
    annotate_slice(db, user_id, &mut songs)?;

    // Albums and artists of these songs first, then others, so that every mood has full shelves.
    let mut albums: Vec<MusicAlbumSummary> = Vec::new();
    let mut artists: Vec<MusicArtistSummary> = Vec::new();
    let of_songs = |a: &MusicAlbumSummary| {
        songs
            .iter()
            .any(|t| t.album.as_ref().and_then(|r| r.id.as_deref()) == Some(a.id.as_str()))
    };
    let by_song = |a: &MusicArtistSummary| {
        songs
            .iter()
            .flat_map(|t| &t.artists)
            .any(|r| r.id.as_deref() == Some(a.id.as_str()))
    };
    albums.extend(cat.albums.iter().filter(|a| of_songs(a)).cloned());
    albums.extend(cat.albums.iter().filter(|a| !of_songs(a)).cloned());
    albums.truncate(10);
    artists.extend(cat.artists.iter().filter(|a| by_song(a)).cloned());
    artists.extend(cat.artists.iter().filter(|a| !by_song(a)).cloned());
    artists.truncate(9);
    annotate_albums(db, user_id, &mut albums)?;
    annotate_artists(db, user_id, &mut artists)?;

    Ok(MusicShelfPage {
        title: Some(title.clone()),
        shelves: vec![
            MusicShelf {
                id: format!("mood_songs_{token}"),
                title: format!("{title} Essentials"),
                subtitle: None,
                style: MusicShelfStyle::SongRows,
                items: songs.into_iter().map(MusicItem::Track).collect(),
                see_all: None,
            },
            MusicShelf {
                id: format!("mood_albums_{token}"),
                title: format!("{title} Albums"),
                subtitle: None,
                style: MusicShelfStyle::Cards,
                items: albums.into_iter().map(MusicItem::Album).collect(),
                see_all: None,
            },
            MusicShelf {
                id: format!("mood_artists_{token}"),
                title: "Artists".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Circles,
                items: artists.into_iter().map(MusicItem::Artist).collect(),
                see_all: None,
            },
        ],
        next_cursor: None,
    })
}

pub fn search(
    db: &Db,
    user_id: &str,
    q: &str,
    filter_type: Option<&str>,
) -> ApiResult<MusicSearchResponse> {
    let cat = catalog();
    let needle = music_sort_key(q);
    let matches_str = |s: &str| needle.is_empty() || music_sort_key(s).contains(&needle);

    let mut songs: Vec<MusicTrack> = cat
        .tracks
        .iter()
        .filter(|t| {
            matches_str(&t.title)
                || t.artists.iter().any(|a| matches_str(&a.name))
                || t.album.as_ref().is_some_and(|a| matches_str(&a.name))
                || t.genre.as_deref().is_some_and(matches_str)
        })
        .take(25)
        .cloned()
        .collect();
    annotate_slice(db, user_id, &mut songs)?;

    let mut albums: Vec<MusicAlbumSummary> = cat
        .albums
        .iter()
        .filter(|a| matches_str(&a.title) || a.artists.iter().any(|ar| matches_str(&ar.name)))
        .take(12)
        .cloned()
        .collect();
    annotate_albums(db, user_id, &mut albums)?;

    let mut artists: Vec<MusicArtistSummary> = cat
        .artists
        .iter()
        .filter(|a| a.id != "art_various" && matches_str(&a.name))
        .take(10)
        .cloned()
        .collect();
    annotate_artists(db, user_id, &mut artists)?;

    let playlists: Vec<MusicPlaylistSummary> = playlists(db, user_id)?
        .into_iter()
        .filter(|p| matches_str(&p.title) || matches_str(&p.description))
        .collect();

    let mut videos: Vec<MusicTrack> = songs
        .iter()
        .filter(|t| t.music_video_id.is_some())
        .cloned()
        .map(|mut t| {
            t.is_video = true;
            t
        })
        .collect();
    if videos.is_empty() && needle.is_empty() {
        videos = cat
            .tracks
            .iter()
            .filter(|t| t.music_video_id.is_some())
            .cloned()
            .map(|mut t| {
                t.is_video = true;
                t
            })
            .collect();
    }

    let top = artists
        .first()
        .cloned()
        .map(MusicItem::Artist)
        .or_else(|| albums.first().cloned().map(MusicItem::Album))
        .or_else(|| songs.first().cloned().map(MusicItem::Track));

    let mut resp = MusicSearchResponse {
        query: q.to_string(),
        top,
        songs,
        albums,
        artists,
        playlists,
        videos,
        next_cursor: None,
    };
    if let Some(ft) = filter_type.map(|s| s.trim().to_ascii_lowercase()) {
        match ft.as_str() {
            "songs" => {
                resp.albums.clear();
                resp.artists.clear();
                resp.playlists.clear();
                resp.videos.clear();
            }
            "albums" => {
                resp.songs.clear();
                resp.artists.clear();
                resp.playlists.clear();
                resp.videos.clear();
            }
            "artists" => {
                resp.songs.clear();
                resp.albums.clear();
                resp.playlists.clear();
                resp.videos.clear();
            }
            "playlists" => {
                resp.songs.clear();
                resp.albums.clear();
                resp.artists.clear();
                resp.videos.clear();
            }
            "videos" => {
                resp.songs.clear();
                resp.albums.clear();
                resp.artists.clear();
                resp.playlists.clear();
            }
            _ => {}
        }
    }
    Ok(resp)
}

pub fn suggestions(q: &str) -> MusicSuggestions {
    let cat = catalog();
    let needle = music_sort_key(q);
    let mut queries = Vec::new();
    let mut items = Vec::new();
    for a in &cat.artists {
        if a.id != "art_various" && (needle.is_empty() || music_sort_key(&a.name).contains(&needle))
        {
            queries.push(a.name.clone());
            if items.len() < 3 {
                items.push(MusicItem::Artist(a.clone()));
            }
        }
        if queries.len() >= 5 {
            break;
        }
    }
    for t in &cat.tracks {
        if needle.is_empty() || music_sort_key(&t.title).contains(&needle) {
            if !queries.contains(&t.title) && queries.len() < 8 {
                queries.push(t.title.clone());
            }
            if items.len() < 6 {
                items.push(MusicItem::Track(t.clone()));
            }
        }
        if items.len() >= 6 && queries.len() >= 8 {
            break;
        }
    }
    MusicSuggestions { queries, items }
}

pub fn artist_page(db: &Db, user_id: &str, id: &str) -> ApiResult<MusicArtistPage> {
    let cat = catalog();
    let spec = ARTISTS
        .iter()
        .find(|a| a.id == id)
        .ok_or_else(|| ApiError::NotFound("Artist not found".into()))?;
    let mut artist = cat
        .artists
        .iter()
        .find(|a| a.id == id)
        .cloned()
        .ok_or_else(|| ApiError::NotFound("Artist not found".into()))?;
    annotate_artists(db, user_id, std::slice::from_mut(&mut artist))?;

    let mut top_songs: Vec<MusicTrack> = cat
        .tracks
        .iter()
        .filter(|t| t.artists.iter().any(|a| a.id.as_deref() == Some(id)))
        .take(8)
        .cloned()
        .collect();
    annotate_slice(db, user_id, &mut top_songs)?;

    let mut albums: Vec<MusicAlbumSummary> = cat
        .artist_albums
        .get(id)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|i| cat.albums[i].clone())
        .collect();
    annotate_albums(db, user_id, &mut albums)?;

    let mut similar: Vec<MusicArtistSummary> = cat
        .artists
        .iter()
        .filter(|a| a.id != id && a.id != "art_various")
        .take(6)
        .cloned()
        .collect();
    annotate_artists(db, user_id, &mut similar)?;

    let mut shelves = Vec::new();
    if !top_songs.is_empty() {
        shelves.push(MusicShelf {
            id: format!("artist_{id}_songs"),
            title: "Top Songs".to_string(),
            subtitle: None,
            style: MusicShelfStyle::SongRows,
            items: top_songs.into_iter().map(MusicItem::Track).collect(),
            see_all: Some(MusicSectionToken(format!("songs:{id}"))),
        });
    }
    if !albums.is_empty() {
        shelves.push(MusicShelf {
            id: format!("artist_{id}_albums"),
            title: "Albums & Releases".to_string(),
            subtitle: None,
            style: MusicShelfStyle::Cards,
            items: albums.into_iter().map(MusicItem::Album).collect(),
            see_all: Some(MusicSectionToken(format!("albums:{id}"))),
        });
    }
    shelves.push(MusicShelf {
        id: format!("artist_{id}_similar"),
        title: "Similar Artists".to_string(),
        subtitle: None,
        style: MusicShelfStyle::Circles,
        items: similar.into_iter().map(MusicItem::Artist).collect(),
        see_all: None,
    });

    Ok(MusicArtistPage {
        artist: artist.clone(),
        banner: artist.art,
        listeners_text: Some(spec.listeners.to_string()),
        bio: Some(spec.bio.to_string()),
        shelves,
        radio_seed: Some(format!("artist:{id}")),
    })
}

pub fn artist_section(
    db: &Db,
    user_id: &str,
    id: &str,
    token: Option<&str>,
) -> ApiResult<MusicShelfPage> {
    let page = artist_page(db, user_id, id)?;
    let shelf = if let Some(tok) = token {
        page.shelves
            .into_iter()
            .find(|s| s.see_all.as_ref().is_some_and(|t| t.as_str() == tok))
            .into_iter()
            .collect()
    } else {
        page.shelves
    };
    Ok(MusicShelfPage {
        title: Some(page.artist.name),
        shelves: shelf,
        next_cursor: None,
    })
}

pub fn album_page(db: &Db, user_id: &str, id: &str) -> ApiResult<MusicAlbumPage> {
    let cat = catalog();
    let spec = ALBUMS
        .iter()
        .find(|a| a.id == id)
        .ok_or_else(|| ApiError::NotFound("Album not found".into()))?;
    let mut album = cat
        .albums
        .iter()
        .find(|a| a.id == id)
        .cloned()
        .ok_or_else(|| ApiError::NotFound("Album not found".into()))?;
    annotate_albums(db, user_id, std::slice::from_mut(&mut album))?;

    let mut tracks: Vec<MusicTrack> = cat
        .album_tracks
        .get(id)
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|i| cat.tracks[i].clone())
        .collect();
    annotate_slice(db, user_id, &mut tracks)?;
    tracks.sort_by(cmp_album_track_order);

    let total_ms: u64 = tracks.iter().filter_map(|t| t.duration_ms).sum();
    let artist_id = album.artists.first().and_then(|a| a.id.as_deref());
    let mut more_by_artist: Vec<MusicAlbumSummary> = artist_id
        .and_then(|aid| cat.artist_albums.get(aid))
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .map(|i| cat.albums[i].clone())
        .filter(|a| a.id != id)
        .collect();
    annotate_albums(db, user_id, &mut more_by_artist)?;

    let in_lib_count = tracks.iter().filter(|t| t.state.in_library).count();
    let complete_available = in_lib_count > 0 && in_lib_count < tracks.len();

    Ok(MusicAlbumPage {
        album,
        tracks,
        description: Some(spec.description.to_string()),
        duration_ms: Some(total_ms),
        audio_playlist_id: Some(format!("OLAK5uy_demo_{id}")),
        other_versions: Vec::new(),
        more_by_artist,
        complete_available,
    })
}

pub fn ytm_playlist(db: &Db, user_id: &str, id: &str) -> ApiResult<MusicPlaylistPage> {
    let cat = catalog();
    let mut tracks: Vec<MusicTrack> = cat.tracks.iter().take(12).cloned().collect();
    annotate_slice(db, user_id, &mut tracks)?;
    let duration_ms: u64 = tracks.iter().filter_map(|t| t.duration_ms).sum();
    let items: Vec<MusicPlaylistItem> = tracks
        .into_iter()
        .enumerate()
        .map(|(i, track)| MusicPlaylistItem {
            item_id: format!("ytm_{id}_{i}"),
            track,
            added_by: None,
            added_at: None,
        })
        .collect();
    Ok(MusicPlaylistPage {
        playlist: MusicPlaylistSummary {
            id: id.to_string(),
            source: MusicPlaylistSource::Ytm,
            kind: MusicPlaylistKind::User,
            title: "Editorial Midnight Mix".to_string(),
            description: "Curated YouTube Music playlist fixture.".to_string(),
            owner: Some("YouTube Music".to_string()),
            art: Some(demo_art("playlist", id)),
            cover_arts: Vec::new(),
            track_count: items.len() as u32,
            duration_ms: Some(duration_ms),
            folder_id: None,
            pinned: false,
            collaborative: false,
            can_edit: false,
            is_owner: false,
            revision: 1,
            updated_at: None,
        },
        items,
        next_cursor: None,
        rules: None,
    })
}

pub fn track_radio(
    db: &Db,
    user_id: &str,
    track_ref: &str,
    cursor: Option<&str>,
) -> ApiResult<MusicRadioPage> {
    let cat = catalog();
    let seed = lookup_track_idx(track_ref).unwrap_or(0);
    let page_no = cursor
        .and_then(|c| c.strip_prefix('p'))
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or(0);
    let mut tracks: Vec<MusicTrack> = (0..20)
        .map(|i| {
            let idx = (seed + 1 + page_no * 20 + i * 3) % cat.tracks.len();
            cat.tracks[idx].clone()
        })
        .collect();
    annotate_slice(db, user_id, &mut tracks)?;
    Ok(MusicRadioPage {
        tracks,
        next_cursor: Some(format!("p{}", page_no + 1)),
    })
}

pub fn track(db: &Db, user_id: &str, track_ref: &str) -> ApiResult<MusicTrack> {
    let idx =
        lookup_track_idx(track_ref).ok_or_else(|| ApiError::NotFound("Track not found".into()))?;
    let mut track = catalog().tracks[idx].clone();
    annotate_slice(db, user_id, std::slice::from_mut(&mut track))?;
    Ok(track)
}

pub fn track_related(db: &Db, user_id: &str, track_ref: &str) -> ApiResult<MusicShelfPage> {
    let radio = track_radio(db, user_id, track_ref, None)?;
    let cat = catalog();
    let mut albums: Vec<MusicAlbumSummary> = cat.albums.iter().take(6).cloned().collect();
    annotate_albums(db, user_id, &mut albums)?;
    Ok(MusicShelfPage {
        title: Some("Related".to_string()),
        shelves: vec![
            MusicShelf {
                id: "related_songs".to_string(),
                title: "You Might Also Like".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SongRows,
                items: radio
                    .tracks
                    .into_iter()
                    .take(8)
                    .map(MusicItem::Track)
                    .collect(),
                see_all: None,
            },
            MusicShelf {
                id: "related_albums".to_string(),
                title: "Recommended Albums".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Cards,
                items: albums.into_iter().map(MusicItem::Album).collect(),
                see_all: None,
            },
        ],
        next_cursor: None,
    })
}

pub fn track_lyrics(track_ref: &str) -> ApiResult<MusicLyrics> {
    let idx =
        lookup_track_idx(track_ref).ok_or_else(|| ApiError::NotFound("Track not found".into()))?;
    let seq = idx + 1;

    // Synced lyrics on 10 tracks (1..=10)
    if seq <= 10 {
        let cues = [
            (
                0u64,
                3_500u64,
                "City lights hum low against the harbor glass",
            ),
            (
                3_500,
                7_000,
                "Radio towers blinking as the midnight ferries pass",
            ),
            (
                7_000,
                10_500,
                "Hold the frequency steady while the tide rolls in",
            ),
            (
                10_500,
                14_000,
                "Every quiet echo tells us where we have been",
            ),
            (
                14_000,
                17_500,
                "Tape reels turning slowly in the studio glow",
            ),
            (
                17_500,
                21_000,
                "Chords drift out across the water, steady and slow",
            ),
            (
                21_000,
                24_500,
                "Keep the signal burning till the morning arrives",
            ),
            (
                24_500,
                28_000,
                "Lost inside the chorus where the night comes alive",
            ),
        ];
        return Ok(MusicLyrics {
            synced: true,
            lines: cues
                .into_iter()
                .map(|(s, e, text)| MusicLyricLine {
                    start_ms: Some(s),
                    end_ms: Some(e),
                    text: text.to_string(),
                })
                .collect(),
            source: Some("Source: Demo Synced Lyrics".to_string()),
        });
    }

    // Plain lyrics on 6 tracks (11..=16)
    if seq <= 16 {
        let lines = [
            "Drifting past the pier in amber light",
            "Warm analog chords through the rain tonight",
            "No map on the dashboard, just the open coast",
            "Spinning the records that we love the most",
        ];
        return Ok(MusicLyrics {
            synced: false,
            lines: lines
                .into_iter()
                .map(|text| MusicLyricLine {
                    start_ms: None,
                    end_ms: None,
                    text: text.to_string(),
                })
                .collect(),
            source: Some("Source: Demo Plain Lyrics".to_string()),
        });
    }

    // Instrumental / no lyrics on the rest (including 17, 18, ...)
    Ok(MusicLyrics {
        synced: false,
        lines: Vec::new(),
        source: None,
    })
}

pub fn track_credits(track_ref: &str) -> ApiResult<MusicCredits> {
    let idx =
        lookup_track_idx(track_ref).ok_or_else(|| ApiError::NotFound("Track not found".into()))?;
    let trk = &catalog().tracks[idx];
    let artist = trk.artist_display();
    let composer = trk
        .composer
        .clone()
        .unwrap_or_else(|| "M. Vance".to_string());
    let producer = COMPOSERS[(idx + 3) % COMPOSERS.len()].to_string();
    Ok(MusicCredits {
        sections: vec![
            MusicCreditSection {
                role: "Performed by".to_string(),
                names: vec![artist],
            },
            MusicCreditSection {
                role: "Written by".to_string(),
                names: vec![composer],
            },
            MusicCreditSection {
                role: "Produced by".to_string(),
                names: vec![producer, "North Coast Analog".to_string()],
            },
        ],
        label: Some("Signal House Records (Demo)".to_string()),
    })
}

pub fn resolve_url(url: &str) -> ApiResult<MusicResolveResponse> {
    let trimmed = url.trim();
    if let Some(vid) = trimmed
        .split("v=")
        .nth(1)
        .map(|s| s.split('&').next().unwrap_or(""))
        .filter(|s| !s.is_empty())
    {
        return Ok(MusicResolveResponse {
            path: format!("/music/track/yt:{vid}"),
            kind: "track".to_string(),
            id: format!("yt:{vid}"),
        });
    }
    if let Some(alb) = ALBUMS.iter().find(|a| trimmed.contains(a.id)) {
        return Ok(MusicResolveResponse {
            path: format!("/music/album/{}", alb.id),
            kind: "album".to_string(),
            id: alb.id.to_string(),
        });
    }
    Ok(MusicResolveResponse {
        path: "/music/album/alb_01".to_string(),
        kind: "album".to_string(),
        id: "alb_01".to_string(),
    })
}

pub fn play_track(track_ref: &str) -> ApiResult<MusicPlayback> {
    let idx =
        lookup_track_idx(track_ref).ok_or_else(|| ApiError::NotFound("Track not found".into()))?;
    let cat = catalog();
    let trk = &cat.tracks[idx];
    if trk.state.unavailable {
        return Err(ApiError::with_code(
            StatusCode::GONE,
            "track_unavailable",
            "This track is currently unavailable; try Find Replacement",
        ));
    }
    let clip = &DEMO_CLIPS[cat.track_clip[idx]];
    let expires_at =
        (Utc::now() + ChronoDuration::hours(6)).to_rfc3339_opts(SecondsFormat::Millis, true);
    Ok(MusicPlayback {
        track_ref: trk.track_ref.clone(),
        video_id: trk
            .video_id
            .clone()
            .unwrap_or_else(|| format!("mdmAtv{:05}", idx + 1)),
        music_video_id: trk.music_video_id.clone(),
        url: demo_audio_url(clip.id),
        mime: "audio/mp4".to_string(),
        duration_ms: clip.duration_ms,
        loudness_centi_db: Some(clip.loudness_centi_db),
        expires_at,
        cached: false,
        is_video_audio: false,
    })
}

pub fn queue_state(db: &Db, user_id: &str) -> ApiResult<MusicQueueState> {
    let conn = db.conn()?;
    let raw: Option<String> = conn
        .query_row(
            "SELECT queue_json FROM music_queue_state WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()?;
    let mut state: MusicQueueState = raw
        .and_then(|j| serde_json::from_str(&j).ok())
        .unwrap_or_default();
    let mut tracks: Vec<MusicTrack> = state.items.iter().map(|e| e.track.clone()).collect();
    store::annotate(&conn, user_id, &mut tracks)?;
    for (entry, track) in state.items.iter_mut().zip(tracks) {
        entry.track = track;
    }
    Ok(state)
}

fn build_buckets_sorted(labels: &[String]) -> Vec<(String, u32)> {
    let mut counts: BTreeMap<&'static str, u32> = BTreeMap::new();
    for label in labels {
        *counts.entry(music_label_bucket(label)).or_insert(0) += 1;
    }
    let hash = counts.remove("#");
    let mut out: Vec<(String, u32)> = counts
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    if let Some(c) = hash {
        out.push(("#".to_string(), c));
    }
    out
}

pub fn library_songs(
    db: &Db,
    user_id: &str,
    q: &MusicLibraryQuery,
) -> ApiResult<MusicLibraryPage<MusicTrack>> {
    let conn = db.conn()?;
    let cat = catalog();
    let mut stmt = conn.prepare(
        "SELECT track_id, added_at FROM music_library_tracks WHERE user_id = ?1 ORDER BY added_at DESC",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let mut tracks: Vec<MusicTrack> = rows
        .into_iter()
        .filter_map(|(tid, added)| {
            let idx = *cat.track_by_ref.get(&tid)?;
            let mut t = cat.tracks[idx].clone();
            t.added_at = Some(added);
            Some(t)
        })
        .collect();
    store::annotate(&conn, user_id, &mut tracks)?;

    if let Some(needle_raw) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let needle = music_sort_key(needle_raw);
        tracks.retain(|t| {
            music_sort_key(&t.title).contains(&needle)
                || t.artists
                    .iter()
                    .any(|a| music_sort_key(&a.name).contains(&needle))
        });
    }
    if q.favorite.as_deref() == Some("1") || q.favorite.as_deref() == Some("true") {
        tracks.retain(|t| t.state.favorite);
    }
    if let Some(genre) = q.genre.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        tracks.retain(|t| {
            t.genre
                .as_deref()
                .is_some_and(|g| g.eq_ignore_ascii_case(genre))
        });
    }

    let labels: Vec<String> = tracks.iter().map(|t| t.title.clone()).collect();
    let buckets = build_buckets_sorted(&labels);

    if let Some(bucket) = q.bucket.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let want = bucket.to_ascii_uppercase();
        tracks.retain(|t| music_label_bucket(&t.title) == want);
    }

    let sort = q
        .sort
        .as_deref()
        .map(MusicSort::parse)
        .unwrap_or(MusicSort::Title);
    let desc = q.dir.as_deref().map(SortDir::parse) == Some(SortDir::Desc);
    tracks.sort_by(|a, b| {
        let ord = match sort {
            MusicSort::Title => {
                cmp_music_sort_keys(&music_sort_key(&a.title), &music_sort_key(&b.title))
            }
            MusicSort::Artist => cmp_music_sort_keys(
                &music_sort_key(&a.artist_display()),
                &music_sort_key(&b.artist_display()),
            ),
            MusicSort::Album => cmp_music_sort_keys(
                &music_sort_key(a.album.as_ref().map(|x| x.name.as_str()).unwrap_or("")),
                &music_sort_key(b.album.as_ref().map(|x| x.name.as_str()).unwrap_or("")),
            ),
            MusicSort::Year => a.year.cmp(&b.year),
            MusicSort::RecentlyAdded => a.added_at.cmp(&b.added_at),
            MusicSort::RecentlyPlayed => a.last_played_at.cmp(&b.last_played_at),
            MusicSort::Plays => a.play_count.cmp(&b.play_count),
            MusicSort::Rating => a.state.rating.cmp(&b.state.rating),
            MusicSort::Duration => a.duration_ms.cmp(&b.duration_ms),
        };
        if desc {
            ord.reverse()
        } else {
            ord
        }
    });

    let total = tracks.len() as u64;
    Ok(MusicLibraryPage {
        items: tracks,
        total,
        buckets,
        next_cursor: None,
    })
}

pub fn library_albums(
    db: &Db,
    user_id: &str,
    q: &MusicLibraryQuery,
    compilations_only: bool,
) -> ApiResult<MusicLibraryPage<MusicAlbumSummary>> {
    let conn = db.conn()?;
    let cat = catalog();
    let mut stmt = conn.prepare(
        "SELECT album_id FROM music_library_albums WHERE user_id = ?1 ORDER BY added_at DESC",
    )?;
    let ids: HashSet<String> = stmt
        .query_map(params![user_id], |r| r.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;

    let mut albums: Vec<MusicAlbumSummary> = cat
        .albums
        .iter()
        .filter(|a| ids.contains(&a.id))
        .filter(|a| {
            if compilations_only {
                a.kind == MusicAlbumKind::Compilation
            } else {
                true
            }
        })
        .cloned()
        .collect();
    annotate_albums(db, user_id, &mut albums)?;

    if let Some(needle_raw) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let needle = music_sort_key(needle_raw);
        albums.retain(|a| {
            music_sort_key(&a.title).contains(&needle)
                || a.artists
                    .iter()
                    .any(|ar| music_sort_key(&ar.name).contains(&needle))
        });
    }
    let labels: Vec<String> = albums.iter().map(|a| a.title.clone()).collect();
    let buckets = build_buckets_sorted(&labels);

    albums
        .sort_by(|a, b| cmp_music_sort_keys(&music_sort_key(&a.title), &music_sort_key(&b.title)));
    let total = albums.len() as u64;
    Ok(MusicLibraryPage {
        items: albums,
        total,
        buckets,
        next_cursor: None,
    })
}

pub fn library_artists(
    db: &Db,
    user_id: &str,
    q: &MusicLibraryQuery,
) -> ApiResult<MusicLibraryPage<MusicArtistSummary>> {
    let conn = db.conn()?;
    let cat = catalog();
    let mut stmt =
        conn.prepare("SELECT artist_id FROM music_library_artists WHERE user_id = ?1")?;
    let ids: HashSet<String> = stmt
        .query_map(params![user_id], |r| r.get::<_, String>(0))?
        .collect::<Result<HashSet<_>, _>>()?;

    // Compilations ("Various Artists") stay out of Artists.
    let mut artists: Vec<MusicArtistSummary> = cat
        .artists
        .iter()
        .filter(|a| a.id != "art_various" && ids.contains(&a.id))
        .cloned()
        .collect();
    annotate_artists(db, user_id, &mut artists)?;

    if let Some(needle_raw) = q.q.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let needle = music_sort_key(needle_raw);
        artists.retain(|a| music_sort_key(&a.name).contains(&needle));
    }

    let labels: Vec<String> = artists.iter().map(|a| a.name.clone()).collect();
    let buckets = build_buckets_sorted(&labels);
    artists.sort_by(|a, b| cmp_music_sort_keys(&music_sort_key(&a.name), &music_sort_key(&b.name)));
    let total = artists.len() as u64;
    Ok(MusicLibraryPage {
        items: artists,
        total,
        buckets,
        next_cursor: None,
    })
}

pub fn library_genres(db: &Db, user_id: &str) -> ApiResult<MusicLibraryPage<MusicGenreSummary>> {
    let songs = library_songs(db, user_id, &MusicLibraryQuery::default())?;
    let mut map: BTreeMap<String, (u32, HashSet<String>, Option<MusicArt>)> = BTreeMap::new();
    for t in &songs.items {
        let genre = t.genre.clone().unwrap_or_else(|| "Other".to_string());
        let entry = map
            .entry(genre)
            .or_insert_with(|| (0, HashSet::new(), None));
        entry.0 += 1;
        if let Some(aid) = t.album.as_ref().and_then(|a| a.id.clone()) {
            entry.1.insert(aid);
        }
        if entry.2.is_none() {
            entry.2 = t.art.clone();
        }
    }
    let items: Vec<MusicGenreSummary> = map
        .into_iter()
        .map(|(name, (track_count, albs, art))| MusicGenreSummary {
            name,
            track_count,
            album_count: albs.len() as u32,
            art,
        })
        .collect();
    let total = items.len() as u64;
    Ok(MusicLibraryPage {
        items,
        total,
        buckets: Vec::new(),
        next_cursor: None,
    })
}

pub fn library_composers(
    db: &Db,
    user_id: &str,
) -> ApiResult<MusicLibraryPage<MusicComposerSummary>> {
    let songs = library_songs(db, user_id, &MusicLibraryQuery::default())?;
    let mut map: BTreeMap<String, (u32, Option<MusicArt>)> = BTreeMap::new();
    for t in &songs.items {
        if let Some(ref c) = t.composer {
            let entry = map.entry(c.clone()).or_insert((0, None));
            entry.0 += 1;
            if entry.1.is_none() {
                entry.1 = t.art.clone();
            }
        }
    }
    let items: Vec<MusicComposerSummary> = map
        .into_iter()
        .map(|(name, (track_count, art))| MusicComposerSummary {
            name,
            track_count,
            art,
        })
        .collect();
    let total = items.len() as u64;
    Ok(MusicLibraryPage {
        items,
        total,
        buckets: Vec::new(),
        next_cursor: None,
    })
}

pub fn library_recent(db: &Db, user_id: &str) -> ApiResult<MusicShelfPage> {
    let albums = library_albums(db, user_id, &MusicLibraryQuery::default(), false)?;
    let songs = library_songs(
        db,
        user_id,
        &MusicLibraryQuery {
            sort: Some("recently_added".to_string()),
            dir: Some("desc".to_string()),
            ..Default::default()
        },
    )?;
    Ok(MusicShelfPage {
        title: Some("Recently Added".to_string()),
        shelves: vec![
            MusicShelf {
                id: "lib_recent_albums".to_string(),
                title: "Recently Added Albums".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SquareGrid,
                items: albums
                    .items
                    .into_iter()
                    .take(8)
                    .map(MusicItem::Album)
                    .collect(),
                see_all: None,
            },
            MusicShelf {
                id: "lib_recent_songs".to_string(),
                title: "Recently Added Songs".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SongRows,
                items: songs
                    .items
                    .into_iter()
                    .take(12)
                    .map(MusicItem::Track)
                    .collect(),
                see_all: None,
            },
        ],
        next_cursor: None,
    })
}

pub fn library_search(db: &Db, user_id: &str, q: &str) -> ApiResult<MusicLibrarySearchResponse> {
    let lq = MusicLibraryQuery {
        q: Some(q.to_string()),
        ..Default::default()
    };
    let songs = library_songs(db, user_id, &lq)?.items;
    let albums = library_albums(db, user_id, &lq, false)?.items;
    let artists = library_artists(db, user_id, &lq)?.items;
    let needle = music_sort_key(q);
    let pls = playlists(db, user_id)?
        .into_iter()
        .filter(|p| needle.is_empty() || music_sort_key(&p.title).contains(&needle))
        .collect();
    Ok(MusicLibrarySearchResponse {
        query: q.to_string(),
        songs,
        albums,
        artists,
        playlists: pls,
    })
}

pub fn library_album_detail(db: &Db, user_id: &str, id: &str) -> ApiResult<MusicAlbumPage> {
    let mut page = album_page(db, user_id, id)?;
    let total = page.tracks.len();
    page.tracks.retain(|t| t.state.in_library);
    page.complete_available = page.tracks.len() < total;
    Ok(page)
}

pub fn library_artist_detail(db: &Db, user_id: &str, id: &str) -> ApiResult<MusicArtistPage> {
    artist_page(db, user_id, id)
}

pub fn library_export(db: &Db, user_id: &str) -> ApiResult<MusicLibraryExportPayload> {
    let songs = library_songs(db, user_id, &MusicLibraryQuery::default())?.items;
    let albums = library_albums(db, user_id, &MusicLibraryQuery::default(), false)?.items;
    let artists = library_artists(db, user_id, &MusicLibraryQuery::default())?.items;
    let pl_summaries = playlists(db, user_id)?;
    let mut full_pls = Vec::with_capacity(pl_summaries.len());
    for p in pl_summaries {
        if let Ok(detail) = playlist_detail(db, user_id, &p.id) {
            full_pls.push(detail);
        }
    }
    Ok(MusicLibraryExportPayload {
        schema_version: 1,
        exported_at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        songs,
        albums,
        artists,
        playlists: full_pls,
        folders: folders(db, user_id)?,
        pins: pins(db, user_id)?,
        prefs: prefs(db, user_id)?.prefs,
    })
}

pub fn playlists(db: &Db, user_id: &str) -> ApiResult<Vec<MusicPlaylistSummary>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare(
        "SELECT p.id, p.user_id, p.kind, p.title, p.description, p.art_url, p.folder_id,
                p.collaborative, p.revision, p.updated_at, u.display_name,
                (SELECT COUNT(*) FROM music_playlist_items i WHERE i.playlist_id = p.id) AS cnt,
                EXISTS(SELECT 1 FROM music_pins mp WHERE mp.user_id = ?1 AND mp.kind = 'playlist' AND mp.target_id = p.id) AS pinned
         FROM music_playlists p
         JOIN users u ON u.id = p.user_id
         WHERE p.user_id = ?1
            OR EXISTS(SELECT 1 FROM music_playlist_members m WHERE m.playlist_id = p.id AND m.user_id = ?1)
         ORDER BY pinned DESC, p.updated_at DESC",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        let id: String = r.get(0)?;
        let owner_id: String = r.get(1)?;
        let kind: String = r.get(2)?;
        let title: String = r.get(3)?;
        let description: String = r.get(4)?;
        let art_url: Option<String> = r.get(5)?;
        let folder_id: Option<String> = r.get(6)?;
        let collaborative: i64 = r.get(7)?;
        let revision: i64 = r.get(8)?;
        let updated_at: Option<String> = r.get(9)?;
        let owner_name: String = r.get(10)?;
        let cnt: i64 = r.get(11)?;
        let pinned: i64 = r.get(12)?;
        Ok(MusicPlaylistSummary {
            id: id.clone(),
            source: MusicPlaylistSource::Local,
            kind: MusicPlaylistKind::parse(&kind),
            title,
            description,
            owner: Some(owner_name),
            art: art_url.map(demo_art_at),
            cover_arts: Vec::new(),
            track_count: cnt.max(0) as u32,
            duration_ms: None,
            folder_id,
            pinned: pinned != 0,
            collaborative: collaborative != 0,
            can_edit: owner_id == user_id || collaborative != 0,
            is_owner: owner_id == user_id,
            revision,
            updated_at,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn playlist_detail(db: &Db, user_id: &str, id: &str) -> ApiResult<MusicPlaylistPage> {
    let list = playlists(db, user_id)?;
    let mut summary = list
        .into_iter()
        .find(|p| p.id == id)
        .ok_or_else(|| ApiError::NotFound("Playlist not found".into()))?;
    let conn = db.conn()?;
    let rules_json: Option<String> = conn
        .query_row(
            "SELECT rules_json FROM music_playlists WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let rules = rules_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<MusicSmartRules>(j).ok());

    let items = if summary.kind == MusicPlaylistKind::Smart {
        let favs = library_songs(
            db,
            user_id,
            &MusicLibraryQuery {
                favorite: Some("1".to_string()),
                ..Default::default()
            },
        )?;
        favs.items
            .into_iter()
            .enumerate()
            .map(|(i, track)| MusicPlaylistItem {
                item_id: format!("smart_{id}_{i}"),
                track,
                added_by: None,
                added_at: None,
            })
            .collect::<Vec<_>>()
    } else {
        let cat = catalog();
        let mut stmt = conn.prepare(
            "SELECT i.id, i.track_id, i.added_at, u.id, u.username, u.display_name, u.is_admin
             FROM music_playlist_items i
             LEFT JOIN users u ON u.id = i.added_by
             WHERE i.playlist_id = ?1
             ORDER BY i.sort_key ASC, i.id ASC",
        )?;
        let raw_items: Vec<(String, String, Option<String>, Option<UserSummary>)> = stmt
            .query_map(params![id], |r| {
                let added_by = match r.get::<_, Option<String>>(3)? {
                    Some(uid) => Some(UserSummary {
                        id: uid,
                        username: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
                        display_name: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                        is_admin: r.get::<_, Option<i64>>(6)?.unwrap_or(0) != 0,
                        has_avatar: false,
                        avatar_url: None,
                    }),
                    None => None,
                };
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    added_by,
                ))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        let mut tracks: Vec<MusicTrack> = raw_items
            .iter()
            .filter_map(|(_, tid, _, _)| cat.track_by_ref.get(tid).map(|&i| cat.tracks[i].clone()))
            .collect();
        store::annotate(&conn, user_id, &mut tracks)?;
        raw_items
            .into_iter()
            .zip(tracks)
            .map(
                |((item_id, _, added_at, added_by), track)| MusicPlaylistItem {
                    item_id,
                    track,
                    added_by,
                    added_at,
                },
            )
            .collect()
    };

    summary.track_count = items.len() as u32;
    summary.duration_ms = Some(items.iter().filter_map(|i| i.track.duration_ms).sum());
    Ok(MusicPlaylistPage {
        playlist: summary,
        items,
        next_cursor: None,
        rules,
    })
}

pub fn folders(db: &Db, user_id: &str) -> ApiResult<Vec<MusicPlaylistFolder>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare(
        "SELECT f.id, f.parent_id, f.title, f.sort_key,
                (SELECT COUNT(*) FROM music_playlists p WHERE p.folder_id = f.id) AS cnt
         FROM music_playlist_folders f
         WHERE f.user_id = ?1
         ORDER BY f.sort_key ASC, f.title ASC",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        Ok(MusicPlaylistFolder {
            id: r.get(0)?,
            parent_id: r.get(1)?,
            title: r.get(2)?,
            sort_key: r.get(3)?,
            playlist_count: r.get::<_, i64>(4)?.max(0) as u32,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn pins(db: &Db, user_id: &str) -> ApiResult<Vec<MusicPin>> {
    let conn = db.conn()?;
    let cat = catalog();
    let mut stmt = conn.prepare(
        "SELECT kind, target_id, sort_key FROM music_pins WHERE user_id = ?1 ORDER BY sort_key ASC",
    )?;
    let rows: Vec<(String, String, i64)> = stmt
        .query_map(params![user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut out = Vec::with_capacity(rows.len());
    for (kind_s, target_id, sort_key) in rows {
        let Some(kind) = MusicPinKind::parse(&kind_s) else {
            continue;
        };
        let (title, subtitle, art) = match kind {
            MusicPinKind::Album => cat
                .albums
                .iter()
                .find(|a| a.id == target_id)
                .map(|a| {
                    (
                        a.title.clone(),
                        a.artists.first().map(|x| x.name.clone()),
                        a.art.clone(),
                    )
                })
                .unwrap_or_else(|| (target_id.clone(), None, None)),
            MusicPinKind::Artist => cat
                .artists
                .iter()
                .find(|a| a.id == target_id)
                .map(|a| (a.name.clone(), a.subtitle.clone(), a.art.clone()))
                .unwrap_or_else(|| (target_id.clone(), None, None)),
            MusicPinKind::Track => cat
                .track_by_ref
                .get(&target_id)
                .map(|&i| {
                    let t = &cat.tracks[i];
                    (t.title.clone(), Some(t.artist_display()), t.art.clone())
                })
                .unwrap_or_else(|| (target_id.clone(), None, None)),
            MusicPinKind::Playlist => (
                "Pinned Playlist".to_string(),
                Some("Playlist".to_string()),
                Some(demo_art("playlist", &target_id)),
            ),
        };
        out.push(MusicPin {
            kind,
            target_id,
            title,
            subtitle,
            art,
            sort_key,
        });
    }
    Ok(out)
}

pub fn prefs(db: &Db, user_id: &str) -> ApiResult<MusicPrefsEnvelope> {
    let conn = db.conn()?;
    let row: Option<(String, i64, String)> = conn
        .query_row(
            "SELECT prefs_json, revision, updated_at FROM music_prefs WHERE user_id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match row {
        Some((json, revision, updated_at)) => Ok(MusicPrefsEnvelope {
            prefs: serde_json::from_str(&json).unwrap_or_default(),
            revision,
            updated_at: Some(updated_at),
        }),
        None => Ok(MusicPrefsEnvelope::default()),
    }
}

pub fn for_you(db: &Db, user_id: &str) -> ApiResult<MusicForYouPage> {
    let pref = prefs(db, user_id)?.prefs;
    let cat = catalog();
    let mut top_picks_albs: Vec<MusicAlbumSummary> = [0usize, 2, 6, 9, 4]
        .iter()
        .map(|&i| cat.albums[i].clone())
        .collect();
    annotate_albums(db, user_id, &mut top_picks_albs)?;

    let hist = history(db, user_id)?;
    let recently_played: Vec<MusicItem> = hist
        .items
        .into_iter()
        .take(8)
        .map(|e| MusicItem::Track(e.track))
        .collect();

    let heavy_rotation: Vec<MusicItem> = top_picks_albs
        .iter()
        .take(4)
        .cloned()
        .map(MusicItem::Album)
        .collect();

    let mixes = vec![
        MusicMix {
            slug: "favorites".to_string(),
            title: "Favorites Mix".to_string(),
            subtitle: Some("Updated weekly".to_string()),
            description: Some("The songs you come back to most.".to_string()),
            art: Some(demo_art("mix", "favorites")),
            updated_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
            track_count: 20,
        },
        MusicMix {
            slug: "heavy_rotation".to_string(),
            title: "Heavy Rotation".to_string(),
            subtitle: Some("Your current obsession".to_string()),
            description: Some("Tracks on repeat over the last month.".to_string()),
            art: Some(demo_art("mix", "heavy_rotation")),
            updated_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
            track_count: 20,
        },
        MusicMix {
            slug: "discovery".to_string(),
            title: "Discovery Mix".to_string(),
            subtitle: Some("Fresh finds".to_string()),
            description: Some("Artists adjacent to your favorite genres.".to_string()),
            art: Some(demo_art("mix", "discovery")),
            updated_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
            track_count: 20,
        },
        MusicMix {
            slug: "chill".to_string(),
            title: "Chill Mix".to_string(),
            subtitle: Some("Low-key evening".to_string()),
            description: Some("Ambient, lo-fi and acoustic calm.".to_string()),
            art: Some(demo_art("mix", "chill")),
            updated_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
            track_count: 20,
        },
    ];

    Ok(MusicForYouPage {
        onboarding_needed: !pref.onboarding_done,
        top_picks: top_picks_albs.into_iter().map(MusicItem::Album).collect(),
        recently_played,
        heavy_rotation,
        mixes,
        stations: stations(db, user_id)?,
        more_like: Vec::new(),
        friends_listening: friends_activity(db, user_id)?,
    })
}

pub fn mix_detail(db: &Db, user_id: &str, slug: &str) -> ApiResult<MusicPlaylistPage> {
    let cat = catalog();
    let (title, shift) = match slug {
        "favorites" | "favourites" => ("Favorites Mix", 0usize),
        "heavy_rotation" => ("Heavy Rotation", 5),
        "discovery" => ("Discovery Mix", 13),
        "chill" => ("Chill Mix", 21),
        "friends" => ("Friends Mix", 9),
        _ => ("Made For You Mix", 3),
    };
    let mut tracks: Vec<MusicTrack> = (0..18)
        .map(|i| cat.tracks[(shift + i * 4) % cat.tracks.len()].clone())
        .collect();
    annotate_slice(db, user_id, &mut tracks)?;
    let duration_ms: u64 = tracks.iter().filter_map(|t| t.duration_ms).sum();
    let items: Vec<MusicPlaylistItem> = tracks
        .into_iter()
        .enumerate()
        .map(|(i, track)| MusicPlaylistItem {
            item_id: format!("mix_{slug}_{i}"),
            track,
            added_by: None,
            added_at: None,
        })
        .collect();
    Ok(MusicPlaylistPage {
        playlist: MusicPlaylistSummary {
            id: format!("mix:{slug}"),
            source: MusicPlaylistSource::Local,
            kind: MusicPlaylistKind::Mix,
            title: title.to_string(),
            description: format!("Personalized {title} built from listening history."),
            owner: Some("Made for You".to_string()),
            art: Some(demo_art("mix", slug)),
            cover_arts: Vec::new(),
            track_count: items.len() as u32,
            duration_ms: Some(duration_ms),
            folder_id: None,
            pinned: false,
            collaborative: false,
            can_edit: false,
            is_owner: false,
            revision: 1,
            updated_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
        },
        items,
        next_cursor: None,
        rules: None,
    })
}

pub fn stations(db: &Db, user_id: &str) -> ApiResult<Vec<MusicStation>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare(
        "SELECT id, seed_kind, seed_id, title, art_url, created_at
         FROM music_stations WHERE user_id = ?1 ORDER BY created_at DESC",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        let art_url: Option<String> = r.get(4)?;
        Ok(MusicStation {
            id: r.get(0)?,
            seed_kind: r.get(1)?,
            seed_id: r.get(2)?,
            title: r.get(3)?,
            subtitle: Some(super::personal::stations::station_subtitle(
                &r.get::<_, String>(1)?,
            )),
            art: art_url.map(demo_art_at),
            created_at: r.get(5)?,
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn station_tracks(db: &Db, user_id: &str, id: &str) -> ApiResult<MusicRadioPage> {
    let st = stations(db, user_id)?.into_iter().find(|s| s.id == id);
    let seed = st
        .as_ref()
        .map(|s| s.seed_id.as_str())
        .unwrap_or("trk_demo_001");
    track_radio(db, user_id, seed, None)
}

/// `(id, track_id, played_at, ms_played, completed, source_kind, source_id)`
type DemoPlayRow = (
    i64,
    String,
    String,
    u64,
    bool,
    Option<String>,
    Option<String>,
);

pub fn history(db: &Db, user_id: &str) -> ApiResult<MusicPlayHistoryPage> {
    let conn = db.conn()?;
    let cat = catalog();
    let mut stmt = conn.prepare(
        "SELECT id, track_id, played_at, ms_played, completed, source_kind, source_id
         FROM music_plays WHERE user_id = ?1 ORDER BY played_at DESC LIMIT 60",
    )?;
    let rows: Vec<DemoPlayRow> = stmt
        .query_map(params![user_id], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get::<_, i64>(3)?.max(0) as u64,
                r.get::<_, i64>(4)? != 0,
                r.get(5)?,
                r.get(6)?,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let mut tracks: Vec<MusicTrack> = rows
        .iter()
        .filter_map(|(_, tid, _, _, _, _, _)| {
            cat.track_by_ref.get(tid).map(|&i| cat.tracks[i].clone())
        })
        .collect();
    store::annotate(&conn, user_id, &mut tracks)?;
    let items: Vec<MusicPlayHistoryEntry> = rows
        .into_iter()
        .zip(tracks)
        .map(
            |((id, _, played_at, ms_played, completed, source_kind, source_id), track)| {
                MusicPlayHistoryEntry {
                    id,
                    track,
                    played_at,
                    ms_played,
                    completed,
                    source_kind,
                    source_id,
                }
            },
        )
        .collect();
    Ok(MusicPlayHistoryPage {
        items,
        next_cursor: None,
    })
}

pub fn replay(db: &Db, user_id: &str, period: Option<&str>) -> ApiResult<MusicReplay> {
    let conn = db.conn()?;
    let cat = catalog();
    let current_year = Utc::now().year();
    let available_periods = vec![
        current_year.to_string(),
        (current_year - 1).to_string(),
        format!("{current_year}-{:02}", Utc::now().month()),
    ];
    let selected = period
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&available_periods[0])
        .to_string();

    let like_pat = format!("{selected}%");
    let mut stmt = conn.prepare(
        "SELECT track_id, COUNT(*) AS plays, SUM(ms_played) AS total_ms
         FROM music_plays
         WHERE user_id = ?1 AND played_at LIKE ?2
         GROUP BY track_id
         ORDER BY plays DESC, total_ms DESC",
    )?;
    let rows: Vec<(String, u64, u64)> = stmt
        .query_map(params![user_id, like_pat], |r| {
            Ok((
                r.get(0)?,
                r.get::<_, i64>(1)?.max(0) as u64,
                r.get::<_, i64>(2)?.max(0) as u64,
            ))
        })?
        .collect::<Result<Vec<_>, _>>()?;

    let total_plays: u64 = rows.iter().map(|(_, p, _)| *p).sum();
    let total_minutes: u64 = rows.iter().map(|(_, _, ms)| *ms).sum::<u64>() / 60_000;

    let mut top_songs = Vec::new();
    let mut alb_totals: HashMap<String, (u64, u64)> = HashMap::new();
    let mut art_totals: HashMap<String, (u64, u64)> = HashMap::new();
    for (tid, plays, ms) in &rows {
        let Some(&idx) = cat.track_by_ref.get(tid) else {
            continue;
        };
        let mut trk = cat.tracks[idx].clone();
        store::annotate(&conn, user_id, std::slice::from_mut(&mut trk))?;
        if top_songs.len() < 10 {
            top_songs.push(MusicReplayEntry {
                rank: (top_songs.len() + 1) as u32,
                item: trk.clone(),
                plays: *plays,
                minutes: *ms / 60_000,
            });
        }
        if let Some(aid) = trk.album.as_ref().and_then(|a| a.id.as_ref()) {
            let e = alb_totals.entry(aid.clone()).or_insert((0, 0));
            e.0 += *plays;
            e.1 += *ms;
        }
        if let Some(arid) = trk.artists.first().and_then(|a| a.id.as_ref()) {
            let e = art_totals.entry(arid.clone()).or_insert((0, 0));
            e.0 += *plays;
            e.1 += *ms;
        }
    }

    let mut alb_vec: Vec<(String, u64, u64)> = alb_totals
        .into_iter()
        .map(|(k, (p, ms))| (k, p, ms))
        .collect();
    alb_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    let top_albums: Vec<MusicReplayEntry<MusicAlbumSummary>> = alb_vec
        .into_iter()
        .take(6)
        .filter_map(|(aid, plays, ms)| {
            cat.albums
                .iter()
                .find(|a| a.id == aid)
                .cloned()
                .map(|item| (item, plays, ms))
        })
        .enumerate()
        .map(|(i, (item, plays, ms))| MusicReplayEntry {
            rank: (i + 1) as u32,
            item,
            plays,
            minutes: ms / 60_000,
        })
        .collect();

    let mut art_vec: Vec<(String, u64, u64)> = art_totals
        .into_iter()
        .map(|(k, (p, ms))| (k, p, ms))
        .collect();
    art_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| b.2.cmp(&a.2)));
    let top_artists: Vec<MusicReplayEntry<MusicArtistSummary>> = art_vec
        .into_iter()
        .take(6)
        .filter_map(|(arid, plays, ms)| {
            cat.artists
                .iter()
                .find(|a| a.id == arid)
                .cloned()
                .map(|item| (item, plays, ms))
        })
        .enumerate()
        .map(|(i, (item, plays, ms))| MusicReplayEntry {
            rank: (i + 1) as u32,
            item,
            plays,
            minutes: ms / 60_000,
        })
        .collect();

    Ok(MusicReplay {
        available_periods,
        period: selected,
        minutes: total_minutes,
        plays: total_plays,
        songs: top_songs,
        albums: top_albums,
        artists: top_artists,
        milestones: vec![
            MusicReplayMilestone {
                id: "ms_100_plays".to_string(),
                title: "100 Songs Played".to_string(),
                detail: "You crossed 100 plays this period.".to_string(),
                achieved_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
            },
            MusicReplayMilestone {
                id: "ms_10_artists".to_string(),
                title: "Genre Explorer".to_string(),
                detail: "Listened to 10+ distinct artists.".to_string(),
                achieved_at: Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
            },
        ],
    })
}

pub fn onboarding_artists(db: &Db, user_id: &str) -> ApiResult<MusicOnboardingArtistsResponse> {
    let pref = prefs(db, user_id)?.prefs;
    let cat = catalog();
    let candidates: Vec<MusicOnboardingArtist> = cat
        .artists
        .iter()
        .filter(|a| a.id != "art_various")
        .map(|a| {
            let from_tube = a.id == "UCmcDemoSynthGarden00005";
            MusicOnboardingArtist {
                artist: a.clone(),
                from_tube_subscription: from_tube,
                preselected: from_tube,
            }
        })
        .collect();
    Ok(MusicOnboardingArtistsResponse {
        already_done: pref.onboarding_done,
        candidates,
    })
}

pub fn playlist_members(db: &Db, _user_id: &str, id: &str) -> ApiResult<Vec<MusicPlaylistMember>> {
    let conn = db.conn()?;
    let mut stmt = conn.prepare(
        "SELECT m.role, m.joined_at, u.id, u.username, u.display_name, u.is_admin
         FROM music_playlist_members m
         JOIN users u ON u.id = m.user_id
         WHERE m.playlist_id = ?1
         ORDER BY m.joined_at ASC",
    )?;
    let rows = stmt.query_map(params![id], |r| {
        Ok(MusicPlaylistMember {
            role: r.get(0)?,
            joined_at: r.get(1)?,
            user: UserSummary {
                id: r.get(2)?,
                username: r.get(3)?,
                display_name: r.get(4)?,
                is_admin: r.get::<_, i64>(5)? != 0,
                has_avatar: false,
                avatar_url: None,
            },
        })
    })?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn friends_activity(db: &Db, user_id: &str) -> ApiResult<Vec<MusicFriendActivity>> {
    let conn = db.conn()?;
    let cat = catalog();
    let mut stmt = conn.prepare(
        "SELECT u.id, u.username, u.display_name, u.is_admin, p.track_id, p.played_at
         FROM users u
         JOIN music_plays p ON p.id = (
             SELECT id FROM music_plays WHERE user_id = u.id ORDER BY played_at DESC LIMIT 1
         )
         WHERE u.id <> ?1
           AND u.id NOT IN ('system-mchub-bot', 'system-former-member')
           AND COALESCE(u.tube_enabled, 1) = 1
         ORDER BY p.played_at DESC",
    )?;
    let now = Utc::now();
    let rows = stmt.query_map(params![user_id], |r| {
        Ok((
            UserSummary {
                id: r.get(0)?,
                username: r.get(1)?,
                display_name: r.get(2)?,
                is_admin: r.get::<_, i64>(3)? != 0,
                has_avatar: false,
                avatar_url: None,
            },
            r.get::<_, String>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;
    let mut out = Vec::new();
    for row in rows {
        let (user, tid, played_at) = row?;
        let Some(&idx) = cat.track_by_ref.get(&tid) else {
            continue;
        };
        let mut track = cat.tracks[idx].clone();
        store::annotate(&conn, user_id, std::slice::from_mut(&mut track))?;
        let listening_now = chrono::DateTime::parse_from_rfc3339(&played_at)
            .ok()
            .is_some_and(|dt| (now - dt.with_timezone(&Utc)) < ChronoDuration::minutes(10));
        out.push(MusicFriendActivity {
            user,
            track,
            played_at,
            listening_now,
        });
    }
    Ok(out)
}

/// Idempotently marks the demo official artist channel (`UCmcDemoSynthGarden00005`) as
/// `TubeImportKind::Artist` in `tube-cache.sqlite` (`tube_channel_kinds`) so Music onboarding
/// pre-selects it from YouTube subscriptions in demo mode without any upstream lookup.
pub fn seed_demo_music_cache(cache: &crate::tube::cache::TubeCache) -> anyhow::Result<()> {
    cache
        .record_channel_kind(
            "UCmcDemoSynthGarden00005",
            mchub_models::TubeImportKind::Artist,
            Utc::now().timestamp(),
        )
        .map_err(|e| anyhow::anyhow!("seed demo music channel kind failed: {e}"))
}

pub fn friends_playlist(db: &Db, user_id: &str) -> ApiResult<MusicPlaylistPage> {
    mix_detail(db, user_id, "friends")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn demo_catalog_meets_every_section_11_requirement() {
        let cat = catalog();
        // 6 synthesized audio clips
        assert_eq!(DEMO_CLIPS.len(), 6);
        for clip in DEMO_CLIPS {
            assert!(clip.bytes.len() > 20_000, "clip {} too small", clip.id);
            assert!((25_000..=35_000).contains(&clip.duration_ms));
        }

        // 12+ artists including exact contract edge cases
        assert!(cat.artists.len() >= 12);
        let artist_names: Vec<&str> = cat.artists.iter().map(|a| a.name.as_str()).collect();
        for required in [
            "The Midnight Signal",
            "A Quiet Harbor",
            "Élan Noir",
            "404 Orchestra",
            "Synth Garden",
        ] {
            assert!(
                artist_names.contains(&required),
                "missing artist {required}"
            );
        }
        assert!(
            cat.artists
                .iter()
                .any(|a| a.id == "UCmcDemoSynthGarden00005" && a.name == "Synth Garden"),
            "Synth Garden must match Tube demo channel id"
        );

        // 24+ albums covering multi-disc, compilation, single, EP, explicit, missing art
        assert!(cat.albums.len() >= 24);
        assert!(ALBUMS.iter().any(|a| a.multi_disc));
        assert!(cat
            .albums
            .iter()
            .any(|a| a.kind == MusicAlbumKind::Compilation));
        assert!(cat.albums.iter().any(|a| a.kind == MusicAlbumKind::Single));
        assert!(cat.albums.iter().any(|a| a.kind == MusicAlbumKind::Ep));
        assert!(cat.albums.iter().any(|a| a.explicit));
        assert!(cat.albums.iter().any(|a| a.art.is_none()));

        // 150+ tracks, Tube MV ids, unavailable track, very long title, missing art
        assert!(cat.tracks.len() >= 150, "got {} tracks", cat.tracks.len());
        assert!(cat
            .tracks
            .iter()
            .any(|t| t.music_video_id.as_deref() == Some("mcdSynth001")));
        assert!(cat.tracks.iter().any(|t| t.state.unavailable));
        assert!(cat.tracks.iter().any(|t| t.title.len() >= 90));
        assert!(cat.tracks.iter().any(|t| t.art.is_none()));

        // Lyrics & credits coverage
        let mut synced = 0;
        let mut plain = 0;
        let mut none = 0;
        for t in cat.tracks.iter().take(20) {
            let lyr = track_lyrics(&t.track_ref).unwrap();
            if lyr.synced {
                synced += 1;
            } else if !lyr.lines.is_empty() {
                plain += 1;
            } else {
                none += 1;
            }
            let cred = track_credits(&t.track_ref).unwrap();
            assert!(!cred.sections.is_empty());
        }
        assert!(synced >= 8);
        assert!(plain >= 4);
        assert!(none >= 2);
    }

    #[test]
    fn demo_db_seeder_populates_users_playlists_duplicates_plays_and_friends() {
        let dir = tempdir().unwrap();
        let db = Db::open(&dir.path().join("mchub.sqlite")).unwrap();
        seed_demo_music_db(&db).unwrap();
        // Idempotent second call
        seed_demo_music_db(&db).unwrap();

        let home_page = home(&db, "demo-admin").unwrap();
        let styles: HashSet<_> = home_page.shelves.iter().map(|s| s.style).collect();
        for req_style in [
            MusicShelfStyle::Hero,
            MusicShelfStyle::Cards,
            MusicShelfStyle::SquareGrid,
            MusicShelfStyle::SongRows,
            MusicShelfStyle::Circles,
            MusicShelfStyle::Chips,
        ] {
            assert!(
                styles.contains(&req_style),
                "missing shelf style {req_style:?}"
            );
        }

        // Charts have 5 countries matching real country shelf shapes (US full, JP fewer, ZZ no Trending 20)
        let ch_us = charts(&db, "demo-admin", Some("US")).unwrap();
        assert_eq!(ch_us.countries.len(), 5);
        assert_eq!(ch_us.country, "US");
        assert_eq!(ch_us.shelves[0].title, "Trending 20");
        assert_eq!(ch_us.shelves[1].title, "Top 100");
        assert!(!ch_us.shelves.iter().any(|s| s.title == "Top Songs"));
        assert!(ch_us.shelves.iter().any(|s| s.title == "Genres"));
        assert!(ch_us.shelves.iter().any(|s| s.title == "Top albums"));

        let ch_jp = charts(&db, "demo-admin", Some("JP")).unwrap();
        assert_eq!(ch_jp.country, "JP");
        assert_eq!(ch_jp.shelves[0].title, "Trending 20");
        assert!(!ch_jp.shelves.iter().any(|s| s.title == "Genres"));
        assert!(!ch_jp.shelves.iter().any(|s| s.title == "Top albums"));

        let ch_zz = charts(&db, "demo-admin", Some("ZZ")).unwrap();
        assert_eq!(ch_zz.country, "ZZ");
        assert_eq!(ch_zz.shelves[0].title, "Top 100");
        assert!(!ch_zz.shelves.iter().any(|s| s.title == "Trending 20"));

        // Partial album check (alb_03 has 10 total, 4 in library)
        let alb3 = library_album_detail(&db, "demo-admin", "alb_03").unwrap();
        assert_eq!(alb3.tracks.len(), 4);
        assert!(alb3.complete_available);

        // Collaborative playlist contains a duplicate track with distinct item_ids
        let collab = playlist_detail(&db, "demo-admin", "pl_demo_collab").unwrap();
        assert!(collab.playlist.collaborative);
        let refs: Vec<&str> = collab
            .items
            .iter()
            .map(|i| i.track.track_ref.as_str())
            .collect();
        let unique_refs: HashSet<&str> = refs.iter().copied().collect();
        assert!(
            refs.len() > unique_refs.len(),
            "expected duplicate song in playlist"
        );

        // 200+ plays per user & friends activity with Alex listening now
        let conn = db.conn().unwrap();
        let plays_cnt: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM music_plays WHERE user_id = 'demo-admin'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(plays_cnt >= 200);

        let friends = friends_activity(&db, "demo-admin").unwrap();
        assert!(
            friends
                .iter()
                .any(|f| f.user.username == "alex" && f.listening_now),
            "expected Alex listening now (~3 minutes ago)"
        );

        // Sam has a seeded YouTube subscription for Synth Garden + artist channel kind in cache.
        let sam_sub: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM tube_subscriptions
                 WHERE user_id = 'demo-sam' AND channel_id = 'UCmcDemoSynthGarden00005'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sam_sub, 1);

        let cache =
            crate::tube::cache::TubeCache::open(&dir.path().join("tube-cache.sqlite")).unwrap();
        seed_demo_music_cache(&cache).unwrap();
        let kinds = cache
            .get_channel_kinds(&["UCmcDemoSynthGarden00005".to_string()])
            .unwrap();
        assert_eq!(
            kinds.get("UCmcDemoSynthGarden00005"),
            Some(&crate::tube::channel_kinds::ChannelKindState::Decided(
                mchub_models::TubeImportKind::Artist
            ))
        );
    }
}
