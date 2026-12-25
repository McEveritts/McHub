//! [`YouTubeEngine`]: the single entry point `mchub-server` talks to.

mod extract;

use crate::clients::{ClientProfile, ClientRegistry, ClientRole, DEFAULT_PLAYER_CHAIN};
use crate::egress::{
    build_innertube_client, build_media_client, build_offline_client, build_playlist_client,
    validate_caption_url, validate_hls_manifest_url, EgressFamily,
};
use crate::error::{most_severe, YouTubeError};
use crate::formats::{
    classify_media_status, normalize_youtube_vtt, select_formats, synthesize_dash_mpd,
    DirectRangeStreamSource, ExtractedPlayer, FormatSelection, MediaFormat, MediaStatus,
    MpdTextTrack, RangeRequest, StreamSource,
};
use crate::hedge::{AnswerTimes, AttemptClock};
use crate::innertube::browse::{
    build_channel_browse_body, build_continuation_body, build_playlist_browse_body,
    build_resolve_body, parse_channel_page, parse_playlist_page, parse_resolve_response,
    resolve_url_locally, ChannelTab, LocalResolve,
};
use crate::innertube::comments::parse_comments_response;
use crate::innertube::player::{
    build_next_body, build_player_body, chapters_from_description, check_playability,
    extract_player_id, extract_sts, finalize_formats, is_made_for_kids_reason, parse_next_response,
    parse_player_response, player_js_url, NextInfo, IFRAME_API_URL,
};
use crate::innertube::search::{
    build_search_body, parse_search_response, parse_suggestions, search_params, suggestions_url,
    validate_query,
};
use crate::innertube::transport::{HttpTransport, Transport};
use crate::innertube::{validate_cursor, ApiCall, InnerTubeApi};
use crate::jsc::{JscMode, JscSolver, MAX_PLAYER_JS_BYTES};
use crate::limits::{Lane, PolitenessGate, SingleFlight};
use crate::live::select_live_formats;
use crate::pot::PotClient;
use crate::rss::{channel_feed_url, parse_youtube_atom_feed, RssFeedEntry, MAX_FEED_BYTES};
use crate::session::{MediaRefusal, VisitorSessionManager};
use crate::util::{read_text_limited, with_query_param, TtlCache};
use chrono::{DateTime, SecondsFormat, Utc};
use mchub_models::{
    is_valid_yt_channel_id, is_valid_yt_handle, is_valid_yt_playlist_id, is_valid_yt_video_id,
    TubeAudioTrackOption, TubeCaptionTrack, TubeChannelDetail, TubeClientHealthEntry,
    TubeCommentsResponse, TubeQualityOption, TubeRemotePlaylistDetail, TubeResolveResponse,
    TubeSearchResponse, TubeVideoSummary, TubeWatchResponse,
};
use serde::{Deserialize, Serialize};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use url::Url;

/// Stable, long-lived public video used by the canary.
pub const DEFAULT_CANARY_VIDEO_ID: &str = "jNQXAC9IVRw";
const PLAYER_ID_TTL: Duration = Duration::from_secs(3600);
const PLAYER_SCRIPT_CACHE: usize = 4;
const OVERRIDE_CHECK_EVERY: Duration = Duration::from_secs(30);
const MAX_RELATED: usize = 40;
const MAX_CAPTION_BYTES: usize = 4 * 1024 * 1024;
/// A recording of a 12 hour broadcast is ~10 MB of segment URLs.
const MAX_HLS_BYTES: usize = 16 * 1024 * 1024;
const MIN_URL_LIFETIME_SECS: i64 = 120;
/// How long a video served by a `reextract_unstable` client keeps preferring
/// stable clients on re-extraction (comfortably beyond URL lifetime).
const UNSTABLE_SERVED_TTL: Duration = Duration::from_secs(24 * 3600);
/// How long a client whose media URLs are refused goes last in the chain.
const MEDIA_REFUSED_CLIENT_TTL: Duration = Duration::from_secs(30 * 60);
/// Fresh URLs a caller should try for one media request that keeps being
/// refused: one with a new session, one with another client.
pub const MAX_MEDIA_REMINTS: u8 = 2;
/// A limited anonymous session gets this much of every file and `403` beyond it.
pub const LIMITED_SESSION_BYTES: u64 = 1024 * 1024;

/// Engine configuration (mirrors `mchub-server`'s `TubeConfig`).
#[derive(Clone, Debug)]
pub struct YouTubeEngineConfig {
    pub egress_family: EgressFamily,
    /// Player fallback chain keys (`TUBE_CLIENTS`).
    pub clients: Vec<String>,
    pub clients_override_file: Option<PathBuf>,
    pub jsc_mode: JscMode,
    /// Worker executable for `JscMode::Subprocess` (default: `current_exe()`).
    pub jsc_worker_exe: Option<PathBuf>,
    pub pot_provider_url: Option<String>,
    pub pot_allow_remote: bool,
    pub innertube_rps: f64,
    pub background_rps: f64,
    /// Quality cap applied to DASH video (`0` = uncapped).
    pub max_height: u16,
    pub hl: String,
    pub gl: String,
    pub player_cache_capacity: usize,
    pub watch_cache_capacity: usize,
    pub canary_video_id: String,
}

impl Default for YouTubeEngineConfig {
    fn default() -> Self {
        Self {
            egress_family: EgressFamily::Ipv4,
            clients: DEFAULT_PLAYER_CHAIN.iter().map(|s| s.to_string()).collect(),
            clients_override_file: None,
            jsc_mode: JscMode::Subprocess,
            jsc_worker_exe: None,
            pot_provider_url: None,
            pot_allow_remote: false,
            innertube_rps: 2.0,
            background_rps: 0.2,
            max_height: 0,
            hl: "en".to_string(),
            gl: "US".to_string(),
            player_cache_capacity: 512,
            watch_cache_capacity: 256,
            canary_video_id: DEFAULT_CANARY_VIDEO_ID.to_string(),
        }
    }
}

/// A fully extracted watch page: player data merged with `/next` metadata,
/// plus the filtered format selection.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ExtractedWatch {
    pub player: ExtractedPlayer,
    pub selection: FormatSelection,
    pub audio_tracks: Vec<TubeAudioTrackOption>,
    pub qualities: Vec<TubeQualityOption>,
    /// Profile that minted the stream URLs (its media headers must be used).
    pub client_profile: ClientProfile,
    /// False while the related videos, likes, chapters and comments of `/next` are missing.
    pub complete: bool,
}

impl ExtractedWatch {
    pub fn video_id(&self) -> &str {
        &self.player.video.video_id
    }

    pub fn client_used(&self) -> &str {
        &self.player.client_used
    }

    /// DASH MPD for the selected formats (`None` when DASH is impossible,
    /// e.g. live streams that only expose HLS).
    pub fn dash_mpd(
        &self,
        text_tracks: &[MpdTextTrack],
        url_for_format: impl Fn(&MediaFormat) -> String,
    ) -> Option<String> {
        if !self.selection.supports_dash() || self.player.is_live {
            return None;
        }
        Some(synthesize_dash_mpd(
            self.player.duration_secs(),
            &self.selection.video,
            &self.selection.audio,
            text_tracks,
            url_for_format,
        ))
    }

    /// Metadata-only response. URL fields (`mpd_url`, `hls_url`,
    /// `progressive_url`, `audio_only_url`) are left `None` and caption /
    /// storyboard / thumbnail URLs are upstream URLs: `mchub-server` must
    /// replace them with its own proxied routes before returning this.
    pub fn to_watch_response(&self) -> TubeWatchResponse {
        let p = &self.player;
        // A broadcast has no caption files, its manifest carries the tracks.
        let live_captions = p.live.iter().flat_map(|live| &live.captions);
        let live_captions = live_captions.map(|c| TubeCaptionTrack {
            lang: c.lang.clone(),
            label: c.label.clone(),
            is_auto: c.is_auto,
            vtt_url: c.url.clone(),
        });
        TubeWatchResponse {
            video: p.video.clone(),
            description: p.description.clone(),
            like_count: p.like_count,
            dislike_count: None,
            upload_date: p.upload_date.clone(),
            is_live: p.is_live,
            is_made_for_kids: p.is_made_for_kids,
            client_used: p.client_used.clone(),
            quality_note: p.quality_note.clone(),
            mpd_url: None,
            hls_url: None,
            progressive_url: None,
            audio_only_url: None,
            expires_at: p.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
            audio_tracks: self.audio_tracks.clone(),
            qualities: self.qualities.clone(),
            chapters: p.chapters.clone(),
            captions: p.captions.iter().cloned().chain(live_captions).collect(),
            storyboard: p.storyboard.clone(),
            sponsor_segments: Vec::new(),
            ssai_suspected: false,
            resume_secs: None,
            related: p.related.clone(),
            subscribed: false,
            in_watch_later: false,
            liked: false,
            playlist_ids: Vec::new(),
            up_next_id: None,
            live: None,
            partial: !self.complete,
            extras_pending: false,
        }
    }
}

/// Snapshot for `/api/hub/tube/admin/health`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct EngineHealth {
    pub clients: Vec<TubeClientHealthEntry>,
    pub jsc_mode: String,
    pub pot_configured: bool,
    /// Last observed PO-token provider health (`None` = never checked).
    pub pot_healthy: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pot_last_error: Option<String>,
    pub cached_players: usize,
    pub cached_watches: usize,
    pub cached_preprocessed_players: usize,
    pub visitor_data_age_secs: Option<i64>,
    pub egress_family: String,
    pub foreground_waiters: usize,
    pub registry_revision: String,
    pub player_id: Option<String>,
    pub last_canary: Option<CanaryReport>,
}

/// Result of [`YouTubeEngine::run_canary`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CanaryReport {
    pub ok: bool,
    pub checked_at: String,
    pub video_id: String,
    pub client_used: Option<String>,
    pub formats: usize,
    pub media_ok: Option<bool>,
    pub latency_ms: u64,
    pub error: Option<String>,
}

#[derive(Clone)]
struct PlayerScript {
    player_id: String,
    variant: String,
    js: Arc<String>,
    sts: u64,
}

#[derive(Default)]
struct PlayerJsCache {
    player_id: Option<(String, Instant)>,
    scripts: VecDeque<PlayerScript>,
}

struct OverrideWatch {
    last_check: Instant,
    mtime: Option<SystemTime>,
}

type WatchResult = Result<Arc<ExtractedWatch>, YouTubeError>;
type PlayerResult = Result<Arc<ExtractedPlayer>, YouTubeError>;

struct EngineInner {
    config: YouTubeEngineConfig,
    registry: RwLock<Arc<ClientRegistry>>,
    override_watch: Mutex<OverrideWatch>,
    gate: Arc<PolitenessGate>,
    visitor: Arc<VisitorSessionManager>,
    api: InnerTubeApi,
    media_http: reqwest::Client,
    playlist_http: reqwest::Client,
    jsc: JscSolver,
    pot: Option<PotClient>,
    /// 0 = unknown, 1 = healthy, 2 = failing.
    pot_health: AtomicU8,
    pot_last_error: Mutex<Option<String>>,
    pot_checked_at: Mutex<Option<Instant>>,
    players: TtlCache<(String, String), Arc<ExtractedPlayer>>,
    watches: TtlCache<String, Arc<ExtractedWatch>>,
    nexts: TtlCache<String, Arc<NextInfo>>,
    /// Videos that could not be played a moment ago.
    refusals: TtlCache<String, YouTubeError>,
    /// Videos extracted because somebody might ask for them.
    guesses: TtlCache<String, ()>,
    /// Streams somebody lately tried to renew.
    renewals: TtlCache<(String, String), ()>,
    answer_times: AnswerTimes,
    handles: TtlCache<String, String>,
    /// Videos last served by a `reextract_unstable` client.
    unstable_served: TtlCache<String, ()>,
    play_flight: SingleFlight<String, WatchResult>,
    audience: extract::Audience,
    next_flight: SingleFlight<String, Result<Arc<NextInfo>, YouTubeError>>,
    /// Clients whose media URLs were refused in a brand-new session as well.
    media_refused_clients: TtlCache<String, ()>,
    player_flight: SingleFlight<(String, String), PlayerResult>,
    player_js: tokio::sync::Mutex<PlayerJsCache>,
    last_canary: Mutex<Option<CanaryReport>>,
}

/// Self-contained YouTube engine. Cheap to clone (shared state behind `Arc`).
#[derive(Clone)]
pub struct YouTubeEngine {
    inner: Arc<EngineInner>,
}

impl std::fmt::Debug for YouTubeEngine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("YouTubeEngine")
            .field("egress_family", &self.inner.config.egress_family)
            .field("jsc_mode", &self.inner.config.jsc_mode)
            .field("pot_configured", &self.inner.pot.is_some())
            .finish()
    }
}

fn validate_video_id(video_id: &str) -> Result<(), YouTubeError> {
    if is_valid_yt_video_id(video_id) {
        Ok(())
    } else {
        Err(YouTubeError::InvalidInput(format!(
            "invalid video id {video_id:?}"
        )))
    }
}

/// `/player` answers an unknown or outdated client identity with an HTTP-level
/// 400/404 error object, while a genuinely missing video is a 200 carrying
/// `playabilityStatus: ERROR`. Keep the former non-definitive so the fallback
/// chain moves on (and the breaker benches the misconfigured client).
fn client_rejection(client: &str, err: YouTubeError) -> YouTubeError {
    match err {
        YouTubeError::NotFound(msg) | YouTubeError::InvalidInput(msg) => {
            YouTubeError::Network(format!("client {client} rejected by upstream: {msg}"))
        }
        other => other,
    }
}

/// Good enough to stop the fallback chain: DASH-capable adaptive formats, HLS
/// for a broadcast, or any stream for an upcoming one. SABR-enforced clients
/// expose only the muxed progressive format (itag 18) with a URL; such a
/// result is kept as a last resort instead.
fn is_full_quality(player: &ExtractedPlayer) -> bool {
    if player.is_upcoming {
        return player.hls_manifest_url.is_some() || !player.formats.is_empty();
    }
    let live_dash =
        player.live.is_some() && select_live_formats(&player.formats, 0).supports_dash();
    if player.is_live {
        return live_dash || player.hls_manifest_url.is_some();
    }
    live_dash || select_formats(&player.formats, 0).supports_dash()
}

/// Re-mint order: the original client first, then the rest of the chain;
/// a `reextract_unstable` original goes last instead.
fn remint_candidates(original: &ClientProfile, chain: &[ClientProfile]) -> Vec<ClientProfile> {
    let mut out = Vec::with_capacity(chain.len() + 1);
    if !original.reextract_unstable {
        out.push(original.clone());
    }
    // `player_chain` already excludes POT clients when no provider is set.
    out.extend(chain.iter().filter(|p| p.key != original.key).cloned());
    if original.reextract_unstable {
        out.push(original.clone());
    }
    out
}

fn player_ttl(player: &ExtractedPlayer) -> Duration {
    let secs = if player.is_upcoming {
        120
    } else if player.live.is_some() {
        // The URLs are good for hours; title, viewer count and "on air" are not.
        600
    } else {
        player
            .expires_in_secs
            .saturating_sub(1800)
            .clamp(60, 6 * 3600)
    };
    Duration::from_secs(secs)
}

fn find_format(player: &ExtractedPlayer, itag: u32, xtags_hash: &str) -> Option<MediaFormat> {
    player
        .formats
        .iter()
        .find(|f| f.itag == itag && f.xtags_hash() == xtags_hash)
        .cloned()
}

fn url_still_fresh(format: &MediaFormat) -> bool {
    match format.url_expiry() {
        Some(exp) => exp > Utc::now().timestamp() + MIN_URL_LIFETIME_SECS,
        None => true,
    }
}

/// All failures `Playability(ERROR, "...unavailable...")` across the chain
/// almost always mean the video is gone. Clients that refused to answer have no say.
fn aggregate_chain_errors(errors: Vec<YouTubeError>) -> YouTubeError {
    let mut answers = errors.iter().filter(|e| !e.is_client_refusal()).peekable();
    if let Some(YouTubeError::Playability { reason, .. }) = answers.peek().copied() {
        let unavailable = |e: &YouTubeError| {
            matches!(e, YouTubeError::Playability { status, reason }
                if status == "ERROR" && reason.to_ascii_lowercase().contains("unavailable"))
        };
        if answers.all(unavailable) {
            return YouTubeError::NotFound(reason.clone());
        }
    }
    most_severe(errors)
}

fn merge_next(player: &mut ExtractedPlayer, next: NextInfo) {
    if player.video.title.is_empty() {
        if let Some(t) = next.title {
            player.video.title = t;
        }
    }
    if player.video.channel_id.is_empty() {
        if let Some(c) = next.channel_id {
            player.video.channel_id = c;
        }
    }
    if player.video.channel_name.is_empty() {
        if let Some(c) = next.channel_name {
            player.video.channel_name = c;
        }
    }
    player.video.published_text = next.published_text.or(player.video.published_text.take());
    player.video.views = player.video.views.or(next.view_count);
    player.video.channel_avatar_url = next
        .channel_avatar_url
        .or(player.video.channel_avatar_url.take());
    player.video.channel_verified |= next.channel_verified;
    if player.description.is_empty() {
        player.description = next.description.unwrap_or_default();
    }
    player.like_count = next.like_count.or(player.like_count);
    player.subscriber_count_text = next.subscriber_count_text;
    if !next.chapters.is_empty() {
        player.chapters = next.chapters;
    }
    player.related = next
        .related
        .into_iter()
        .filter(|v| v.video_id != player.video.video_id)
        .take(MAX_RELATED)
        .collect();
    player.comments_cursor = next.comments_cursor;
    player.comments_count_text = next.comments_count_text;
}

fn append_note(note: &mut Option<String>, text: String) {
    match note {
        Some(existing) => {
            existing.push_str("; ");
            existing.push_str(&text);
        }
        None => *note = Some(text),
    }
}

impl YouTubeEngine {
    /// Build the engine (no network I/O happens here).
    pub fn new(config: YouTubeEngineConfig) -> Result<Self, YouTubeError> {
        let family = config.egress_family;
        Self::build(
            config,
            Arc::new(HttpTransport(build_innertube_client(family)?)),
            build_media_client(family)?,
            build_playlist_client(family)?,
        )
    }

    /// An engine for tests, with a scripted YouTube behind `transport`. Media and playlists do
    /// not go through it and are out of reach, so such an engine never opens a connection.
    pub fn with_transport(
        config: YouTubeEngineConfig,
        transport: Arc<dyn Transport>,
    ) -> Result<Self, YouTubeError> {
        let offline = build_offline_client()?;
        Self::build(config, transport, offline.clone(), offline)
    }

    fn build(
        config: YouTubeEngineConfig,
        transport: Arc<dyn Transport>,
        media_http: reqwest::Client,
        playlist_http: reqwest::Client,
    ) -> Result<Self, YouTubeError> {
        let registry = ClientRegistry::load(config.clients_override_file.as_deref())?;
        let gate = Arc::new(PolitenessGate::new(
            config.innertube_rps,
            config.background_rps,
        ));
        for profile in registry.player_chain(&config.clients, config.pot_provider_url.is_some()) {
            gate.register_client(&profile.key);
        }
        gate.register_client(&registry.metadata_profile()?.key);
        let visitor = Arc::new(VisitorSessionManager::new());
        let mut jsc = JscSolver::new(config.jsc_mode)?;
        if let Some(exe) = &config.jsc_worker_exe {
            jsc = jsc.with_worker_exe(exe.clone());
        }
        let pot = config
            .pot_provider_url
            .as_deref()
            .map(|u| PotClient::new(u, config.pot_allow_remote))
            .transpose()?;
        let api = InnerTubeApi::new(
            transport,
            gate.clone(),
            visitor.clone(),
            &config.hl,
            &config.gl,
        );
        let override_mtime = config
            .clients_override_file
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        Ok(Self {
            inner: Arc::new(EngineInner {
                players: TtlCache::new(config.player_cache_capacity),
                watches: TtlCache::new(config.watch_cache_capacity),
                nexts: TtlCache::new(config.watch_cache_capacity),
                refusals: TtlCache::new(256),
                guesses: TtlCache::new(256),
                renewals: TtlCache::new(256),
                answer_times: AnswerTimes::default(),
                handles: TtlCache::new(1024),
                unstable_served: TtlCache::new(config.player_cache_capacity.max(64)),
                media_refused_clients: TtlCache::new(64),
                registry: RwLock::new(Arc::new(registry)),
                override_watch: Mutex::new(OverrideWatch {
                    last_check: Instant::now(),
                    mtime: override_mtime,
                }),
                gate,
                visitor,
                api,
                media_http,
                playlist_http,
                jsc,
                pot,
                pot_health: AtomicU8::new(0),
                pot_last_error: Mutex::new(None),
                pot_checked_at: Mutex::new(None),
                play_flight: SingleFlight::new(),
                audience: Default::default(),
                next_flight: SingleFlight::new(),
                player_flight: SingleFlight::new(),
                player_js: tokio::sync::Mutex::new(PlayerJsCache::default()),
                last_canary: Mutex::new(None),
                config,
            }),
        })
    }

    pub fn config(&self) -> &YouTubeEngineConfig {
        &self.inner.config
    }

    /// Shared HTTP client for googlevideo media traffic.
    pub fn media_http(&self) -> &reqwest::Client {
        &self.inner.media_http
    }

    /// Visitor session (seed from cache / register a persistence callback).
    pub fn visitor_session(&self) -> &VisitorSessionManager {
        &self.inner.visitor
    }

    /// Politeness gate (breaker state, lanes).
    pub fn gate(&self) -> &PolitenessGate {
        &self.inner.gate
    }

    /// Current client registry snapshot.
    pub fn client_registry(&self) -> Arc<ClientRegistry> {
        self.inner.registry()
    }

    /// Re-read the override file now; keeps the previous registry on error.
    pub fn reload_clients(&self) -> Result<String, YouTubeError> {
        self.inner.reload_clients()
    }

    /// Player profile by key.
    pub fn client_profile(&self, key: &str) -> Option<ClientProfile> {
        self.inner.registry().get(key).cloned()
    }

    /// Fresh stream URLs for a broadcast somebody is already watching: the client chain without
    /// the rest of the watch page. `awaited`: playback stands still until they are here.
    pub async fn refresh_player(
        &self,
        video_id: &str,
        awaited: bool,
    ) -> Result<(Arc<ExtractedPlayer>, ClientProfile), YouTubeError> {
        validate_video_id(video_id)?;
        self.inner
            .extract_chain(video_id, &extract::Awaited::new(awaited))
            .await
    }

    /// YouTube's related list for a video, without resolving its streams. Runs in the paced
    /// background lane, so it always gives way to someone pressing play.
    pub async fn related_in_background(
        &self,
        video_id: &str,
    ) -> Result<Vec<TubeVideoSummary>, YouTubeError> {
        validate_video_id(video_id)?;
        let next = self.inner.fetch_next(video_id, Lane::Background).await?;
        Ok(next
            .related
            .into_iter()
            .filter(|v| v.video_id != video_id)
            .take(MAX_RELATED)
            .collect())
    }

    /// Search (optionally continuing from `cursor`).
    pub async fn search(
        &self,
        query: &str,
        filter: &str,
        cursor: Option<&str>,
    ) -> Result<TubeSearchResponse, YouTubeError> {
        let q = validate_query(query)?;
        let params = search_params(filter)?;
        let body = match cursor {
            Some(c) => build_continuation_body(validate_cursor(c)?),
            None => build_search_body(&q, params),
        };
        let filter = filter.trim().to_string();
        self.inner
            .metadata_call("search", body, Lane::Foreground, move |json| {
                parse_search_response(&json, &q, &filter)
            })
            .await
    }

    /// Search-as-you-type suggestions (opportunistic lane: empty when busy).
    pub async fn suggestions(&self, query: &str) -> Result<Vec<String>, YouTubeError> {
        let q = validate_query(query)?;
        let web = self.inner.registry().metadata_profile()?.clone();
        let url = suggestions_url(&q, self.inner.api.hl(), self.inner.api.gl());
        match self
            .inner
            .api
            .get_text(&url, &web.user_agent, Lane::Opportunistic, 256 * 1024)
            .await
        {
            Ok(body) => Ok(parse_suggestions(&body)),
            Err(YouTubeError::RateLimited(_)) => Ok(Vec::new()),
            Err(e) => Err(e),
        }
    }

    /// Channel tab (`videos` | `shorts` | `streams` | `playlists` | `about`).
    pub async fn channel(
        &self,
        channel_id_or_handle: &str,
        tab: &str,
        cursor: Option<&str>,
    ) -> Result<TubeChannelDetail, YouTubeError> {
        self.channel_with_lane(channel_id_or_handle, tab, cursor, Lane::Foreground)
            .await
    }

    /// [`Self::channel`] on an explicit politeness lane. Feed pollers use
    /// `("videos", Lane::Background)` as the fallback when the RSS endpoint
    /// is failing (it intermittently answers HTTP 5xx for every channel).
    pub async fn channel_with_lane(
        &self,
        channel_id_or_handle: &str,
        tab: &str,
        cursor: Option<&str>,
        lane: Lane,
    ) -> Result<TubeChannelDetail, YouTubeError> {
        let tab = ChannelTab::parse(tab)?;
        let channel_id = self.inner.resolve_channel_id(channel_id_or_handle).await?;
        let body = match cursor {
            Some(c) => build_continuation_body(validate_cursor(c)?),
            None => build_channel_browse_body(&channel_id, tab),
        };
        let id = channel_id.clone();
        let detail = self
            .inner
            .metadata_call("browse", body, lane, move |json| {
                parse_channel_page(&json, tab, &id)
            })
            .await?;
        if cursor.is_none()
            && detail.channel.name.is_empty()
            && detail.videos.is_empty()
            && detail.playlists.is_empty()
        {
            return Err(YouTubeError::NotFound(format!(
                "channel {channel_id} not found"
            )));
        }
        Ok(detail)
    }

    /// Remote playlist page.
    pub async fn playlist(
        &self,
        playlist_id: &str,
        cursor: Option<&str>,
    ) -> Result<TubeRemotePlaylistDetail, YouTubeError> {
        if !is_valid_yt_playlist_id(playlist_id) {
            return Err(YouTubeError::InvalidInput(format!(
                "invalid playlist id {playlist_id:?}"
            )));
        }
        let body = match cursor {
            Some(c) => build_continuation_body(validate_cursor(c)?),
            None => build_playlist_browse_body(playlist_id),
        };
        let id = playlist_id.to_string();
        self.inner
            .metadata_call("browse", body, Lane::Foreground, move |json| {
                parse_playlist_page(&json, &id)
            })
            .await?
    }

    /// Comment threads (or replies when `cursor` is a replies cursor).
    pub async fn comments(
        &self,
        video_id: &str,
        cursor: Option<&str>,
    ) -> Result<TubeCommentsResponse, YouTubeError> {
        validate_video_id(video_id)?;
        let mut count_text = None;
        let token = match cursor {
            Some(c) => validate_cursor(c)?.to_string(),
            None => {
                let cached = self
                    .cached_watch(video_id)
                    .map(|w| {
                        let player = &w.player;
                        (
                            player.comments_cursor.clone(),
                            player.comments_count_text.clone(),
                        )
                    })
                    .filter(|(token, _)| token.is_some());
                let (token, count) = match cached {
                    Some(found) => found,
                    None => {
                        let next = self.inner.next_info(video_id).await?;
                        (
                            next.comments_cursor.clone(),
                            next.comments_count_text.clone(),
                        )
                    }
                };
                count_text = count;
                token.ok_or_else(|| {
                    YouTubeError::NotFound("comments are disabled or unavailable".into())
                })?
            }
        };
        let id = video_id.to_string();
        let body = build_continuation_body(&token);
        let mut page = self
            .inner
            .metadata_call("next", body, Lane::Foreground, move |json| {
                parse_comments_response(&json, &id)
            })
            .await?;
        if page.total_count_text.is_none() {
            page.total_count_text = count_text;
        }
        Ok(page)
    }

    /// Resolve a pasted YouTube URL / id / handle to a McHub route.
    pub async fn resolve_url(&self, raw_url: &str) -> Result<TubeResolveResponse, YouTubeError> {
        match resolve_url_locally(raw_url)? {
            LocalResolve::Done(r) => Ok(r),
            LocalResolve::NeedsNetwork(url) => {
                self.inner
                    .metadata_call(
                        "navigation/resolve_url",
                        build_resolve_body(&url),
                        Lane::Foreground,
                        |json| parse_resolve_response(&json),
                    )
                    .await?
            }
        }
    }

    /// Fetch + parse a channel's Atom feed (background lane).
    pub async fn fetch_rss(&self, channel_id: &str) -> Result<Vec<RssFeedEntry>, YouTubeError> {
        self.fetch_rss_with_lane(channel_id, Lane::Background).await
    }

    /// [`Self::fetch_rss`] on an explicit lane.
    pub async fn fetch_rss_with_lane(
        &self,
        channel_id: &str,
        lane: Lane,
    ) -> Result<Vec<RssFeedEntry>, YouTubeError> {
        let url = channel_feed_url(channel_id)?;
        let web = self.inner.registry().metadata_profile()?.clone();
        let xml = self
            .inner
            .api
            .get_text(&url, &web.user_agent, lane, MAX_FEED_BYTES)
            .await?;
        parse_youtube_atom_feed(&xml)
    }

    /// Fetch a caption track as cleaned WebVTT (see [`normalize_youtube_vtt`]).
    pub async fn fetch_caption_vtt(&self, caption_url: &str) -> Result<String, YouTubeError> {
        let url = validate_caption_url(caption_url)?;
        let url = with_query_param(&url, "fmt", "vtt");
        let web = self.inner.registry().metadata_profile()?.clone();
        let body = self
            .inner
            .api
            .get_text(
                url.as_str(),
                &web.user_agent,
                Lane::Foreground,
                MAX_CAPTION_BYTES,
            )
            .await?;
        let trimmed = body.trim_start_matches('\u{feff}').trim_start();
        if trimmed.is_empty() {
            return Err(YouTubeError::NotFound(
                "caption track returned no data".into(),
            ));
        }
        if !trimmed.starts_with("WEBVTT") {
            return Err(YouTubeError::Parse("caption response is not WebVTT".into()));
        }
        Ok(normalize_youtube_vtt(trimmed))
    }

    /// Fetch an HLS master/media playlist (validated, redirects restricted).
    /// Returns the body and the final URL (base for relative URIs).
    pub async fn fetch_hls_playlist(
        &self,
        raw_url: &str,
        client: Option<&str>,
    ) -> Result<(String, Url), YouTubeError> {
        let url = validate_hls_manifest_url(raw_url)?;
        let mut req = self.inner.playlist_http.get(url).header("Accept", "*/*");
        if let Some(profile) = client.and_then(|c| self.client_profile(c)) {
            for (k, v) in profile.media_headers() {
                req = req.header(k, v);
            }
        }
        let resp = req.send().await?;
        let status = resp.status().as_u16();
        match classify_media_status(status) {
            MediaStatus::Ok => {}
            MediaStatus::Expired => {
                return Err(YouTubeError::NotFound(format!(
                    "hls playlist HTTP {status}"
                )))
            }
            MediaStatus::RateLimited => {
                return Err(YouTubeError::RateLimited(format!(
                    "hls playlist HTTP {status}"
                )))
            }
            _ => return Err(YouTubeError::Network(format!("hls playlist HTTP {status}"))),
        }
        let final_url = resp.url().clone();
        let body = read_text_limited(resp, MAX_HLS_BYTES).await?;
        Ok((body, final_url))
    }

    /// Cached, still-fresh format for a sealed stream key. Streams that are asked for shortly
    /// before they run out are renewed in the background.
    pub fn lookup_cached_format(
        &self,
        video_id: &str,
        client: &str,
        itag: u32,
        xtags_hash: &str,
    ) -> Option<(MediaFormat, ClientProfile)> {
        let (player, left) = self
            .inner
            .players
            .get_with_left(&(video_id.to_string(), client.to_string()))?;
        let format = find_format(&player, itag, xtags_hash).filter(url_still_fresh)?;
        let profile = self.inner.registry().get(client)?.clone();
        self.inner.renew_if_due(video_id, &profile, &player, left);
        Some((format, profile))
    }

    /// The cached extraction whose URL for this format is exactly the one in `format`.
    fn player_behind(
        &self,
        video_id: &str,
        client: &str,
        format: &MediaFormat,
    ) -> Option<Arc<ExtractedPlayer>> {
        let player = self
            .inner
            .players
            .get(&(video_id.to_string(), client.to_string()))?;
        find_format(&player, format.itag, &format.xtags_hash())
            .is_some_and(|current| current.url == format.url)
            .then_some(player)
    }

    /// Report that YouTube refused (403/410) the media URL in `format`, minted by
    /// `client`. Call it before [`Self::remint_format`] and before evicting the
    /// cached extraction. An expired URL only needs a fresh one. A URL that should
    /// still work means the anonymous session is limited: it is replaced, and if
    /// the new one is refused as well the client goes last in the chain for a while.
    pub fn note_media_refused(&self, video_id: &str, client: &str, format: &MediaFormat) {
        if !url_still_fresh(format) {
            return;
        }
        // Another request may have replaced this URL already.
        let Some(player) = self.player_behind(video_id, client, format) else {
            return;
        };
        let Some(session_at) = player.session_at else {
            return;
        };
        match self
            .inner
            .visitor
            .note_media_refused(session_at, Utc::now())
        {
            MediaRefusal::EarlierSession => {}
            MediaRefusal::Rotating => {
                tracing::info!(
                    client,
                    video_id,
                    "media URL refused; starting a new session"
                );
            }
            MediaRefusal::StillRefused => {
                tracing::warn!(
                    client,
                    video_id,
                    "media URL refused in a new session too; preferring other clients"
                );
                self.inner.media_refused_clients.insert(
                    client.to_string(),
                    (),
                    MEDIA_REFUSED_CLIENT_TTL,
                );
            }
        }
    }

    /// Report that the media URL in `format` was served past the first
    /// [`LIMITED_SESSION_BYTES`]: its session is not a limited one.
    pub fn note_media_served(&self, video_id: &str, client: &str, format: &MediaFormat) {
        if self.inner.visitor.is_media_proven() {
            return;
        }
        let player = self.player_behind(video_id, client, format);
        if let Some(session_at) = player.and_then(|p| p.session_at) {
            self.inner.visitor.note_media_served(session_at);
        }
    }

    /// Re-extract to mint a fresh URL for a format: with the same client unless
    /// its media URLs are being refused, then with the rest of the chain.
    pub async fn remint_format(
        &self,
        video_id: &str,
        client: &str,
        itag: u32,
        xtags_hash: &str,
    ) -> Result<(MediaFormat, ClientProfile), YouTubeError> {
        validate_video_id(video_id)?;
        let registry = self.inner.registry();
        let original = registry
            .get(client)
            .filter(|p| p.role == ClientRole::Player)
            .cloned()
            .ok_or_else(|| {
                YouTubeError::InvalidInput(format!("unknown player client {client:?}"))
            })?;
        // The same itag + xtags is the same encoded file whichever client
        // minted it, so a different client may re-mint it as long as the
        // byte length matches (DASH SegmentBase ranges stay valid).
        let expected_len = self
            .inner
            .players
            .get(&(video_id.to_string(), original.key.clone()))
            .and_then(|p| find_format(&p, itag, xtags_hash))
            .and_then(|f| f.effective_content_length());
        let chain = registry.player_chain(&self.inner.config.clients, self.inner.pot.is_some());
        let mut candidates = remint_candidates(&original, &chain);
        self.inner.put_refused_clients_last(&mut candidates);

        let mut errors = Vec::new();
        let mut attempted = false;
        for profile in candidates {
            if !self.inner.gate.is_available(&profile.key) {
                continue;
            }
            attempted = true;
            let inner = self.inner.clone();
            let vid = video_id.to_string();
            let prof = profile.clone();
            let player = self
                .inner
                .player_flight
                .run((vid.clone(), profile.key.clone()), move || async move {
                    inner
                        .extract_single_client(&vid, &prof, Lane::Playback)
                        .await
                })
                .await;
            match player {
                Ok(player) => match find_format(&player, itag, xtags_hash) {
                    Some(format)
                        if expected_len.is_none()
                            || format.effective_content_length().is_none()
                            || format.effective_content_length() == expected_len =>
                    {
                        return Ok((format, profile));
                    }
                    Some(_) => errors.push(YouTubeError::NotFound(format!(
                        "client {} offers format {itag}/{xtags_hash} with a different length",
                        profile.key
                    ))),
                    None => errors.push(YouTubeError::NotFound(format!(
                        "client {} no longer offers format {itag}/{xtags_hash}",
                        profile.key
                    ))),
                },
                Err(err) if err.is_definitive() => return Err(err),
                Err(err) => errors.push(err),
            }
        }
        if !attempted {
            return Err(YouTubeError::RateLimited(format!(
                "client {client} and its fallbacks are cooling down"
            )));
        }
        Err(crate::error::most_severe(errors))
    }

    /// Ping the PO-token provider (updates the cached health flag and error).
    pub async fn pot_health(&self) -> Option<bool> {
        let pot = self.inner.pot.as_ref()?;
        let outcome = tokio::time::timeout(Duration::from_secs(4), pot.ping()).await;
        let ok = match outcome {
            Ok(Ok(_)) => {
                self.inner.record_pot_status(true, None);
                true
            }
            Ok(Err(err)) => {
                self.inner.record_pot_status(false, Some(err.to_string()));
                false
            }
            Err(_) => {
                self.inner
                    .record_pot_status(false, Some("PO-token provider ping timed out".into()));
                false
            }
        };
        Some(ok)
    }

    /// Cached PO-token provider health; re-pings only when never checked or
    /// older than `max_age`.
    pub async fn pot_health_cached(&self, max_age: Duration) -> Option<bool> {
        self.inner.pot.as_ref()?;
        let fresh = self
            .inner
            .pot_checked_at
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < max_age);
        if fresh {
            return match self.inner.pot_health.load(Ordering::Relaxed) {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            };
        }
        self.pot_health().await
    }

    /// True when the configured player chain is under upstream bot-check /
    /// rate-limit pressure (or every player client is cooling down).
    pub fn player_under_pressure(&self) -> bool {
        let registry = self.inner.registry();
        let chain = registry.player_chain(&self.inner.config.clients, self.inner.pot.is_some());
        let keys: Vec<&str> = chain.iter().map(|p| p.key.as_str()).collect();
        self.inner.gate.has_active_pressure(&keys)
    }

    /// Clear every client's circuit breaker cooldown and failure counters.
    /// Returns how many clients had active cooldown/error state cleared.
    pub fn reset_client_breakers(&self) -> usize {
        self.inner.gate.reset_breakers()
    }

    /// Point-in-time health snapshot (no network I/O).
    pub fn health(&self) -> EngineHealth {
        let inner = &self.inner;
        let registry = inner.registry();
        let mut clients = inner.gate.health_snapshot();
        for entry in &mut clients {
            if let Some(profile) = registry.get(&entry.client) {
                entry.role = Some(match profile.role {
                    ClientRole::Player => "player".to_string(),
                    ClientRole::Metadata => "metadata".to_string(),
                });
            }
        }
        EngineHealth {
            clients,
            jsc_mode: inner.config.jsc_mode.as_str().to_string(),
            pot_configured: inner.pot.is_some(),
            pot_healthy: match inner.pot_health.load(Ordering::Relaxed) {
                1 => Some(true),
                2 => Some(false),
                _ => None,
            },
            pot_last_error: inner
                .pot_last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
            cached_players: inner.players.len(),
            cached_watches: inner.watches.len(),
            cached_preprocessed_players: inner.jsc.cached_players(),
            visitor_data_age_secs: inner.visitor.age_secs(Utc::now()),
            egress_family: inner.config.egress_family.as_str().to_string(),
            foreground_waiters: inner.gate.foreground_waiters(),
            registry_revision: registry.revision().to_string(),
            player_id: inner
                .player_js
                .try_lock()
                .ok()
                .and_then(|c| c.player_id.as_ref().map(|(id, _)| id.clone())),
            last_canary: inner
                .last_canary
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }

    /// End-to-end self test: fresh extraction of the canary video plus a 1 KiB
    /// media range read. When all player clients are cooling down, probes a
    /// single candidate client so admins see the live upstream status (and
    /// immediately heal that client if upstream has recovered).
    pub async fn run_canary(&self) -> Result<CanaryReport, YouTubeError> {
        let started = Instant::now();
        let video_id = self.inner.config.canary_video_id.clone();
        validate_video_id(&video_id)?;
        if self.inner.pot.is_some() {
            let _ = self.pot_health().await;
        }
        let mut report = CanaryReport {
            checked_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            video_id: video_id.clone(),
            ..Default::default()
        };
        let probed = match self.inner.available_player_chain(&video_id) {
            Ok(_) => self
                .extract_watch(&video_id, true)
                .await
                .map(|watch| (watch.player.clone(), watch.client_profile.clone())),
            Err(YouTubeError::RateLimited(_)) => match self.inner.canary_cooldown_probe_client() {
                Some(profile) => self
                    .inner
                    .extract_single_client(&video_id, &profile, Lane::Foreground)
                    .await
                    .map(|player| ((*player).clone(), profile)),
                None => Err(YouTubeError::RateLimited(
                    "all player clients are cooling down after upstream errors".into(),
                )),
            },
            Err(err) => Err(err),
        };
        match probed {
            Ok((player, client_profile)) => {
                let selection = select_formats(&player.formats, self.inner.config.max_height);
                report.client_used = Some(player.client_used.clone());
                report.formats = player.formats.len();
                let probe = selection
                    .audio
                    .iter()
                    .min_by_key(|f| f.bitrate)
                    .or(selection.progressive.as_ref())
                    .or(selection.video.last());
                match probe {
                    Some(format) => {
                        let source = DirectRangeStreamSource::default();
                        let range = RangeRequest {
                            start: 0,
                            end_inclusive: Some(1023),
                        };
                        match source
                            .fetch_range(&self.inner.media_http, format, &client_profile, range)
                            .await
                        {
                            Ok(resp)
                                if classify_media_status(resp.status().as_u16())
                                    == MediaStatus::Ok =>
                            {
                                report.media_ok = Some(true);
                            }
                            Ok(resp) => {
                                report.media_ok = Some(false);
                                report.error =
                                    Some(format!("media probe HTTP {}", resp.status().as_u16()));
                            }
                            Err(e) => {
                                report.media_ok = Some(false);
                                report.error = Some(format!("media probe: {e}"));
                            }
                        }
                    }
                    None => report.error = Some("no probeable format".into()),
                }
                report.ok = report.media_ok == Some(true);
            }
            Err(e) => report.error = Some(e.to_string()),
        }
        report.latency_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        *self
            .inner
            .last_canary
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(report.clone());
        Ok(report)
    }

    /// Raw InnerTube call as the metadata client (probe / fixture capture).
    pub async fn raw_metadata_call(
        &self,
        endpoint: &str,
        body: serde_json::Value,
    ) -> Result<serde_json::Value, YouTubeError> {
        self.inner
            .metadata_call(endpoint, body, Lane::Foreground, |json| json)
            .await
    }

    /// Raw `/player` call as a specific client (probe / fixture capture).
    /// Includes the STS for JS clients; does not decipher.
    pub async fn raw_player_call(
        &self,
        video_id: &str,
        client: &str,
    ) -> Result<serde_json::Value, YouTubeError> {
        validate_video_id(video_id)?;
        let profile = self
            .client_profile(client)
            .ok_or_else(|| YouTubeError::InvalidInput(format!("unknown client {client:?}")))?;
        let sts = if profile.needs_js {
            let variant = profile.player_js_variant.as_deref().unwrap_or("main");
            let script = self.inner.player_script(variant, Lane::Foreground).await?;
            Some(profile.effective_sts(script.sts))
        } else {
            None
        };
        let web = self.inner.registry().metadata_profile()?.clone();
        let call = ApiCall {
            endpoint: "player",
            profile: &profile,
            metadata_profile: &web,
            body: build_player_body(video_id, sts, None),
            lane: Lane::Foreground,
            clock: None,
        };
        let answer = self.inner.api.call(call, |json| json).await?;
        Ok(answer.value)
    }

    /// Current player build id + STS for a variant (probe / diagnostics).
    pub async fn player_build(&self, variant: &str) -> Result<(String, u64, usize), YouTubeError> {
        let script = self.inner.player_script(variant, Lane::Foreground).await?;
        Ok((script.player_id, script.sts, script.js.len()))
    }

    /// Solve challenges against the current player build (probe / diagnostics).
    pub async fn solve_challenges(
        &self,
        variant: &str,
        n: &[String],
        sig: &[String],
    ) -> Result<crate::jsc::JscSolution, YouTubeError> {
        let script = self.inner.player_script(variant, Lane::Foreground).await?;
        let key = format!("{}:{}:{}", script.sts, script.player_id, script.variant);
        self.inner.jsc.solve(&key, &script.js, n, sig).await
    }
}

impl EngineInner {
    fn registry(&self) -> Arc<ClientRegistry> {
        self.maybe_reload_clients();
        self.registry
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn reload_clients(&self) -> Result<String, YouTubeError> {
        let fresh = ClientRegistry::load(self.config.clients_override_file.as_deref())?;
        let revision = fresh.revision().to_string();
        for profile in fresh.player_chain(&self.config.clients, self.pot.is_some()) {
            self.gate.register_client(&profile.key);
        }
        *self.registry.write().unwrap_or_else(|e| e.into_inner()) = Arc::new(fresh);
        Ok(revision)
    }

    /// Hot-reload the override file when its mtime changes (checked ≤ every 30s).
    fn maybe_reload_clients(&self) {
        let Some(path) = self.config.clients_override_file.as_deref() else {
            return;
        };
        let changed = {
            let mut watch = self
                .override_watch
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if watch.last_check.elapsed() < OVERRIDE_CHECK_EVERY {
                return;
            }
            watch.last_check = Instant::now();
            let mtime = std::fs::metadata(path).ok().and_then(|m| m.modified().ok());
            if mtime != watch.mtime {
                watch.mtime = mtime;
                true
            } else {
                false
            }
        };
        if changed {
            match self.reload_clients() {
                Ok(rev) => tracing::info!(revision = %rev, "reloaded tube client override file"),
                Err(e) => {
                    tracing::warn!(error = %e, "tube client override reload failed; keeping previous registry")
                }
            }
        }
    }

    fn record_pot_status(&self, ok: bool, error: Option<String>) {
        self.pot_health
            .store(if ok { 1 } else { 2 }, Ordering::Relaxed);
        *self
            .pot_last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = if ok { None } else { error };
        *self
            .pot_checked_at
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    fn note_client_error(&self, client: &str, err: &YouTubeError) {
        match err {
            YouTubeError::BotCheck(_) => {
                self.visitor.mark_bot_check();
                self.gate.record_failure(client, &err.to_string(), true);
            }
            YouTubeError::RateLimited(msg) if !msg.contains("politeness gate") => {
                self.gate.record_failure(client, &err.to_string(), true);
            }
            YouTubeError::Network(_)
            | YouTubeError::Parse(_)
            | YouTubeError::JscFailed(_)
            | YouTubeError::PotUnavailable(_)
            | YouTubeError::InvalidUpstreamUrl(_) => {
                self.gate.record_failure(client, &err.to_string(), false);
            }
            // Video-specific outcomes say nothing about the client's health.
            _ => {}
        }
    }

    /// Calls `endpoint` as the metadata client and turns the answer into `T` (see
    /// [`InnerTubeApi::call`]).
    async fn metadata_call<T: Send + 'static>(
        &self,
        endpoint: &str,
        body: serde_json::Value,
        lane: Lane,
        read: impl FnOnce(serde_json::Value) -> T + Send + 'static,
    ) -> Result<T, YouTubeError> {
        let registry = self.registry();
        let web = registry.metadata_profile()?.clone();
        if !self.gate.is_available(&web.key) {
            return Err(YouTubeError::RateLimited(
                "metadata client is cooling down after upstream errors".into(),
            ));
        }
        let call = ApiCall {
            endpoint,
            profile: &web,
            metadata_profile: &web,
            body,
            lane,
            clock: None,
        };
        match self.api.call(call, read).await {
            Ok(answer) => {
                self.gate.record_success(&web.key);
                Ok(answer.value)
            }
            Err(err) => {
                self.note_client_error(&web.key, &err);
                Err(err)
            }
        }
    }

    async fn resolve_channel_id(&self, raw: &str) -> Result<String, YouTubeError> {
        let raw = raw.trim();
        if is_valid_yt_channel_id(raw) {
            return Ok(raw.to_string());
        }
        let handle = if raw.starts_with('@') {
            raw.to_string()
        } else {
            format!("@{raw}")
        };
        if !is_valid_yt_handle(&handle) {
            return Err(YouTubeError::InvalidInput(format!(
                "invalid channel id or handle {raw:?}"
            )));
        }
        let key = handle.to_ascii_lowercase();
        if let Some(id) = self.handles.get(&key) {
            return Ok(id);
        }
        let resolved = self
            .metadata_call(
                "navigation/resolve_url",
                build_resolve_body(&format!("https://www.youtube.com/{handle}")),
                Lane::Foreground,
                |json| parse_resolve_response(&json),
            )
            .await??;
        if resolved.kind != "channel" {
            return Err(YouTubeError::NotFound(format!("{handle} is not a channel")));
        }
        self.handles
            .insert(key, resolved.id.clone(), Duration::from_secs(24 * 3600));
        Ok(resolved.id)
    }

    async fn fetch_player_id(&self, lane: Lane) -> Result<String, YouTubeError> {
        let web = self.registry().metadata_profile()?.clone();
        let body = self
            .api
            .get_text(IFRAME_API_URL, &web.user_agent, lane, 512 * 1024)
            .await?;
        extract_player_id(&body)
            .ok_or_else(|| YouTubeError::JscFailed("player id not found in iframe_api".into()))
    }

    async fn player_script(&self, variant: &str, lane: Lane) -> Result<PlayerScript, YouTubeError> {
        let registry = self.registry();
        let path = registry
            .player_variant_path(variant)
            .ok_or_else(|| YouTubeError::JscFailed(format!("unknown player variant {variant:?}")))?
            .to_string();
        let mut cache = self.player_js.lock().await;
        let player_id = match &cache.player_id {
            Some((id, at)) if at.elapsed() < PLAYER_ID_TTL => id.clone(),
            _ => {
                let id = self.fetch_player_id(lane).await?;
                cache.player_id = Some((id.clone(), Instant::now()));
                id
            }
        };
        if let Some(hit) = cache
            .scripts
            .iter()
            .find(|s| s.player_id == player_id && s.variant == variant)
        {
            return Ok(hit.clone());
        }
        let web = registry.metadata_profile()?.clone();
        let url = player_js_url(&player_id, &path)?;
        let js = self
            .api
            .get_text(&url, &web.user_agent, lane, MAX_PLAYER_JS_BYTES)
            .await?;
        let sts = extract_sts(&js).ok_or_else(|| {
            YouTubeError::JscFailed("signatureTimestamp not found in player".into())
        })?;
        let script = PlayerScript {
            player_id,
            variant: variant.to_string(),
            js: Arc::new(js),
            sts,
        };
        cache.scripts.push_back(script.clone());
        while cache.scripts.len() > PLAYER_SCRIPT_CACHE {
            cache.scripts.pop_front();
        }
        Ok(script)
    }

    fn invalidate_player_id(&self) {
        if let Ok(mut cache) = self.player_js.try_lock() {
            cache.player_id = None;
        }
    }

    /// One `/player` extraction with one client (no fallback). `clock` starts when the client
    /// is asked.
    async fn extract_player_for(
        &self,
        video_id: &str,
        profile: &ClientProfile,
        lane: Lane,
        clock: Option<&AttemptClock>,
    ) -> Result<ExtractedPlayer, YouTubeError> {
        let registry = self.registry();
        let web = registry.metadata_profile()?.clone();
        if profile.needs_pot && self.pot.is_none() {
            return Err(YouTubeError::PotUnavailable(format!(
                "{} requires a PO token provider",
                profile.key
            )));
        }
        let mut script = None;
        let sts = if profile.needs_js {
            if !self.jsc.is_enabled() {
                return Err(YouTubeError::JscFailed(format!(
                    "{} needs the JS solver (TUBE_JSC=off)",
                    profile.key
                )));
            }
            let variant = profile.player_js_variant.as_deref().unwrap_or("main");
            let s = self.player_script(variant, lane).await?;
            let sts = profile.effective_sts(s.sts);
            script = Some(s);
            Some(sts)
        } else {
            None
        };

        let (player_pot, gvs_pot) = match (&self.pot, profile.needs_pot) {
            (Some(pot), true) => {
                let session = self.api.visitor_session(&web).await.ok_or_else(|| {
                    YouTubeError::PotUnavailable("no visitorData to bind a GVS token".into())
                })?;
                let visitor = session.visitor_data;
                let ctx = profile.context_json(self.api.hl(), self.api.gl(), Some(&visitor));
                let gvs = pot.get_pot(&visitor, Some(&ctx)).await;
                match &gvs {
                    Ok(_) => self.record_pot_status(true, None),
                    Err(e) => self.record_pot_status(false, Some(e.to_string())),
                }
                let player = pot
                    .get_pot(video_id, Some(&ctx))
                    .await
                    .ok()
                    .map(|t| t.token);
                (player, Some(gvs?.token))
            }
            _ => (None, None),
        };

        let body = build_player_body(video_id, sts, player_pot.as_deref());
        let call = ApiCall {
            endpoint: "player",
            profile,
            metadata_profile: &web,
            body,
            lane,
            clock,
        };
        let id = video_id.to_string();
        let answer = self
            .api
            .call(call, move |json| {
                check_playability(&json)?;
                parse_player_response(&json, &id)
            })
            .await
            .map_err(|e| client_rejection(&profile.key, e))?;
        let parsed = answer.value?;

        let n = parsed.n_challenges();
        let sig = parsed.sig_challenges();
        let solution = match (&script, n.is_empty() && sig.is_empty()) {
            (Some(s), false) => {
                let key = format!("{}:{}:{}", s.sts, s.player_id, s.variant);
                match self.jsc.solve(&key, &s.js, &n, &sig).await {
                    Ok(sol) => Some(sol),
                    Err(e) => {
                        // A new player build may have rolled out: refetch next time.
                        self.invalidate_player_id();
                        return Err(e);
                    }
                }
            }
            _ => None,
        };
        let formats = finalize_formats(
            &parsed.formats,
            solution.as_ref(),
            gvs_pot.as_deref(),
            profile.needs_js,
        );
        if formats.is_empty() && parsed.hls_manifest_url.is_none() {
            return Err(YouTubeError::NoPlayableFormats);
        }
        let now = Utc::now();
        let expires_at: DateTime<Utc> =
            now + chrono::Duration::seconds(parsed.expires_in_secs.min(86_400) as i64);
        Ok(ExtractedPlayer {
            video: parsed.video,
            description: parsed.description,
            formats,
            captions: parsed.captions,
            chapters: Vec::new(),
            storyboard: parsed.storyboard,
            hls_manifest_url: parsed.hls_manifest_url,
            expires_at,
            expires_in_secs: parsed.expires_in_secs,
            session_at: answer.session_at,
            client_used: profile.key.clone(),
            is_live: parsed.is_live,
            is_upcoming: parsed.is_upcoming,
            live: parsed.live,
            is_made_for_kids: parsed.is_made_for_kids,
            quality_note: None,
            like_count: None,
            upload_date: parsed.upload_date,
            keywords: parsed.keywords,
            related: Vec::new(),
            comments_cursor: None,
            comments_count_text: None,
            subscriber_count_text: None,
        })
    }

    fn note_served(&self, video_id: &str, profile: &ClientProfile) {
        if profile.reextract_unstable {
            self.unstable_served
                .insert(video_id.to_string(), (), UNSTABLE_SERVED_TTL);
        }
    }

    /// Single client + breaker bookkeeping.
    async fn ask_client(
        &self,
        video_id: &str,
        profile: &ClientProfile,
        lane: Lane,
    ) -> Result<ExtractedPlayer, YouTubeError> {
        let result = self.extract_player_for(video_id, profile, lane, None).await;
        match &result {
            Ok(_) => self.gate.record_success(&profile.key),
            Err(err) => self.note_client_error(&profile.key, err),
        }
        result
    }

    /// [`Self::ask_client`] + player cache (used by re-minting).
    async fn extract_single_client(
        &self,
        video_id: &str,
        profile: &ClientProfile,
        lane: Lane,
    ) -> PlayerResult {
        let player = self.ask_client(video_id, profile, lane).await?;
        Ok(self.cache_player(video_id, profile, player))
    }

    /// Stable: keeps the order within the refused and the other clients.
    fn put_refused_clients_last(&self, chain: &mut [ClientProfile]) {
        chain.sort_by_key(|p| self.media_refused_clients.get(&p.key).is_some());
    }

    /// Available player clients for `video_id` in fallback order, or an
    /// immediate `InvalidInput` / `RateLimited` error when none can be tried.
    fn available_player_chain(
        &self,
        video_id: &str,
    ) -> Result<(Vec<ClientProfile>, usize), YouTubeError> {
        let registry = self.registry();
        let chain = registry.player_chain(&self.config.clients, self.pot.is_some());
        if chain.is_empty() {
            return Err(YouTubeError::InvalidInput(
                "no usable player clients configured".into(),
            ));
        }
        let mut available: Vec<ClientProfile> = chain
            .iter()
            .filter(|p| self.gate.is_available(&p.key))
            .cloned()
            .collect();
        if self.unstable_served.get(&video_id.to_string()).is_some() {
            // Stable sort: keeps chain order within each group.
            available.sort_by_key(|p| p.reextract_unstable);
        }
        self.put_refused_clients_last(&mut available);
        if available.is_empty() {
            return Err(YouTubeError::RateLimited(
                "all player clients are cooling down after upstream errors".into(),
            ));
        }
        Ok((available, chain.len()))
    }

    /// Pick a single candidate client for an explicit admin canary probe while
    /// all player clients are cooling down: prefer a healthy PO-token client
    /// first, otherwise the client whose cooldown expires soonest.
    fn canary_cooldown_probe_client(&self) -> Option<ClientProfile> {
        let registry = self.registry();
        let chain = registry.player_chain(&self.config.clients, self.pot.is_some());
        if self.pot.is_some() && self.pot_health.load(Ordering::Relaxed) == 1 {
            if let Some(pot_client) = chain.iter().find(|p| p.needs_pot) {
                return Some(pot_client.clone());
            }
        }
        let keys: Vec<&str> = chain.iter().map(|p| p.key.as_str()).collect();
        if let Some(key) = self.gate.earliest_open_client(&keys) {
            if let Some(profile) = chain.into_iter().find(|p| p.key == key) {
                return Some(profile);
            }
        }
        registry
            .player_chain(&self.config.clients, self.pot.is_some())
            .into_iter()
            .next()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::LiveFacts;

    fn offline_engine() -> YouTubeEngine {
        YouTubeEngine::new(YouTubeEngineConfig {
            jsc_mode: JscMode::Off,
            ..Default::default()
        })
        .expect("engine builds without network")
    }

    #[tokio::test]
    async fn constructs_and_reports_health() {
        let engine = offline_engine();
        let health = engine.health();
        assert_eq!(health.jsc_mode, "off");
        assert!(!health.pot_configured);
        assert_eq!(health.egress_family, "ipv4");
        let clients: Vec<&str> = health.clients.iter().map(|c| c.client.as_str()).collect();
        for key in [
            "visionos",
            "ios_producer",
            "tv_samsung",
            "tv_downgraded",
            "web",
        ] {
            assert!(clients.contains(&key), "{key} registered");
        }
        assert!(health.clients.iter().all(|c| c.healthy));
        assert_eq!(health.cached_players, 0);
    }

    #[tokio::test]
    async fn input_validation_happens_before_network() {
        let engine = offline_engine();
        assert!(matches!(
            engine.extract_watch("bad", false).await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine.search("  ", "", None).await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine.search("rust", "bogus", None).await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine.search("rust", "", Some("bad cursor!")).await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine.channel("not a channel!", "videos", None).await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine
                .channel("UC_x5XG1OV2P6uZZ5FSM9Ttw", "community", None)
                .await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine.playlist("x", None).await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine.comments("bad", None).await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine.fetch_rss("nope").await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(matches!(
            engine
                .fetch_caption_vtt("https://evil.example/api/timedtext")
                .await,
            Err(YouTubeError::InvalidUpstreamUrl(_))
        ));
        assert!(matches!(
            engine
                .fetch_hls_playlist("https://evil.example/x.m3u8", None)
                .await,
            Err(YouTubeError::InvalidUpstreamUrl(_))
        ));
        assert!(matches!(
            engine.remint_format("dQw4w9WgXcQ", "web", 140, "0").await,
            Err(YouTubeError::InvalidInput(_))
        ));
        assert!(engine
            .lookup_cached_format("dQw4w9WgXcQ", "visionos", 140, "0")
            .is_none());
    }

    #[tokio::test]
    async fn local_url_resolution_needs_no_network() {
        let engine = offline_engine();
        let r = engine
            .resolve_url("https://youtu.be/dQw4w9WgXcQ")
            .await
            .unwrap();
        assert_eq!(r.target_path, "/tube/watch/dQw4w9WgXcQ");
    }

    #[test]
    fn remint_prefers_stable_clients_for_unstable_originals() {
        let registry = ClientRegistry::builtin().unwrap();
        let chain = registry.player_chain(&[], false);
        let keys = |v: Vec<ClientProfile>| v.into_iter().map(|p| p.key).collect::<Vec<_>>();

        let downgraded = registry.get("tv_downgraded").unwrap().clone();
        assert!(downgraded.reextract_unstable);
        let order = keys(remint_candidates(&downgraded, &chain));
        assert_eq!(order.last().map(String::as_str), Some("tv_downgraded"));
        assert_eq!(order.first().map(String::as_str), Some("visionos"));
        assert_eq!(order.iter().filter(|k| *k == "tv_downgraded").count(), 1);

        let visionos = registry.get("visionos").unwrap().clone();
        let order = keys(remint_candidates(&visionos, &chain));
        assert_eq!(order.first().map(String::as_str), Some("visionos"));
        assert_eq!(order.iter().filter(|k| *k == "visionos").count(), 1);
        assert!(
            !order.iter().any(|k| k == "mweb"),
            "POT clients need a provider"
        );
    }

    #[test]
    fn only_playable_results_stop_the_chain() {
        let mut player = ExtractedPlayer::default();
        let progressive = crate::innertube::player::parse_format(
            &serde_json::json!({
                "itag": 18,
                "url": "https://rr1---sn-x.googlevideo.com/videoplayback?itag=18",
                "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                "width": 640, "height": 360, "contentLength": "1000"
            }),
            true,
        )
        .unwrap()
        .format;
        player.formats = vec![progressive];
        assert!(!is_full_quality(&player));
        player.is_live = true;
        player.live = Some(LiveFacts::default());
        assert!(
            !is_full_quality(&player),
            "no player can follow a broadcast through a progressive file"
        );
        player.hls_manifest_url = Some("https://manifest.googlevideo.com/x".into());
        assert!(is_full_quality(&player));

        player.hls_manifest_url = None;
        let segmented = |itag: u32, mime: &str| {
            let format = serde_json::json!({
                "itag": itag,
                "url": format!("https://rr1---sn-x.googlevideo.com/videoplayback?itag={itag}"),
                "mimeType": mime,
                "targetDurationSec": 5,
            });
            crate::innertube::player::parse_format(&format, false)
                .unwrap()
                .format
        };
        player.formats = vec![segmented(136, "video/mp4; codecs=\"avc1.4d401f\"")];
        assert!(!is_full_quality(&player), "picture without sound");
        player
            .formats
            .push(segmented(140, "audio/mp4; codecs=\"mp4a.40.2\""));
        assert!(is_full_quality(&player));
        player.is_live = false;
        assert!(
            is_full_quality(&player),
            "a broadcast that just ended plays from its segments"
        );
        player.live = None;
        assert!(!is_full_quality(&player));
    }

    #[test]
    fn chain_error_aggregation() {
        let unavailable = || YouTubeError::Playability {
            status: "ERROR".into(),
            reason: "Video unavailable".into(),
        };
        assert!(matches!(
            aggregate_chain_errors(vec![unavailable(), unavailable()]),
            YouTubeError::NotFound(_)
        ));
        assert!(matches!(
            aggregate_chain_errors(vec![unavailable(), YouTubeError::Network("x".into())]),
            YouTubeError::Playability { .. }
        ));
        let reload = || YouTubeError::Playability {
            status: "UNPLAYABLE".into(),
            reason: "The page needs to be reloaded.".into(),
        };
        assert!(
            matches!(
                aggregate_chain_errors(vec![unavailable(), reload(), reload()]),
                YouTubeError::NotFound(_)
            ),
            "a client that refuses to answer does not contradict the others"
        );
        assert_eq!(
            aggregate_chain_errors(vec![reload(), YouTubeError::Network("x".into())]).kind(),
            "network"
        );
        assert_eq!(
            aggregate_chain_errors(vec![reload()]).http_status_hint(),
            503
        );
    }

    #[test]
    fn next_merge_prefers_richer_metadata() {
        let mut player = ExtractedPlayer {
            video: mchub_models::TubeVideoSummary {
                video_id: "dQw4w9WgXcQ".into(),
                title: "Player title".into(),
                ..Default::default()
            },
            expires_at: Utc::now(),
            ..Default::default()
        };
        let next = NextInfo {
            title: Some("Next title".into()),
            published_text: Some("Oct 25, 2009".into()),
            like_count: Some(42),
            description: Some("desc".into()),
            related: vec![
                mchub_models::TubeVideoSummary {
                    video_id: "dQw4w9WgXcQ".into(),
                    ..Default::default()
                },
                mchub_models::TubeVideoSummary {
                    video_id: "abcdefghijk".into(),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        merge_next(&mut player, next);
        assert_eq!(player.video.title, "Player title");
        assert_eq!(player.like_count, Some(42));
        assert_eq!(player.description, "desc");
        assert_eq!(player.related.len(), 1, "self-reference removed");
        assert_eq!(player.video.published_text.as_deref(), Some("Oct 25, 2009"));
    }

    #[tokio::test]
    async fn build_watch_short_circuits_when_all_player_clients_cooling_down() {
        let engine = offline_engine();
        for key in ["visionos", "ios_producer", "tv_samsung", "tv_downgraded"] {
            engine.gate().record_failure(key, "bot check", true);
        }
        assert!(engine.player_under_pressure());
        // Metadata (`web`) is still healthy, yet `extract_watch` fails
        // immediately without invoking `/next`.
        assert!(engine.gate().is_available("web"));
        let err = engine
            .extract_watch("dQw4w9WgXcQ", false)
            .await
            .unwrap_err();
        assert!(matches!(err, YouTubeError::RateLimited(_)), "{err:?}");
        // Roles are populated in health snapshots.
        let health = engine.health();
        assert_eq!(
            health
                .clients
                .iter()
                .find(|c| c.client == "web")
                .and_then(|c| c.role.as_deref()),
            Some("metadata")
        );
        assert_eq!(
            health
                .clients
                .iter()
                .find(|c| c.client == "visionos")
                .and_then(|c| c.role.as_deref()),
            Some("player")
        );
        // Resetting breakers clears pressure and restores availability.
        assert_eq!(engine.reset_client_breakers(), 4);
        assert!(!engine.player_under_pressure());
        assert!(engine.gate().is_available("visionos"));
    }

    /// Puts an extraction by `client` in the cache, as if it had just been made.
    fn seed_player(
        engine: &YouTubeEngine,
        video_id: &str,
        client: &str,
        url_tag: &str,
    ) -> MediaFormat {
        let expire = Utc::now().timestamp() + 21_600;
        let format = crate::innertube::player::parse_format(
            &serde_json::json!({
                "itag": 140,
                "url": format!("https://rr1---sn-test.googlevideo.com/videoplayback?itag=140&expire={expire}&tag={url_tag}"),
                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                "bitrate": 128000,
                "contentLength": "3400000",
            }),
            false,
        )
        .expect("format")
        .format;
        let session = engine.visitor_session().snapshot();
        let player = ExtractedPlayer {
            formats: vec![format.clone()],
            expires_at: Utc::now() + chrono::Duration::seconds(21_600),
            expires_in_secs: 21_600,
            session_at: session.map(|s| s.updated_at),
            client_used: client.into(),
            ..Default::default()
        };
        engine.inner.players.insert(
            (video_id.to_string(), client.to_string()),
            Arc::new(player),
            Duration::from_secs(60),
        );
        format
    }

    /// YouTube limits some anonymous sessions to the first part of every file.
    #[tokio::test]
    async fn refused_media_gets_a_new_session_and_then_another_client() {
        let engine = offline_engine();
        let visitor = engine.visitor_session();
        assert!(visitor.seed_visitor_data("CgtUZXN0VmlzaXRvcjEyMw", Utc::now()));
        let vid = "Refused0001";
        let first = "visionos";
        let limited = seed_player(&engine, vid, first, "limited");

        // An expired URL, or one that was replaced already, only needs a fresh URL.
        let mut expired = limited.clone();
        expired.url = expired.url.replace("expire=", "expire=1&was=");
        engine.note_media_refused(vid, first, &expired);
        let mut replaced = limited.clone();
        replaced.url.push_str("&replaced=1");
        engine.note_media_refused(vid, first, &replaced);
        engine.note_media_refused("Unknown0001", first, &limited);
        assert!(!visitor.needs_rotation(Utc::now()));

        // Refused while still valid: a new session, the same client.
        engine.note_media_refused(vid, first, &limited);
        assert!(visitor.needs_rotation(Utc::now()));
        assert!(visitor.seed_visitor_data("CgtOZXdWaXNpdG9yMTIzNA", Utc::now()));
        let chain = |engine: &YouTubeEngine| -> Vec<String> {
            let (chain, _) = engine.inner.available_player_chain(vid).unwrap();
            chain.into_iter().map(|p| p.key).collect()
        };
        assert_eq!(chain(&engine)[0], first);

        // Refused in the new session too: that client goes last, for every video.
        let again = seed_player(&engine, vid, first, "again");
        engine.note_media_refused(vid, first, &again);
        assert!(!visitor.needs_rotation(Utc::now()));
        let after = chain(&engine);
        assert_ne!(after[0], first);
        assert_eq!(after.last().map(String::as_str), Some(first));
    }

    #[tokio::test]
    async fn media_served_by_the_current_url_proves_the_session() {
        let engine = offline_engine();
        let visitor = engine.visitor_session();
        assert!(visitor.seed_visitor_data("CgtUZXN0VmlzaXRvcjEyMw", Utc::now()));
        let format = seed_player(&engine, "Served00001", "visionos", "a");
        let mut other = format.clone();
        other.url.push_str("&other=1");
        engine.note_media_served("Served00001", "visionos", &other);
        assert!(!visitor.is_media_proven());
        engine.note_media_served("Served00001", "visionos", &format);
        assert!(visitor.is_media_proven());
    }
}
