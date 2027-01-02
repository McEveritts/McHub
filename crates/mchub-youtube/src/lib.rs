//! Self-contained native Rust YouTube InnerTube client, egress validator,
//! DASH/HLS manifest synthesizer, RSS parser, and isolated QuickJS-ng EJS solver.
//!
//! Entry point: [`YouTubeEngine`] built from [`YouTubeEngineConfig`].
//! `mchub-server` must dispatch `argv[1] == "jsc-worker"` to
//! [`run_jsc_worker_stdio`] before any other start-up work so the default
//! subprocess solver mode can re-execute the server binary.

#![forbid(unsafe_code)]

pub mod account;
pub mod clients;
pub mod egress;
pub mod engine;
pub mod error;
pub mod formats;
pub mod hedge;
pub mod hls;
pub mod innertube;
pub mod jsc;
pub mod limits;
pub mod live;
pub mod music;
pub mod pot;
pub mod rss;
pub mod session;
pub mod util;

pub use account::{
    AccountManager, AccountRefreshOutcome, AccountSignedOutFn, StoredAccount, MAX_COOKIE_TEXT,
};
pub use clients::{
    ClientProfile, ClientRegistry, ClientRole, MusicClient, ANDROID_MUSIC_CLIENT_KEY,
    WEB_REMIX_CLIENT_KEY,
};
pub use egress::{
    build_innertube_client, build_media_client, build_playlist_client, validate_caption_url,
    validate_googlevideo_url, validate_hls_manifest_url, validate_yt_image_url, EgressFamily,
    FilteringResolver,
};
pub use engine::{
    CanaryReport, EngineHealth, ExtractedAudio, ExtractedWatch, MusicCanaryReport, PlayerAccess,
    YouTubeEngine, YouTubeEngineConfig, DEFAULT_MUSIC_CANARY_QUERY, DEFAULT_MUSIC_CANARY_VIDEO_ID,
    LIMITED_SESSION_BYTES, MAX_MEDIA_REMINTS,
};
pub use error::YouTubeError;
pub use formats::{
    classify_media_status, normalize_youtube_vtt, select_audio_format, select_formats,
    synthesize_dash_mpd, DirectRangeStreamSource, ExtractedPlayer, FormatSelection, MediaFormat,
    MediaStatus, MpdTextTrack, RangeRequest, StreamSource,
};
pub use hls::{HlsContainer, HlsKind, HlsMaster, HlsMedia, HlsRendition};
pub use jsc::{run_jsc_worker_stdio, JscMode, JscSolver, JSC_WORKER_ARG};
pub use limits::{Lane, PolitenessGate, SingleFlight};
pub use live::{LiveCaption, LiveFacts, LiveManifest, LiveTimeline};
pub use pot::PotClient;
pub use rss::{parse_youtube_atom_feed, RssFeedEntry};
pub use session::VisitorSessionManager;

pub const CRATE_VERSION: &str = env!("CARGO_PKG_VERSION");
