//! Embedded synthetic MIT-licensed playback fixtures for `MCHUB_DEMO_MODE=true`
//! (`docs/NATIVE_PLAYER.md` §10).

use crate::auth::AuthUser;
use crate::error::{ApiError, ApiResult};
use crate::jellyfin;
use crate::player::jf::{compare_channel_numbers, episode_neighbors};
use crate::player::not_playable;
use crate::player::proxy::serve_static_bytes_with_range;
use crate::player::registry::{
    generate_handle, new_cancel_signal, now_epoch_ms, HandleTelemetry, StoredSubtitleTrack,
    StreamHandle, UpstreamStream,
};
use crate::state::AppState;
use axum::body::Body;
use axum::http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::Response;
use bytes::Bytes;
use mchub_models::{
    player_paths, MediaItem, MediaKind, MediaSegmentKind, PlayMethodKind, PlaybackSession,
    PlaybackStartRequest, PlaybackStream, PlayerAudioTrack, PlayerChapter, PlayerItem,
    PlayerItemResponse, PlayerLiveInfo, PlayerMediaSegment, PlayerQueueEntry, PlayerServerPrefs,
    PlayerSubtitleTrack, PlayerVideoStream, SubtitleDelivery, SubtitlePlaybackMode,
    SubtitleRenderer, TrickplayManifest,
};
use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::{Mutex, RwLock};
use std::time::Instant;

const DEMO_MP4: &[u8] = include_bytes!("../../assets/demo-player/demo.mp4");
const DEMO_TRICKPLAY_320: &[u8] = include_bytes!("../../assets/demo-player/demo-trickplay-320.jpg");
const DEMO_EN_TRACKS_JSON: &[u8] = include_bytes!("../../assets/demo-player/demo.en.tracks.json");
const DEMO_EN_VTT: &[u8] = include_bytes!("../../assets/demo-player/demo.en.vtt");
const DEMO_STYLED_ASS: &[u8] = include_bytes!("../../assets/demo-player/demo.styled.ass");

const DEMO_DURATION_TICKS: i64 = 450_000_000;

struct DemoEpisodeSpec {
    id: &'static str,
    series_id: &'static str,
    series_name: &'static str,
    season: u32,
    episode: u32,
    title: &'static str,
    year: u32,
    played: bool,
    played_percentage: Option<f32>,
    overview: &'static str,
}

const DEMO_EPISODES: &[DemoEpisodeSpec] = &[
    DemoEpisodeSpec {
        id: "demo-ep-severance-s2e3",
        series_id: "demo-show-severance",
        series_name: "Severance",
        season: 2,
        episode: 3,
        title: "Who Is Alive?",
        year: 2025,
        played: true,
        played_percentage: Some(100.0),
        overview: "Mark and Devon weigh a risky attempt to recover answers about Gemma while the team tests Lumon's new corridors.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-severance-s2e4",
        series_id: "demo-show-severance",
        series_name: "Severance",
        season: 2,
        episode: 4,
        title: "Woe's Hollow",
        year: 2025,
        played: false,
        played_percentage: Some(68.0),
        overview: "The Macrodata Refinement team embarks on an outdoor team-building retreat that exposes deeper fractures inside Lumon.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-severance-s2e5",
        series_id: "demo-show-severance",
        series_name: "Severance",
        season: 2,
        episode: 5,
        title: "Trojan's Horse",
        year: 2025,
        played: false,
        played_percentage: None,
        overview: "Following the retreat, tensions simmer across the severed floor as Milchick faces his first performance review.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-silo-s2e5",
        series_id: "demo-show-silo",
        series_name: "Silo",
        season: 2,
        episode: 5,
        title: "Descent",
        year: 2024,
        played: true,
        played_percentage: Some(100.0),
        overview: "Sims discovers Bernard's true priorities while Juliette searches flooded decks for replacement gear.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-silo-s2e6",
        series_id: "demo-show-silo",
        series_name: "Silo",
        season: 2,
        episode: 6,
        title: "Barricades",
        year: 2024,
        played: false,
        played_percentage: Some(41.0),
        overview: "Tensions escalate between Mechanical and Judicial while Juliette navigates an unfamiliar neighboring silo.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-silo-s2e7",
        series_id: "demo-show-silo",
        series_name: "Silo",
        season: 2,
        episode: 7,
        title: "The Dive",
        year: 2024,
        played: false,
        played_percentage: None,
        overview: "Power is cut to the lower levels as Juliette makes a dangerous dive to restore the pump.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-shogun-s1e7",
        series_id: "demo-show-shogun",
        series_name: "Shogun",
        season: 1,
        episode: 7,
        title: "A Stick of Time",
        year: 2024,
        played: true,
        played_percentage: Some(100.0),
        overview: "A surprise meeting with Saeki forces Toranaga to reconsider his alliance before the regents march.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-shogun-s1e8",
        series_id: "demo-show-shogun",
        series_name: "Shogun",
        season: 1,
        episode: 8,
        title: "The Abyss of Life",
        year: 2024,
        played: false,
        played_percentage: Some(82.0),
        overview: "Toranaga withdraws to Edo as political alliances shift across Osaka and Anjin faces a test of loyalty.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-shogun-s1e9",
        series_id: "demo-show-shogun",
        series_name: "Shogun",
        season: 1,
        episode: 9,
        title: "Crimson Sky",
        year: 2024,
        played: false,
        played_percentage: None,
        overview: "Mariko arrives in Osaka under impossible orders that will test every vow she has kept.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-andor-s2e1",
        series_id: "demo-show-andor",
        series_name: "Andor",
        season: 2,
        episode: 1,
        title: "One Year Later",
        year: 2025,
        played: false,
        played_percentage: None,
        overview: "Cassian carries out a clandestine test-flight extraction as Imperial plans tighten across the sector.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-andor-s2e2",
        series_id: "demo-show-andor",
        series_name: "Andor",
        season: 2,
        episode: 2,
        title: "Sagrona Teema",
        year: 2025,
        played: false,
        played_percentage: None,
        overview: "Complications strand the mission while Mon Mothma hosts watchful dignitaries on Chandrila.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-slowhorses-s4e1",
        series_id: "demo-show-slowhorses",
        series_name: "Slow Horses",
        season: 4,
        episode: 1,
        title: "Identity Theft",
        year: 2024,
        played: true,
        played_percentage: Some(100.0),
        overview: "A bombing in central London pulls Slough House back into Regent's Park's least favorite investigation.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-slowhorses-s4e2",
        series_id: "demo-show-slowhorses",
        series_name: "Slow Horses",
        season: 4,
        episode: 2,
        title: "A Stranger Comes to Town",
        year: 2024,
        played: false,
        played_percentage: None,
        overview: "River chases a quiet lead abroad while Lamb delivers uncomfortable truths to Diana Taverner.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-fallout-s1e1",
        series_id: "demo-show-fallout",
        series_name: "Fallout",
        season: 1,
        episode: 1,
        title: "The End",
        year: 2024,
        played: true,
        played_percentage: Some(100.0),
        overview: "Life in Vault 33 is upended, setting Lucy on a course toward the sunlit ruin above.",
    },
    DemoEpisodeSpec {
        id: "demo-ep-fallout-s1e2",
        series_id: "demo-show-fallout",
        series_name: "Fallout",
        season: 1,
        episode: 2,
        title: "The Target",
        year: 2024,
        played: false,
        played_percentage: None,
        overview: "A lone researcher flees into the wasteland, intersecting the paths of Lucy, Maximus, and the Ghoul.",
    },
];

const DEMO_CATALOG_ITEM_IDS: &[&str] = &[
    "demo-movie-dune2",
    "demo-movie-arrival",
    "demo-movie-wildrobot",
    "demo-movie-interstellar",
    "demo-movie-conclave",
    "demo-movie-blade2049",
    "demo-show-severance",
    "demo-show-silo",
    "demo-show-andor",
    "demo-show-shogun",
    "demo-show-slowhorses",
    "demo-show-fallout",
    "demo-live-espn",
    "demo-live-cbs",
    "demo-live-nbcsn",
    "demo-live-bbc",
];

/// Zero-allocation check matching every item id supported by [`player_item`] in demo mode.
pub fn is_demo_item_id(item_id: &str) -> bool {
    if !item_id.starts_with("demo-") {
        return false;
    }
    DEMO_EPISODES.iter().any(|e| e.id == item_id) || DEMO_CATALOG_ITEM_IDS.contains(&item_id)
}

/// Looks up a synthetic sibling episode for SVG artwork proxying when it does not appear directly
/// on the demo home shelf.
pub fn find_demo_episode_media_item(item_id: &str) -> Option<MediaItem> {
    let ep = DEMO_EPISODES.iter().find(|e| e.id == item_id)?;
    Some(MediaItem {
        id: ep.id.to_string(),
        title: ep.title.to_string(),
        subtitle: Some(format!(
            "{} · S{:02}E{:02}",
            ep.series_name, ep.season, ep.episode
        )),
        kind: MediaKind::Episode,
        year: Some(ep.year),
        series_name: Some(ep.series_name.to_string()),
        season_number: Some(ep.season),
        episode_number: Some(ep.episode),
        channel_number: None,
        current_program: None,
        current_program_start: None,
        current_program_end: None,
        current_program_progress: None,
        next_program: None,
        next_program_start: None,
        runtime_minutes: Some(45),
        played_percentage: ep.played_percentage,
        community_rating: None,
        overview: Some(ep.overview.to_string()),
        image_url: Some(player_paths::image(ep.id, "primary")),
        jellyfin_url: None,
    })
}

fn demo_chapters() -> Vec<PlayerChapter> {
    vec![
        PlayerChapter {
            start_ticks: 0,
            name: "Cold Open".to_string(),
            image_url: None,
        },
        PlayerChapter {
            start_ticks: 30_000_000,
            name: "Intro".to_string(),
            image_url: None,
        },
        PlayerChapter {
            start_ticks: 120_000_000,
            name: "Feature Preview".to_string(),
            image_url: None,
        },
        PlayerChapter {
            start_ticks: 380_000_000,
            name: "Outro".to_string(),
            image_url: None,
        },
    ]
}

fn demo_segments() -> Vec<PlayerMediaSegment> {
    vec![
        PlayerMediaSegment {
            kind: MediaSegmentKind::Intro,
            start_ticks: 30_000_000,
            end_ticks: 120_000_000,
        },
        PlayerMediaSegment {
            kind: MediaSegmentKind::Outro,
            start_ticks: 380_000_000,
            end_ticks: DEMO_DURATION_TICKS,
        },
    ]
}

fn demo_trickplay(item_id: &str) -> TrickplayManifest {
    TrickplayManifest {
        width: 320,
        height: 180,
        tile_width: 5,
        tile_height: 5,
        thumbnail_count: 23,
        interval_ms: 2000,
        sheet_url_template: player_paths::trickplay_template(item_id, 320),
    }
}

fn demo_prefs() -> PlayerServerPrefs {
    PlayerServerPrefs {
        audio_language: Some("eng".to_string()),
        subtitle_language: Some("eng".to_string()),
        subtitle_mode: SubtitlePlaybackMode::Default,
        play_default_audio_track: true,
        remember_audio_selections: true,
        remember_subtitle_selections: true,
        enable_next_episode_auto_play: true,
        can_manage_subtitles: true,
    }
}

fn resume_ticks_from_pct(pct: Option<f32>) -> i64 {
    match pct {
        Some(p) if p > 0.0 && p < 99.0 => {
            ((f64::from(p) / 100.0) * DEMO_DURATION_TICKS as f64).round() as i64
        }
        _ => 0,
    }
}

fn build_episode_response(
    ep: &DemoEpisodeSpec,
    resolved_from: Option<String>,
) -> PlayerItemResponse {
    let queue: Vec<PlayerQueueEntry> = DEMO_EPISODES
        .iter()
        .filter(|e| e.series_id == ep.series_id)
        .map(|e| PlayerQueueEntry {
            id: e.id.to_string(),
            title: e.title.to_string(),
            subtitle: Some(format!(
                "{} · S{:02}E{:02}",
                e.series_name, e.season, e.episode
            )),
            kind: MediaKind::Episode,
            season_number: Some(e.season),
            episode_number: Some(e.episode),
            image_url: Some(player_paths::image(e.id, "primary")),
            runtime_ticks: Some(DEMO_DURATION_TICKS),
            resume_position_ticks: resume_ticks_from_pct(e.played_percentage),
            played: e.played,
            played_percentage: e.played_percentage,
        })
        .collect();
    let (previous, next) = episode_neighbors(&queue, ep.id, Some(ep.season));

    PlayerItemResponse {
        item: PlayerItem {
            id: ep.id.to_string(),
            title: ep.title.to_string(),
            kind: MediaKind::Episode,
            subtitle: Some(format!(
                "{} · S{:02}E{:02}",
                ep.series_name, ep.season, ep.episode
            )),
            series_id: Some(ep.series_id.to_string()),
            series_name: Some(ep.series_name.to_string()),
            season_id: Some(format!("{}-s{}", ep.series_id, ep.season)),
            season_number: Some(ep.season),
            episode_number: Some(ep.episode),
            year: Some(ep.year),
            overview: Some(ep.overview.to_string()),
            official_rating: Some("TV-MA".to_string()),
            community_rating: Some(8.6),
            runtime_ticks: Some(DEMO_DURATION_TICKS),
            resume_position_ticks: resume_ticks_from_pct(ep.played_percentage),
            played: ep.played,
            played_percentage: ep.played_percentage,
            is_favorite: false,
            image_url: Some(player_paths::image(ep.id, "primary")),
            backdrop_url: Some(player_paths::image(ep.series_id, "backdrop")),
            channel_number: None,
        },
        resolved_from,
        prefs: demo_prefs(),
        chapters: demo_chapters(),
        trickplay: Some(demo_trickplay(ep.id)),
        segments: demo_segments(),
        versions: Vec::new(),
        previous,
        next,
        episodes: queue,
        live: None,
    }
}

pub fn player_item(item_id: &str, public_jf: Option<&str>) -> ApiResult<PlayerItemResponse> {
    if let Some(ep) = DEMO_EPISODES.iter().find(|e| e.id == item_id) {
        return Ok(build_episode_response(ep, None));
    }

    let catalog = jellyfin::demo_catalog(public_jf);
    let found = catalog
        .find(item_id)
        .ok_or_else(|| not_playable("Demo media item not found"))?;

    match found.kind {
        MediaKind::Series => {
            let ep = DEMO_EPISODES
                .iter()
                .find(|e| e.series_id == item_id && !e.played)
                .or_else(|| DEMO_EPISODES.iter().find(|e| e.series_id == item_id))
                .ok_or_else(|| not_playable("Demo series has no playable episodes"))?;
            Ok(build_episode_response(ep, Some(item_id.to_string())))
        }
        MediaKind::LiveTv => {
            let mut channels = catalog.live_channels;
            channels.sort_by(|a, b| {
                compare_channel_numbers(a.channel_number.as_deref(), b.channel_number.as_deref())
                    .then_with(|| a.title.cmp(&b.title))
            });
            let guide: Vec<PlayerQueueEntry> = channels
                .iter()
                .map(|ch| {
                    let title = match ch.channel_number.as_deref() {
                        Some(n) => format!("{n} · {}", ch.title),
                        None => ch.title.clone(),
                    };
                    PlayerQueueEntry {
                        id: ch.id.clone(),
                        title,
                        subtitle: ch.current_program.clone(),
                        kind: MediaKind::LiveTv,
                        season_number: None,
                        episode_number: None,
                        image_url: Some(player_paths::image(&ch.id, "primary")),
                        runtime_ticks: None,
                        resume_position_ticks: 0,
                        played: false,
                        played_percentage: None,
                    }
                })
                .collect();
            let (previous, next) = if guide.len() > 1 {
                if let Some(pos) = guide.iter().position(|c| c.id == found.id) {
                    (
                        Some(guide[(pos + guide.len() - 1) % guide.len()].clone()),
                        Some(guide[(pos + 1) % guide.len()].clone()),
                    )
                } else {
                    (None, None)
                }
            } else {
                (None, None)
            };
            let live = PlayerLiveInfo {
                channel_id: found.id.clone(),
                channel_name: found.title.clone(),
                channel_number: found.channel_number.clone(),
                program_title: found.current_program.clone(),
                program_start: found.current_program_start.clone(),
                program_end: found.current_program_end.clone(),
                next_program_title: found.next_program.clone(),
                next_program_start: found.next_program_start.clone(),
            };
            Ok(PlayerItemResponse {
                item: PlayerItem {
                    id: found.id.clone(),
                    title: found.title,
                    kind: MediaKind::LiveTv,
                    subtitle: found.current_program.or(found.subtitle),
                    overview: found.overview,
                    image_url: Some(player_paths::image(&found.id, "primary")),
                    backdrop_url: Some(player_paths::image(&found.id, "backdrop")),
                    channel_number: found.channel_number,
                    ..Default::default()
                },
                resolved_from: None,
                prefs: demo_prefs(),
                chapters: demo_chapters(),
                trickplay: Some(demo_trickplay(&found.id)),
                segments: demo_segments(),
                versions: Vec::new(),
                previous,
                next,
                episodes: guide,
                live: Some(live),
            })
        }
        _ => Ok(PlayerItemResponse {
            item: PlayerItem {
                id: found.id.clone(),
                title: found.title,
                kind: found.kind,
                subtitle: found.year.map(|y| y.to_string()).or(found.subtitle),
                year: found.year,
                overview: found.overview,
                official_rating: Some("PG-13".to_string()),
                community_rating: found.community_rating,
                runtime_ticks: Some(DEMO_DURATION_TICKS),
                resume_position_ticks: resume_ticks_from_pct(found.played_percentage),
                played: false,
                played_percentage: found.played_percentage,
                is_favorite: false,
                image_url: Some(player_paths::image(&found.id, "primary")),
                backdrop_url: Some(player_paths::image(&found.id, "backdrop")),
                ..Default::default()
            },
            resolved_from: None,
            prefs: demo_prefs(),
            chapters: demo_chapters(),
            trickplay: Some(demo_trickplay(&found.id)),
            segments: demo_segments(),
            versions: Vec::new(),
            previous: None,
            next: None,
            episodes: Vec::new(),
            live: None,
        }),
    }
}

pub fn start_playback(
    state: &AppState,
    auth: &AuthUser,
    item_id: &str,
    req: &PlaybackStartRequest,
) -> ApiResult<PlaybackSession> {
    let stamp = state.player.begin_start();
    let info = player_item(item_id, state.config.effective_jellyfin_public_url())?;
    if info.resolved_from.is_some() {
        return Err(not_playable(
            "Resolve the series via GET /player before starting playback",
        ));
    }
    let is_live = info.item.kind == MediaKind::LiveTv;
    let handle_id = generate_handle()?;
    let ass_renderer = if req.capabilities.subtitles.ass {
        SubtitleRenderer::Ass
    } else {
        SubtitleRenderer::Text
    };
    let selected_subtitle_index = match req.subtitle_stream_index {
        Some(2) => Some(2),
        Some(3) => Some(3),
        Some(-1) | None => None,
        _ => None,
    };

    let audio_tracks = vec![PlayerAudioTrack {
        index: 1,
        display_title: "Stereo - English - AAC - Default".to_string(),
        title: Some("Stereo".to_string()),
        language: Some("eng".to_string()),
        codec: Some("aac".to_string()),
        channels: Some(2),
        channel_layout: Some("stereo".to_string()),
        bitrate: Some(96_000),
        is_default: true,
    }];
    let subtitle_tracks = vec![
        PlayerSubtitleTrack {
            index: 2,
            display_title: "English".to_string(),
            title: Some("English".to_string()),
            language: Some("eng".to_string()),
            codec: Some("webvtt".to_string()),
            is_default: false,
            is_forced: false,
            is_hearing_impaired: false,
            is_external: true,
            is_text: true,
            delivery: SubtitleDelivery::External,
            renderer: SubtitleRenderer::Text,
            events_url: Some(player_paths::subtitle(item_id, &handle_id, 2, "js")),
            source_url: None,
            vtt_url: Some(player_paths::subtitle(item_id, &handle_id, 2, "vtt")),
        },
        PlayerSubtitleTrack {
            index: 3,
            display_title: "Styled (ASS)".to_string(),
            title: Some("Styled".to_string()),
            language: Some("eng".to_string()),
            codec: Some("ass".to_string()),
            is_default: false,
            is_forced: false,
            is_hearing_impaired: false,
            is_external: true,
            is_text: true,
            delivery: SubtitleDelivery::External,
            renderer: ass_renderer,
            events_url: Some(player_paths::subtitle(item_id, &handle_id, 3, "js")),
            source_url: (ass_renderer == SubtitleRenderer::Ass)
                .then(|| player_paths::subtitle(item_id, &handle_id, 3, "ass")),
            vtt_url: matches!(ass_renderer, SubtitleRenderer::Text | SubtitleRenderer::Ass)
                .then(|| player_paths::subtitle(item_id, &handle_id, 3, "vtt")),
        },
    ];

    let mut stored_subtitles = HashMap::new();
    stored_subtitles.insert(
        2,
        StoredSubtitleTrack {
            index: 2,
            codec: Some("webvtt".to_string()),
            is_text: true,
            is_bitmap: false,
            is_burn_in: false,
            delivery_url: None,
        },
    );
    stored_subtitles.insert(
        3,
        StoredSubtitleTrack {
            index: 3,
            codec: Some("ass".to_string()),
            is_text: true,
            is_bitmap: false,
            is_burn_in: false,
            delivery_url: None,
        },
    );

    let (snap_kind, snap_title, snap_detail) = match info.item.kind {
        MediaKind::Episode => (
            MediaKind::Series,
            info.item
                .series_name
                .clone()
                .unwrap_or_else(|| info.item.title.clone()),
            Some(match (info.item.season_number, info.item.episode_number) {
                (Some(s), Some(e)) => format!("S{s:02}E{e:02} · {}", info.item.title),
                _ => info.item.title.clone(),
            }),
        ),
        MediaKind::LiveTv => (
            MediaKind::LiveTv,
            info.item.title.clone(),
            info.item
                .channel_number
                .as_deref()
                .map(|c| format!("Ch {c} · Live Guide")),
        ),
        other => (other, info.item.title.clone(), None),
    };

    let start_position_ticks = if is_live {
        0
    } else {
        req.start_position_ticks.unwrap_or(0).max(0)
    };
    let now = Instant::now();
    let play_session_id = format!("demo-{handle_id}");
    let media_source_id = format!("demo-src-{item_id}");
    let _ = state
        .player
        .insert_if_active(
            StreamHandle {
                handle: handle_id.clone(),
                session_token_hash: auth.session.token_hash.clone(),
                user_id: auth.session.user.id.clone(),
                item_id: item_id.to_string(),
                is_demo: true,
                jf_access_token: String::new(),
                jf_device_id: auth.session.jf_device_id.clone(),
                jf_auth_header: HeaderValue::from_static(""),
                pinned_hls_query_suffix: String::new(),
                play_session_id,
                media_source_id: media_source_id.clone(),
                live_stream_id: None,
                upstream: UpstreamStream::Demo {
                    mime_type: "video/mp4".to_string(),
                },
                allowed_hls_variants: RwLock::new(None),
                subtitles: stored_subtitles,
                font_attachments: HashMap::new(),
                play_method: PlayMethodKind::DirectPlay,
                is_live,
                can_seek: !is_live,
                browser: req.capabilities.browser,
                media_kind: snap_kind,
                media_title: snap_title,
                media_detail: snap_detail,
                video_codec: Some("h264".to_string()),
                audio_codec: Some("aac".to_string()),
                container: Some("mp4".to_string()),
                bitrate: Some(184_000),
                transcode_reasons: Vec::new(),
                audio_track_codecs: HashMap::from([(1, Some("aac".to_string()))]),
                burn_in_subtitles: false,
                telemetry: Mutex::new(HandleTelemetry {
                    selected_audio_index: Some(1),
                    selected_subtitle_index,
                    position_ticks: start_position_ticks,
                    is_paused: false,
                }),
                created_at: now,
                last_activity_ms: AtomicU64::new(now_epoch_ms()),
                cancel_tx: new_cancel_signal(),
            },
            stamp,
            req.replaces_handle.as_deref(),
        )
        .map_err(|_| ApiError::Unauthorized("Session expired or revoked".into()))?;

    Ok(PlaybackSession {
        handle: handle_id.clone(),
        item_id: item_id.to_string(),
        media_source_id,
        play_method: PlayMethodKind::DirectPlay,
        stream: PlaybackStream::Progressive {
            url: player_paths::stream_direct(item_id, &handle_id),
            mime_type: "video/mp4".to_string(),
        },
        is_live,
        can_seek: !is_live,
        runtime_ticks: if is_live {
            None
        } else {
            Some(DEMO_DURATION_TICKS)
        },
        start_position_ticks,
        transcoding_offset_ticks: 0,
        transcode_reasons: Vec::new(),
        container: Some("mp4".to_string()),
        bitrate: Some(184_000),
        video: Some(PlayerVideoStream {
            codec: Some("h264".to_string()),
            profile: Some("High".to_string()),
            level: Some(31.0),
            width: Some(640),
            height: Some(360),
            bit_depth: Some(8),
            frame_rate: Some(24.0),
            bitrate: Some(80_000),
            video_range: Some("SDR".to_string()),
            video_range_type: Some("SDR".to_string()),
            display_title: Some("360p H264 SDR".to_string()),
        }),
        audio_tracks,
        subtitle_tracks,
        selected_audio_index: Some(1),
        selected_subtitle_index,
        fonts: Vec::new(),
        max_streaming_bitrate: req.max_streaming_bitrate,
    })
}

pub fn serve_direct(incoming_headers: &HeaderMap, head_only: bool) -> ApiResult<Response> {
    serve_static_bytes_with_range(
        DEMO_MP4,
        "video/mp4",
        "private, no-store",
        incoming_headers,
        head_only,
    )
}

pub fn serve_subtitle(index: i32, raw_ext: &str) -> ApiResult<Response> {
    let ext = raw_ext.to_ascii_lowercase();
    let (bytes, content_type) = match (index, ext.as_str()) {
        (2, "js") | (3, "js") => (DEMO_EN_TRACKS_JSON, "application/json"),
        (2, "vtt") | (3, "vtt") => (DEMO_EN_VTT, "text/vtt; charset=utf-8"),
        (3, "ass") | (3, "ssa") => (DEMO_STYLED_ASS, "text/plain; charset=utf-8"),
        _ => return Err(ApiError::NotFound("Demo subtitle track not found".into())),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, content_type)
        .header(header::CONTENT_LENGTH, bytes.len())
        .header(header::CACHE_CONTROL, "private, max-age=300")
        .header(
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(Bytes::from_static(bytes)))
        .map_err(|e| ApiError::Internal(format!("Failed to build demo subtitle response: {e}")))
}

pub fn serve_trickplay(item_id: &str, width: u32, index: u32) -> ApiResult<Response> {
    if width != 320 || index != 0 || !is_demo_item_id(item_id) {
        return Err(ApiError::NotFound("Demo trickplay sheet not found".into()));
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "image/jpeg")
        .header(header::CONTENT_LENGTH, DEMO_TRICKPLAY_320.len())
        .header(header::CACHE_CONTROL, "private, max-age=3600")
        .header(
            HeaderName::from_static("cross-origin-resource-policy"),
            "same-origin",
        )
        .header(header::X_CONTENT_TYPE_OPTIONS, "nosniff")
        .body(Body::from(Bytes::from_static(DEMO_TRICKPLAY_320)))
        .map_err(|e| ApiError::Internal(format!("Failed to build demo trickplay response: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn is_demo_item_id_matches_player_item_coverage() {
        let catalog = jellyfin::demo_catalog(None);
        for item in catalog
            .continue_watching
            .iter()
            .chain(catalog.up_next.iter())
            .chain(catalog.recent_movies.iter())
            .chain(catalog.recent_shows.iter())
            .chain(catalog.live_channels.iter())
        {
            assert!(
                is_demo_item_id(&item.id),
                "missing catalog id from is_demo_item_id: {}",
                item.id
            );
            assert!(player_item(&item.id, None).is_ok());
        }
        for ep in DEMO_EPISODES {
            assert!(is_demo_item_id(ep.id));
            assert!(player_item(ep.id, None).is_ok());
        }
        for id in DEMO_CATALOG_ITEM_IDS {
            assert!(
                player_item(id, None).is_ok(),
                "stale id in DEMO_CATALOG_ITEM_IDS: {id}"
            );
        }
        assert!(!is_demo_item_id("demo-nonexistent"));
        assert!(!is_demo_item_id("not-a-demo-id"));
    }
}
