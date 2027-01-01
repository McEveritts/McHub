//! Live verification probe for the native YouTube engine (Phase 0 gates).
//!
//! Built behind `--features probe`:
//!
//! ```text
//! cargo run -p mchub-youtube --features probe --bin tube-probe -- --gate all
//! ```
//!
//! Prints a JSON summary (`{"ok":..,"gates":[..]}`) to stdout and exits `0`
//! when every executed gate passed, `1` otherwise, `2` on usage errors.
//! The binary doubles as the out-of-process JSC worker (`tube-probe jsc-worker`)
//! so `--jsc subprocess` exercises the exact production isolation path.

#![forbid(unsafe_code)]

use chrono::{SecondsFormat, Utc};
use mchub_youtube::clients::ClientProfile;
use mchub_youtube::egress::{build_innertube_client, is_forbidden_ip};
use mchub_youtube::formats::{FormatKind, MediaFormat, MpdTextTrack, RangeRequest};
use mchub_youtube::innertube::browse::{
    build_channel_browse_body, build_continuation_body, ChannelTab,
};
use mchub_youtube::innertube::comments::extract_comments_token_from_next;
use mchub_youtube::innertube::player::{build_next_body, finalize_formats, parse_player_response};
use mchub_youtube::innertube::search::{build_search_body, search_params};
use mchub_youtube::innertube::transport::HttpTransport;
use mchub_youtube::jsc::verify_ejs_pins;
use mchub_youtube::rss::channel_feed_url;
use mchub_youtube::session::{bootstrap_visitor_data, is_plausible_visitor_data};
use mchub_youtube::{
    classify_media_status, run_jsc_worker_stdio, validate_googlevideo_url, validate_yt_image_url,
    DirectRangeStreamSource, EgressFamily, ExtractedWatch, FilteringResolver, JscMode, Lane,
    MediaStatus, MusicClient, StreamSource, YouTubeEngine, YouTubeEngineConfig, JSC_WORKER_ARG,
};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::time::Instant;

const MAX_CHALLENGES: usize = 64;
const MAX_MEDIA_PROBES: usize = 6;

const USAGE: &str = "\
tube-probe — live verification of the McHub native YouTube engine

USAGE:
    tube-probe [OPTIONS]
    tube-probe jsc-worker            (internal: out-of-process solver)

OPTIONS:
    --gate <list>            all | g1..g9 | canary | clients | stability | music | ranges,
                             comma separated
                             [default: all = g1..g9]
    --video <id>             video for player/media/music gates [default: jNQXAC9IVRw]
    --video2 <id>            second video for the stability gate [default: dQw4w9WgXcQ]
    --channel <UC id>        channel for browse/RSS gates [default: UC_x5XG1OV2P6uZZ5FSM9Ttw]
    --handle <@handle>       handle for network URL resolution [default: @YouTube]
    --playlist <id>          playlist for G7 (default: first playlist of --channel)
    --query <text>           search query for G7/music [default: rust programming language]
    --family <ipv4|ipv6|any> egress family [default: ipv4]
    --jsc <mode>             subprocess | inprocess | off [default: subprocess]
    --clients <a,b,..>       player chain [default: built-in chain]
    --clients-override <f>   JSON override file for the client registry
    --pot <url>              PO-token provider base URL
    --pot-allow-remote       allow a non-loopback PO-token provider
    --max-height <px>        DASH quality cap, 0 = uncapped [default: 0]
    --save-fixtures <dir>    write raw upstream responses (public IP redacted)
    --compact                single-line JSON output
    -h, --help               print this help
";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Gate {
    G1,
    G2,
    G3,
    G4,
    G5,
    G6,
    G7,
    G8,
    G9,
    Canary,
    Clients,
    Stability,
    Music,
    Ranges,
}

impl Gate {
    const ALL: [Gate; 9] = [
        Gate::G1,
        Gate::G2,
        Gate::G3,
        Gate::G4,
        Gate::G5,
        Gate::G6,
        Gate::G7,
        Gate::G8,
        Gate::G9,
    ];

    fn parse(raw: &str) -> Option<Self> {
        Some(match raw.trim().to_ascii_lowercase().as_str() {
            "g1" | "1" => Gate::G1,
            "g2" | "2" => Gate::G2,
            "g3" | "3" => Gate::G3,
            "g4" | "4" => Gate::G4,
            "g5" | "5" => Gate::G5,
            "g6" | "6" => Gate::G6,
            "g7" | "7" => Gate::G7,
            "g8" | "8" => Gate::G8,
            "g9" | "9" => Gate::G9,
            "canary" => Gate::Canary,
            "clients" => Gate::Clients,
            "stability" => Gate::Stability,
            "music" => Gate::Music,
            "ranges" => Gate::Ranges,
            _ => return None,
        })
    }

    fn id(self) -> &'static str {
        match self {
            Gate::G1 => "g1",
            Gate::G2 => "g2",
            Gate::G3 => "g3",
            Gate::G4 => "g4",
            Gate::G5 => "g5",
            Gate::G6 => "g6",
            Gate::G7 => "g7",
            Gate::G8 => "g8",
            Gate::G9 => "g9",
            Gate::Canary => "canary",
            Gate::Clients => "clients",
            Gate::Stability => "stability",
            Gate::Music => "music",
            Gate::Ranges => "ranges",
        }
    }

    fn name(self) -> &'static str {
        match self {
            Gate::G1 => "egress family pin + private-address DNS filtering",
            Gate::G2 => "visitorData bootstrap",
            Gate::G3 => "no-JS player clients return direct, playable URLs",
            Gate::G4 => "player JS discovery + EJS n/sig solving",
            Gate::G5 => "DASH MPD synthesis",
            Gate::G6 => "googlevideo range fetch (container magic bytes)",
            Gate::G7 => "metadata endpoints (search/next/channel/playlist/comments/resolve)",
            Gate::G8 => "manual browser playback",
            Gate::G9 => "channel RSS feed",
            Gate::Canary => "engine canary (extract + 1 KiB media read)",
            Gate::Clients => "client identity matrix (raw /player status per chain client)",
            Gate::Stability => "re-extraction after playback (remint path) per chain client",
            Gate::Music => "YouTube Music transport + audio-only extraction + HTTP 206 range read",
            Gate::Ranges => "whole-file playability (start, middle and end of audio and video)",
        }
    }
}

#[derive(Debug)]
struct Args {
    gates: Vec<Gate>,
    video: String,
    video2: String,
    channel: String,
    handle: String,
    playlist: Option<String>,
    query: String,
    family: EgressFamily,
    jsc: JscMode,
    clients: Option<Vec<String>>,
    clients_override: Option<PathBuf>,
    pot: Option<String>,
    pot_allow_remote: bool,
    max_height: u16,
    save_fixtures: Option<PathBuf>,
    compact: bool,
}

impl Default for Args {
    fn default() -> Self {
        Self {
            gates: Gate::ALL.to_vec(),
            video: "jNQXAC9IVRw".into(),
            video2: "dQw4w9WgXcQ".into(),
            channel: "UC_x5XG1OV2P6uZZ5FSM9Ttw".into(),
            handle: "@YouTube".into(),
            playlist: None,
            query: "rust programming language".into(),
            family: EgressFamily::Ipv4,
            jsc: JscMode::Subprocess,
            clients: None,
            clients_override: None,
            pot: None,
            pot_allow_remote: false,
            max_height: 0,
            save_fixtures: None,
            compact: false,
        }
    }
}

enum ParseOutcome {
    Run(Box<Args>),
    Help,
}

fn parse_args(argv: Vec<String>) -> Result<ParseOutcome, String> {
    let mut args = Args::default();
    let mut it = argv.into_iter();
    while let Some(flag) = it.next() {
        let mut value = |name: &str| it.next().ok_or_else(|| format!("{name} requires a value"));
        match flag.as_str() {
            "-h" | "--help" => return Ok(ParseOutcome::Help),
            "--gate" | "--gates" => {
                let raw = value(&flag)?;
                let mut set = BTreeSet::new();
                for part in raw.split(',').filter(|p| !p.trim().is_empty()) {
                    if part.trim().eq_ignore_ascii_case("all") {
                        set.extend(Gate::ALL);
                    } else {
                        set.insert(
                            Gate::parse(part).ok_or_else(|| format!("unknown gate {part:?}"))?,
                        );
                    }
                }
                if set.is_empty() {
                    return Err("--gate needs at least one gate".into());
                }
                args.gates = set.into_iter().collect();
            }
            "--video" => args.video = value(&flag)?,
            "--video2" => args.video2 = value(&flag)?,
            "--channel" => args.channel = value(&flag)?,
            "--handle" => args.handle = value(&flag)?,
            "--playlist" => args.playlist = Some(value(&flag)?),
            "--query" => args.query = value(&flag)?,
            "--family" => {
                let raw = value(&flag)?;
                if !matches!(raw.to_ascii_lowercase().as_str(), "ipv4" | "ipv6" | "any") {
                    return Err(format!("--family must be ipv4, ipv6 or any (got {raw:?})"));
                }
                args.family = EgressFamily::parse(&raw);
            }
            "--jsc" => {
                let raw = value(&flag)?;
                let norm = raw.to_ascii_lowercase().replace(['-', '_'], "");
                if !matches!(norm.as_str(), "subprocess" | "inprocess" | "off") {
                    return Err(format!(
                        "--jsc must be subprocess, inprocess or off (got {raw:?})"
                    ));
                }
                args.jsc = JscMode::parse(&raw);
            }
            "--clients" => {
                let list: Vec<String> = value(&flag)?
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                args.clients = Some(list);
            }
            "--clients-override" => args.clients_override = Some(PathBuf::from(value(&flag)?)),
            "--pot" => args.pot = Some(value(&flag)?),
            "--pot-allow-remote" => args.pot_allow_remote = true,
            "--max-height" => {
                let raw = value(&flag)?;
                args.max_height = raw
                    .parse()
                    .map_err(|_| format!("--max-height must be 0..=65535 (got {raw:?})"))?;
            }
            "--save-fixtures" => args.save_fixtures = Some(PathBuf::from(value(&flag)?)),
            "--compact" => args.compact = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    Ok(ParseOutcome::Run(Box::new(args)))
}

fn main() {
    if std::env::args().nth(1).as_deref() == Some(JSC_WORKER_ARG) {
        std::process::exit(run_jsc_worker_stdio());
    }
    let args = match parse_args(std::env::args().skip(1).collect()) {
        Ok(ParseOutcome::Run(args)) => *args,
        Ok(ParseOutcome::Help) => {
            print!("{USAGE}");
            return;
        }
        Err(e) => {
            eprintln!("error: {e}\n\n{USAGE}");
            std::process::exit(2);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("error: cannot start tokio runtime: {e}");
            std::process::exit(2);
        }
    };
    let code = runtime.block_on(run(args));
    std::process::exit(code);
}

struct Ctx {
    args: Args,
    engine: YouTubeEngine,
    watch: Option<Result<ExtractedWatch, String>>,
}

impl Ctx {
    fn registry_chain(&self) -> Vec<ClientProfile> {
        let requested = self.args.clients.clone().unwrap_or_default();
        self.engine
            .client_registry()
            .player_chain(&requested, self.args.pot.is_some())
    }

    async fn watch(&mut self) -> Result<ExtractedWatch, String> {
        if self.watch.is_none() {
            let result = self
                .engine
                .extract_watch(&self.args.video, true)
                .await
                .map(|watch| (*watch).clone())
                .map_err(err_str);
            if let (Ok(w), Some(_)) = (&result, &self.args.save_fixtures) {
                if let Ok(v) = serde_json::to_value(w.to_watch_response()) {
                    self.save_json("watch_response.json", &v);
                }
            }
            self.watch = Some(result);
        }
        self.watch
            .clone()
            .unwrap_or_else(|| Err("watch extraction did not run".into()))
    }

    fn save_json(&self, name: &str, value: &Value) {
        let text = serde_json::to_string_pretty(value).unwrap_or_default();
        self.save_text(name, &text);
    }

    fn save_text(&self, name: &str, text: &str) {
        let Some(dir) = &self.args.save_fixtures else {
            return;
        };
        if let Err(e) = std::fs::create_dir_all(dir) {
            eprintln!("warn: cannot create fixture dir {}: {e}", dir.display());
            return;
        }
        let path = dir.join(name);
        if let Err(e) = std::fs::write(&path, redact(text)) {
            eprintln!("warn: cannot write {}: {e}", path.display());
        } else {
            eprintln!("  saved {}", path.display());
        }
    }
}

/// Signed googlevideo URLs embed the caller's public IP (`ip=` / `/ip/`).
fn redact(text: &str) -> String {
    static IP_RE: OnceLock<Regex> = OnceLock::new();
    let re = IP_RE.get_or_init(|| {
        Regex::new(r"((?:[?&/]|%26|%3[Ff]|\\u0026)ip(?:=|%3[Dd]|/))(?:[0-9A-Fa-f.:]|%3[Aa])+")
            .expect("static redaction regex")
    });
    re.replace_all(text, "${1}0.0.0.0").into_owned()
}

fn err_str(e: impl std::fmt::Display) -> String {
    e.to_string()
}

fn ms_since(start: Instant) -> u64 {
    u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX)
}

async fn run(args: Args) -> i32 {
    let config = YouTubeEngineConfig {
        egress_family: args.family,
        clients: args
            .clients
            .clone()
            .unwrap_or_else(|| YouTubeEngineConfig::anonymous().clients),
        clients_override_file: args.clients_override.clone(),
        jsc_mode: args.jsc,
        jsc_worker_exe: std::env::current_exe().ok(),
        pot_provider_url: args.pot.clone(),
        pot_allow_remote: args.pot_allow_remote,
        // Probe runs are short: allow a slightly higher burst rate.
        innertube_rps: 3.0,
        background_rps: 1.0,
        max_height: args.max_height,
        canary_video_id: args.video.clone(),
        music_canary_query: args.query.clone(),
        music_canary_video_id: args.video.clone(),
        ..YouTubeEngineConfig::anonymous()
    };
    let started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let engine = match YouTubeEngine::new(config) {
        Ok(engine) => engine,
        Err(e) => {
            let summary = json!({ "ok": false, "started_at": started_at, "error": format!("engine init failed: {e}") });
            println!("{summary}");
            return 1;
        }
    };
    let gates = args.gates.clone();
    let compact = args.compact;
    let mut ctx = Ctx {
        args,
        engine,
        watch: None,
    };

    let mut results = Vec::new();
    let mut all_ok = true;
    for gate in gates {
        eprintln!("[{}] {}", gate.id(), gate.name());
        let t0 = Instant::now();
        let outcome = match gate {
            Gate::G1 => gate_g1(&ctx).await,
            Gate::G2 => gate_g2(&ctx).await,
            Gate::G3 => gate_g3(&ctx).await,
            Gate::G4 => gate_g4(&ctx).await,
            Gate::G5 => gate_g5(&mut ctx).await,
            Gate::G6 => gate_g6(&mut ctx).await,
            Gate::G7 => gate_g7(&mut ctx).await,
            Gate::G8 => Err(Skip(format!(
                "manual: open /tube/watch/{} in McHub and confirm Shaka plays video+audio, seeks, and switches quality",
                ctx.args.video
            ))),
            Gate::G9 => gate_g9(&ctx).await,
            Gate::Canary => gate_canary(&ctx).await,
            Gate::Clients => gate_clients(&ctx).await,
            Gate::Stability => gate_stability(&ctx).await,
            Gate::Music => gate_music(&ctx).await,
            Gate::Ranges => gate_ranges(&ctx).await,
        };
        let ms = ms_since(t0);
        let entry = match outcome {
            Ok(detail) => {
                json!({ "gate": gate.id(), "name": gate.name(), "ok": true, "skipped": false, "ms": ms, "detail": detail })
            }
            Err(Skip(reason)) if gate == Gate::G8 => {
                json!({ "gate": gate.id(), "name": gate.name(), "ok": true, "skipped": true, "ms": ms, "detail": reason })
            }
            Err(Skip(reason)) => {
                all_ok = false;
                json!({ "gate": gate.id(), "name": gate.name(), "ok": false, "skipped": false, "ms": ms, "error": reason })
            }
        };
        eprintln!(
            "  -> {} ({ms} ms)",
            if entry["ok"].as_bool() == Some(true) {
                "ok"
            } else {
                "FAILED"
            }
        );
        results.push(entry);
    }

    let health = serde_json::to_value(ctx.engine.health()).unwrap_or(Value::Null);
    let summary = json!({
        "ok": all_ok,
        "probe_version": mchub_youtube::CRATE_VERSION,
        "started_at": started_at,
        "video": ctx.args.video,
        "channel": ctx.args.channel,
        "family": ctx.args.family.as_str(),
        "jsc_mode": ctx.args.jsc.as_str(),
        "pot_configured": ctx.args.pot.is_some(),
        "registry_revision": ctx.engine.client_registry().revision(),
        "gates": results,
        "health": health,
    });
    ctx.save_json("summary.json", &summary);
    let rendered = if compact {
        serde_json::to_string(&summary)
    } else {
        serde_json::to_string_pretty(&summary)
    };
    println!("{}", rendered.unwrap_or_default());
    if all_ok {
        0
    } else {
        1
    }
}

/// Gate failure (or, for G8, a skip) with a human-readable reason.
struct Skip(String);

impl From<String> for Skip {
    fn from(value: String) -> Self {
        Skip(value)
    }
}

impl From<&str> for Skip {
    fn from(value: &str) -> Self {
        Skip(value.to_string())
    }
}

impl From<mchub_youtube::YouTubeError> for Skip {
    fn from(value: mchub_youtube::YouTubeError) -> Self {
        Skip(value.to_string())
    }
}

type GateResult = Result<Value, Skip>;

// ---------------------------------------------------------------------------
// G1 — egress
// ---------------------------------------------------------------------------

async fn gate_g1(ctx: &Ctx) -> GateResult {
    let family = ctx.args.family;
    let resolver = FilteringResolver::new(family);
    let mut hosts = Vec::new();
    for host in [
        "www.youtube.com",
        "i.ytimg.com",
        "suggestqueries-clients6.youtube.com",
    ] {
        let addrs = resolver.lookup(host).await?;
        for addr in &addrs {
            let ip = addr.ip();
            if is_forbidden_ip(&ip) || !family.permits(&ip) {
                return Err(format!("{host} yielded non-permitted address {ip}").into());
            }
        }
        hosts.push(json!({ "host": host, "addresses": addrs.len() }));
    }

    let localhost_blocked = resolver.lookup("localhost").await.is_err();
    if !localhost_blocked {
        return Err("FilteringResolver let `localhost` through".into());
    }
    let literal_rejected = validate_googlevideo_url("https://127.0.0.1/videoplayback").is_err()
        && validate_googlevideo_url(
            "https://rr1---sn-x.googlevideo.com.evil.example/videoplayback",
        )
        .is_err();
    if !literal_rejected {
        return Err("googlevideo validator accepted a forbidden URL".into());
    }

    let http = build_innertube_client(family)?;
    let resp = http
        .get("https://www.youtube.com/generate_204")
        .send()
        .await
        .map_err(|e| format!("egress request failed: {}", e.without_url()))?;
    let status = resp.status().as_u16();
    if status != 204 && status != 200 {
        return Err(format!("generate_204 returned HTTP {status}").into());
    }
    Ok(json!({
        "family": family.as_str(),
        "local_address": family.local_address().map(|a| a.to_string()),
        "hosts": hosts,
        "localhost_blocked": localhost_blocked,
        "validator_rejects_literals": literal_rejected,
        "generate_204_status": status,
    }))
}

// ---------------------------------------------------------------------------
// G2 — visitorData
// ---------------------------------------------------------------------------

async fn gate_g2(ctx: &Ctx) -> GateResult {
    let http = HttpTransport(build_innertube_client(ctx.args.family)?);
    let registry = ctx.engine.client_registry();
    let web = registry.metadata_profile()?;
    let t0 = Instant::now();
    let visitor = bootstrap_visitor_data(&http, web, "en", "US").await?;
    let bootstrap_ms = ms_since(t0);
    if !is_plausible_visitor_data(&visitor) {
        return Err(format!("implausible visitorData ({} chars)", visitor.len()).into());
    }
    // Reuse it for the remaining gates so we bootstrap only once.
    let adopted = ctx
        .engine
        .visitor_session()
        .seed_visitor_data(&visitor, Utc::now());
    Ok(json!({
        "visitor_data_len": visitor.len(),
        "bootstrap_ms": bootstrap_ms,
        "seeded_into_engine": adopted,
    }))
}

// ---------------------------------------------------------------------------
// G3 — no-JS player clients
// ---------------------------------------------------------------------------

async fn probe_media(
    ctx: &Ctx,
    format: &MediaFormat,
    profile: &ClientProfile,
    start: u64,
    len: u64,
) -> Result<(u16, Vec<u8>), String> {
    let source = DirectRangeStreamSource::default();
    let range = RangeRequest {
        start,
        end_inclusive: Some(start + len.saturating_sub(1)),
    };
    let mut resp = source
        .fetch_range(ctx.engine.media_http(), format, profile, range)
        .await
        .map_err(err_str)?;
    let status = resp.status().as_u16();
    let mut buf = Vec::new();
    if classify_media_status(status) == MediaStatus::Ok {
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            buf.extend_from_slice(&chunk);
            if buf.len() as u64 >= len {
                break;
            }
        }
    }
    Ok((status, buf))
}

fn container_magic(format: &MediaFormat, bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 8 && &bytes[4..8] == b"ftyp" {
        return Some("mp4/ftyp");
    }
    if bytes.len() >= 4 && bytes[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Some("webm/EBML");
    }
    if format.mime_type.contains("mp4")
        && bytes.len() >= 8
        && (&bytes[4..8] == b"sidx" || &bytes[4..8] == b"styp")
    {
        return Some("mp4/fragment");
    }
    None
}

async fn gate_g3(ctx: &Ctx) -> GateResult {
    let chain = ctx.registry_chain();
    let no_js: Vec<ClientProfile> = chain.into_iter().filter(|p| !p.needs_js).collect();
    if no_js.is_empty() {
        return Err("player chain has no no-JS clients".into());
    }
    let mut clients = Vec::new();
    let mut any_ok = false;
    for profile in &no_js {
        let t0 = Instant::now();
        let raw = match ctx
            .engine
            .raw_player_call(&ctx.args.video, &profile.key)
            .await
        {
            Ok(raw) => raw,
            Err(e) => {
                clients.push(json!({ "client": profile.key, "ok": false, "error": e.to_string() }));
                continue;
            }
        };
        ctx.save_json(&format!("player_{}.json", profile.key), &raw);
        let status = raw
            .pointer("/playabilityStatus/status")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        let reason = raw
            .pointer("/playabilityStatus/reason")
            .and_then(Value::as_str);
        let parsed = parse_player_response(&raw, &ctx.args.video);
        let mut entry = json!({ "client": profile.key, "status": status, "reason": reason, "ms": ms_since(t0) });
        match parsed {
            Ok(pr) => {
                let direct = pr
                    .formats
                    .iter()
                    .filter(|f| f.sig_challenge.is_none())
                    .count();
                let ciphered = pr.formats.len() - direct;
                let n_throttled = pr
                    .formats
                    .iter()
                    .filter(|f| f.n_challenge.is_some())
                    .count();
                entry["formats"] = json!(pr.formats.len());
                entry["direct"] = json!(direct);
                entry["ciphered"] = json!(ciphered);
                entry["n_throttled"] = json!(n_throttled);
                entry["hls"] = json!(pr.hls_manifest_url.is_some());
                entry["made_for_kids"] = json!(pr.is_made_for_kids);
                let usable = finalize_formats(&pr.formats, None, None, false);
                let candidate = usable
                    .iter()
                    .filter(|f| f.kind == FormatKind::AudioOnly)
                    .min_by_key(|f| f.bitrate)
                    .or_else(|| usable.first());
                let mut media_ok = false;
                if let Some(format) = candidate {
                    match probe_media(ctx, format, profile, 0, 1024).await {
                        Ok((code, bytes)) => {
                            media_ok =
                                classify_media_status(code) == MediaStatus::Ok && !bytes.is_empty();
                            entry["media_status"] = json!(code);
                            entry["media_magic"] = json!(container_magic(format, &bytes));
                        }
                        Err(e) => entry["media_error"] = json!(e),
                    }
                }
                let ok = status == "OK" && direct > 0 && media_ok;
                entry["ok"] = json!(ok);
                any_ok |= ok;
            }
            Err(e) => {
                entry["ok"] = json!(false);
                entry["error"] = json!(e.to_string());
            }
        }
        clients.push(entry);
    }
    let detail = json!({ "clients": clients });
    if any_ok {
        Ok(detail)
    } else {
        Err(format!("no no-JS client produced playable direct URLs: {detail}").into())
    }
}

// ---------------------------------------------------------------------------
// G4 — player JS + EJS
// ---------------------------------------------------------------------------

async fn gate_g4(ctx: &Ctx) -> GateResult {
    if ctx.args.jsc == JscMode::Off {
        return Err("JSC is disabled (--jsc off)".into());
    }
    verify_ejs_pins()?;
    let chain = ctx.registry_chain();
    let js_clients: Vec<ClientProfile> = chain.into_iter().filter(|p| p.needs_js).collect();

    let mut variants: BTreeSet<String> = BTreeSet::new();
    variants.insert("main".into());
    for p in &js_clients {
        variants.insert(p.player_js_variant.clone().unwrap_or_else(|| "main".into()));
    }
    let mut builds = Vec::new();
    for variant in &variants {
        let t0 = Instant::now();
        let (player_id, sts, bytes) = ctx.engine.player_build(variant).await?;
        builds.push(json!({ "variant": variant, "player_id": player_id, "sts": sts, "bytes": bytes, "ms": ms_since(t0) }));
    }

    let mut solves = Vec::new();
    let mut any_ok = false;
    for profile in &js_clients {
        let row = solve_client(ctx, profile).await;
        any_ok |= row["ok"].as_bool() == Some(true);
        solves.push(row);
    }
    let detail = json!({
        "jsc_mode": ctx.args.jsc.as_str(),
        "builds": builds,
        "solves": solves,
        "cached_preprocessed_players": ctx.engine.health().cached_preprocessed_players,
    });
    if js_clients.is_empty() {
        return Err(format!("player chain has no JS clients to exercise: {detail}").into());
    }
    if any_ok {
        Ok(detail)
    } else {
        Err(format!("no JS client solved + played: {detail}").into())
    }
}

struct ParsedPlayer {
    pending: Vec<mchub_youtube::innertube::player::PendingFormat>,
    n: Vec<String>,
    sig: Vec<String>,
}

async fn fetch_parsed_player(
    ctx: &Ctx,
    profile: &ClientProfile,
    video_id: &str,
    fixture: Option<&str>,
) -> Result<ParsedPlayer, String> {
    let raw = ctx
        .engine
        .raw_player_call(video_id, &profile.key)
        .await
        .map_err(err_str)?;
    if let Some(name) = fixture {
        ctx.save_json(name, &raw);
    }
    let pr = parse_player_response(&raw, video_id).map_err(err_str)?;
    Ok(ParsedPlayer {
        n: pr.n_challenges().into_iter().take(MAX_CHALLENGES).collect(),
        sig: pr
            .sig_challenges()
            .into_iter()
            .take(MAX_CHALLENGES)
            .collect(),
        pending: pr.formats,
    })
}

/// Splice a solution into a response's formats and range-read its audio
/// streams; `ok` only when every probed stream answers 200/206.
async fn play_solution(
    ctx: &Ctx,
    profile: &ClientProfile,
    player: &ParsedPlayer,
    solution: &mchub_youtube::jsc::JscSolution,
) -> Value {
    let usable = finalize_formats(&player.pending, Some(solution), None, true);
    let mut probes = Vec::new();
    let mut candidates: Vec<&MediaFormat> = usable
        .iter()
        .filter(|f| f.kind == FormatKind::AudioOnly)
        .take(MAX_MEDIA_PROBES)
        .collect();
    if candidates.is_empty() {
        candidates.extend(usable.first());
    }
    for format in candidates {
        let status = probe_media(ctx, format, profile, 0, 1024)
            .await
            .map(|(c, _)| c)
            .ok();
        probes.push(json!({ "itag": format.itag, "status": status }));
    }
    let ok = !probes.is_empty()
        && probes.iter().all(|p| {
            p["status"]
                .as_u64()
                .and_then(|c| u16::try_from(c).ok())
                .map(classify_media_status)
                == Some(MediaStatus::Ok)
        });
    json!({
        "ok": ok,
        "n": { "challenges": player.n.len(), "solved": count_solved(&player.n, &solution.n, true) },
        "sig": { "challenges": player.sig.len(), "solved": count_solved(&player.sig, &solution.sig, false) },
        "usable_formats": usable.len(),
        "probes": probes,
    })
}

fn count_solved(
    inputs: &[String],
    solved: &std::collections::HashMap<String, String>,
    must_change: bool,
) -> usize {
    inputs
        .iter()
        .filter(|c| {
            solved
                .get(*c)
                .is_some_and(|v| !v.is_empty() && (!must_change || v != *c))
        })
        .count()
}

/// Two fresh `/player` responses A and B: B is solved cold (first solve for
/// this player build → full EJS preprocessing), then A warm (from the
/// preprocessed cache, as production mostly runs), then B again to check the
/// warm path reproduces the cold answers. Each solution must play.
async fn solve_client(ctx: &Ctx, profile: &ClientProfile) -> Value {
    let variant = profile
        .player_js_variant
        .clone()
        .unwrap_or_else(|| "main".into());
    let fixture = format!("player_{}.json", profile.key);
    let a = match fetch_parsed_player(ctx, profile, &ctx.args.video, Some(&fixture)).await {
        Ok(p) => p,
        Err(e) => return json!({ "client": profile.key, "ok": false, "error": e }),
    };
    let b = match fetch_parsed_player(ctx, profile, &ctx.args.video, None).await {
        Ok(p) => p,
        Err(e) => {
            return json!({ "client": profile.key, "ok": false, "error": format!("second response: {e}") })
        }
    };
    if b.n.is_empty() && b.sig.is_empty() {
        return json!({ "client": profile.key, "ok": false, "error": "response carried no n/sig challenges" });
    }

    let t0 = Instant::now();
    let cold = ctx.engine.solve_challenges(&variant, &b.n, &b.sig).await;
    let cold_ms = ms_since(t0);
    let cold = match cold {
        Ok(s) => s,
        Err(e) => {
            return json!({ "client": profile.key, "variant": variant, "ok": false, "error": e.to_string() })
        }
    };
    let cold_play = play_solution(ctx, profile, &b, &cold).await;

    let t1 = Instant::now();
    let warm = ctx.engine.solve_challenges(&variant, &a.n, &a.sig).await;
    let warm_ms = ms_since(t1);
    let warm_play = match &warm {
        Ok(s) => play_solution(ctx, profile, &a, s).await,
        Err(e) => json!({ "ok": false, "error": e.to_string() }),
    };

    let replay = ctx.engine.solve_challenges(&variant, &b.n, &b.sig).await;
    let consistent = replay.as_ref().is_ok_and(|r| r == &cold);

    let ok = cold_play["ok"].as_bool() == Some(true)
        && warm_play["ok"].as_bool() == Some(true)
        && consistent;
    json!({
        "client": profile.key,
        "variant": variant,
        "ok": ok,
        "cold_ms": cold_ms,
        "warm_ms": warm_ms,
        "cold": cold_play,
        "warm": warm_play,
        "warm_replay_consistent": consistent,
    })
}

// ---------------------------------------------------------------------------
// G5 — DASH MPD
// ---------------------------------------------------------------------------

#[derive(Default)]
struct MpdStats {
    adaptation_sets: usize,
    representations: usize,
    video_reps: usize,
    audio_reps: usize,
    text_sets: usize,
    segment_bases: usize,
    base_urls: usize,
}

fn inspect_mpd(mpd: &str) -> Result<MpdStats, String> {
    use quick_xml::events::Event;
    use quick_xml::Reader;
    let mut reader = Reader::from_str(mpd);
    let mut stats = MpdStats::default();
    let mut root_seen = false;
    let mut current_content: Option<String> = None;
    let mut in_base_url = false;
    loop {
        match reader
            .read_event()
            .map_err(|e| format!("MPD is not well-formed XML: {e}"))?
        {
            Event::Start(e) | Event::Empty(e) => {
                let name = e.name().as_ref().to_string();
                match name.as_str() {
                    "MPD" => root_seen = true,
                    "AdaptationSet" => {
                        stats.adaptation_sets += 1;
                        let ct = e
                            .attributes()
                            .flatten()
                            .find(|a| {
                                a.key.as_ref() == "contentType" || a.key.as_ref() == "mimeType"
                            })
                            .map(|a| a.value.to_string())
                            .unwrap_or_default();
                        if ct.starts_with("text") {
                            stats.text_sets += 1;
                        }
                        current_content = Some(ct);
                    }
                    "Representation" => {
                        stats.representations += 1;
                        match current_content.as_deref() {
                            Some(c) if c.starts_with("video") => stats.video_reps += 1,
                            Some(c) if c.starts_with("audio") => stats.audio_reps += 1,
                            _ => {}
                        }
                    }
                    "SegmentBase" => stats.segment_bases += 1,
                    "BaseURL" => in_base_url = true,
                    _ => {}
                }
            }
            Event::Text(t) if in_base_url => {
                if !t.xml10_content().trim().is_empty() {
                    stats.base_urls += 1;
                }
            }
            Event::End(e) => {
                if e.name().as_ref() == "BaseURL" {
                    in_base_url = false;
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }
    if !root_seen {
        return Err("MPD root element missing".into());
    }
    Ok(stats)
}

async fn gate_g5(ctx: &mut Ctx) -> GateResult {
    let watch = ctx.watch().await?;
    let text_tracks = MpdTextTrack::from_captions(&watch.player.captions, |c| c.vtt_url.clone());
    let mpd = watch
        .dash_mpd(&text_tracks, |f| f.url.clone())
        .ok_or("selected formats do not support DASH (live or progressive-only)")?;
    ctx.save_text("manifest.mpd", &mpd);
    let stats = inspect_mpd(&mpd)?;
    if stats.video_reps == 0 || stats.audio_reps == 0 {
        return Err(format!(
            "MPD lacks video ({}) or audio ({}) representations",
            stats.video_reps, stats.audio_reps
        )
        .into());
    }
    if stats.segment_bases < stats.video_reps + stats.audio_reps
        || stats.base_urls < stats.representations
    {
        return Err("MPD representations lack SegmentBase/BaseURL".into());
    }
    // Storyboard sheet: validates the `$L`/`$N`/`sigh` template expansion.
    let storyboard = match &watch.player.storyboard {
        Some(sb) => {
            let first = sb.sheet_urls.first().cloned().unwrap_or_default();
            let status = match validate_yt_image_url(&first) {
                Ok(url) => {
                    let http = build_innertube_client(ctx.args.family)?;
                    match http.get(url).send().await {
                        Ok(resp) => json!(resp.status().as_u16()),
                        Err(e) => json!(e.without_url().to_string()),
                    }
                }
                Err(e) => json!(e.to_string()),
            };
            if status != json!(200) {
                return Err(format!("storyboard sheet fetch failed: {status}").into());
            }
            json!({
                "frame": format!("{}x{}", sb.frame_width, sb.frame_height),
                "grid": format!("{}x{}", sb.cols, sb.rows),
                "interval_secs": sb.interval_secs,
                "sheets": sb.sheet_urls.len(),
                "first_sheet_status": status,
            })
        }
        None => Value::Null,
    };
    Ok(json!({
        "client_used": watch.client_used(),
        "duration_secs": watch.player.duration_secs(),
        "bytes": mpd.len(),
        "adaptation_sets": stats.adaptation_sets,
        "representations": stats.representations,
        "video_reps": stats.video_reps,
        "audio_reps": stats.audio_reps,
        "text_sets": stats.text_sets,
        "qualities": watch.qualities.iter().map(|q| q.label.clone()).collect::<Vec<_>>(),
        "audio_tracks": watch.audio_tracks.len(),
        "storyboard": storyboard,
        "quality_note": watch.player.quality_note,
    }))
}

// ---------------------------------------------------------------------------
// G6 — media
// ---------------------------------------------------------------------------

async fn gate_g6(ctx: &mut Ctx) -> GateResult {
    let watch = ctx.watch().await?;
    let profile = watch.client_profile.clone();
    let mut picks: Vec<(&str, MediaFormat)> = Vec::new();
    if let Some(v) = watch
        .selection
        .video
        .iter()
        .min_by_key(|f| f.height.unwrap_or(u32::MAX))
    {
        picks.push(("video", v.clone()));
    }
    if let Some(a) = watch
        .selection
        .audio
        .iter()
        .find(|f| f.is_original_audio())
        .or(watch.selection.audio.first())
    {
        picks.push(("audio", a.clone()));
    }
    if let Some(p) = &watch.selection.progressive {
        picks.push(("progressive", p.clone()));
    }
    if picks.is_empty() {
        return Err("no formats selected".into());
    }
    let mut checks = Vec::new();
    let mut all_ok = true;
    for (role, format) in &picks {
        let (status, head) = probe_media(ctx, format, &profile, 0, 4096).await?;
        let magic = container_magic(format, &head);
        let mut ok = classify_media_status(status) == MediaStatus::Ok && magic.is_some();
        let mut entry = json!({
            "role": role,
            "itag": format.itag,
            "mime": format.mime_type,
            "status": status,
            "bytes": head.len(),
            "magic": magic,
        });
        if let Some(index) = format.index_range {
            let len = index.end.saturating_sub(index.start) + 1;
            let (idx_status, idx) =
                probe_media(ctx, format, &profile, index.start, len.min(64 * 1024)).await?;
            let idx_ok = classify_media_status(idx_status) == MediaStatus::Ok && !idx.is_empty();
            entry["index_status"] = json!(idx_status);
            entry["index_bytes"] = json!(idx.len());
            ok &= idx_ok;
        }
        if let Some(total) = format.effective_content_length().filter(|t| *t > 8192) {
            let (mid_status, mid) = probe_media(ctx, format, &profile, total / 2, 1024).await?;
            entry["mid_status"] = json!(mid_status);
            ok &= classify_media_status(mid_status) == MediaStatus::Ok && !mid.is_empty();
        }
        entry["ok"] = json!(ok);
        all_ok &= ok;
        checks.push(entry);
    }
    let detail = json!({ "client_used": watch.client_used(), "checks": checks });
    if all_ok {
        Ok(detail)
    } else {
        Err(format!("media checks failed: {detail}").into())
    }
}

// ---------------------------------------------------------------------------
// G7 — metadata
// ---------------------------------------------------------------------------

async fn gate_g7(ctx: &mut Ctx) -> GateResult {
    let mut checks = serde_json::Map::new();
    let mut failures: Vec<String> = Vec::new();
    let mut record = |name: &str, required: bool, result: Result<Value, String>| match result {
        Ok(v) => {
            checks.insert(
                name.to_string(),
                json!({ "ok": true, "required": required, "detail": v }),
            );
        }
        Err(e) => {
            if required {
                failures.push(format!("{name}: {e}"));
            }
            checks.insert(
                name.to_string(),
                json!({ "ok": false, "required": required, "error": e }),
            );
        }
    };

    // next (via the merged watch)
    let watch = ctx.watch().await;
    record(
        "next",
        true,
        watch.and_then(|w| {
            if w.player.video.title.is_empty() {
                return Err("empty title".into());
            }
            Ok(json!({
                "title_len": w.player.video.title.len(),
                "channel_id": w.player.video.channel_id,
                "related": w.player.related.len(),
                "chapters": w.player.chapters.len(),
                "captions": w.player.captions.len(),
                "storyboard": w.player.storyboard.is_some(),
                "like_count": w.player.like_count,
                "comments_cursor": w.player.comments_cursor.is_some(),
            }))
        }),
    );

    // search + continuation
    let search = ctx
        .engine
        .search(&ctx.args.query, "all", None)
        .await
        .map_err(err_str);
    let search_cursor = search.as_ref().ok().and_then(|s| s.next_cursor.clone());
    record(
        "search",
        true,
        search.and_then(|s| {
            if s.items.is_empty() {
                return Err("no results".into());
            }
            Ok(json!({ "items": s.items.len(), "filtered_out": s.filtered_out, "next_cursor": s.next_cursor.is_some() }))
        }),
    );
    if let Some(cursor) = search_cursor {
        let page2 = ctx
            .engine
            .search(&ctx.args.query, "all", Some(&cursor))
            .await;
        record(
            "search_page2",
            false,
            page2
                .map(|s| json!({ "items": s.items.len() }))
                .map_err(err_str),
        );
    }

    // suggestions
    let suggestions = ctx.engine.suggestions(&ctx.args.query).await;
    record(
        "suggestions",
        false,
        suggestions
            .map(|s| json!({ "count": s.len() }))
            .map_err(err_str),
    );

    // channel videos
    let channel = ctx.engine.channel(&ctx.args.channel, "videos", None).await;
    record(
        "channel_videos",
        true,
        channel.map_err(err_str).and_then(|c| {
            if c.videos.is_empty() {
                return Err("no videos".into());
            }
            Ok(json!({
                "name_len": c.channel.name.len(),
                "handle": c.channel.handle,
                "videos": c.videos.len(),
                "next_cursor": c.next_cursor.is_some(),
                "avatar": c.channel.avatar_url.is_some(),
            }))
        }),
    );

    // channel playlists → playlist
    let playlists = ctx
        .engine
        .channel(&ctx.args.channel, "playlists", None)
        .await;
    let first_playlist = playlists
        .as_ref()
        .ok()
        .and_then(|c| c.playlists.first().map(|p| p.playlist_id.clone()));
    record(
        "channel_playlists",
        false,
        playlists
            .map(|c| json!({ "playlists": c.playlists.len() }))
            .map_err(err_str),
    );
    if let Some(playlist_id) = ctx.args.playlist.clone().or(first_playlist) {
        let playlist = ctx.engine.playlist(&playlist_id, None).await;
        record(
            "playlist",
            ctx.args.playlist.is_some(),
            playlist.map_err(err_str).and_then(|p| {
                if p.items.is_empty() {
                    return Err("no items".into());
                }
                Ok(json!({ "items": p.items.len(), "video_count": p.playlist.video_count, "next_cursor": p.next_cursor.is_some() }))
            }),
        );
    }

    // comments
    let comments = ctx.engine.comments(&ctx.args.video, None).await;
    record(
        "comments",
        true,
        comments.map_err(err_str).and_then(|c| {
            if c.comments.is_empty() {
                return Err("no comments parsed".into());
            }
            Ok(json!({
                "comments": c.comments.len(),
                "total_count_text": c.total_count_text,
                "with_replies": c.comments.iter().filter(|x| x.replies_cursor.is_some()).count(),
                "next_cursor": c.next_cursor.is_some(),
            }))
        }),
    );

    // resolve (local + network)
    let local = ctx
        .engine
        .resolve_url(&format!("https://youtu.be/{}?t=42", ctx.args.video))
        .await;
    record(
        "resolve_local",
        true,
        local.map(|r| json!(r)).map_err(err_str),
    );
    let network = ctx
        .engine
        .resolve_url(&format!("https://www.youtube.com/{}", ctx.args.handle))
        .await;
    record(
        "resolve_handle",
        false,
        network.map(|r| json!(r)).map_err(err_str),
    );

    if ctx.args.save_fixtures.is_some() {
        save_metadata_fixtures(ctx).await;
    }

    let detail = Value::Object(checks);
    if failures.is_empty() {
        Ok(detail)
    } else {
        Err(format!("{}; detail: {detail}", failures.join("; ")).into())
    }
}

async fn save_metadata_fixtures(ctx: &Ctx) {
    let engine = &ctx.engine;
    let video = &ctx.args.video;
    match engine
        .raw_metadata_call("next", build_next_body(video))
        .await
    {
        Ok(next) => {
            ctx.save_json("next.json", &next);
            if let Some(token) = extract_comments_token_from_next(&next) {
                if let Ok(comments) = engine
                    .raw_metadata_call("next", build_continuation_body(&token))
                    .await
                {
                    ctx.save_json("comments.json", &comments);
                }
            }
        }
        Err(e) => eprintln!("warn: next fixture: {e}"),
    }
    if let Ok(params) = search_params("all") {
        if let Ok(v) = engine
            .raw_metadata_call("search", build_search_body(&ctx.args.query, params))
            .await
        {
            ctx.save_json("search.json", &v);
        }
    }
    for tab in [
        ChannelTab::Videos,
        ChannelTab::Playlists,
        ChannelTab::Shorts,
    ] {
        if let Ok(v) = engine
            .raw_metadata_call("browse", build_channel_browse_body(&ctx.args.channel, tab))
            .await
        {
            ctx.save_json(&format!("browse_channel_{}.json", tab.as_str()), &v);
        }
    }
}

// ---------------------------------------------------------------------------
// G9 — RSS
// ---------------------------------------------------------------------------

async fn gate_g9(ctx: &Ctx) -> GateResult {
    let entries = match ctx
        .engine
        .fetch_rss_with_lane(&ctx.args.channel, Lane::Foreground)
        .await
    {
        Ok(entries) => entries,
        Err(rss_err) => {
            // Report whether the InnerTube fallback a feed poller would use works.
            let fallback = ctx
                .engine
                .channel_with_lane(&ctx.args.channel, "videos", None, Lane::Background)
                .await;
            let fallback = match fallback {
                Ok(c) => json!({ "ok": !c.videos.is_empty(), "videos": c.videos.len() }),
                Err(e) => json!({ "ok": false, "error": e.to_string() }),
            };
            return Err(format!("rss: {rss_err}; innertube fallback: {fallback}").into());
        }
    };
    if entries.is_empty() {
        return Err("feed parsed to zero entries".into());
    }
    if ctx.args.save_fixtures.is_some() {
        let url = channel_feed_url(&ctx.args.channel)?;
        let http = build_innertube_client(ctx.args.family)?;
        match http.get(&url).send().await {
            Ok(resp) => match resp.text().await {
                Ok(xml) => ctx.save_text("rss.xml", &xml),
                Err(e) => eprintln!("warn: rss fixture body: {}", e.without_url()),
            },
            Err(e) => eprintln!("warn: rss fixture: {}", e.without_url()),
        }
    }
    let shorts = entries
        .iter()
        .filter(|e| e.kind == mchub_models::tube::TubeVideoKind::Short)
        .count();
    Ok(json!({
        "entries": entries.len(),
        "shorts": shorts,
        "with_views": entries.iter().filter(|e| e.views.is_some()).count(),
        "newest": entries.first().map(|e| e.published_at.clone()),
        "channel_name_len": entries.first().map(|e| e.channel_name.len()),
    }))
}

// ---------------------------------------------------------------------------
// Client identity matrix
// ---------------------------------------------------------------------------

/// One raw `/player` call per chain client: validates client identities
/// (e.g. a fresh `clients_override_file`) without solving or media reads.
async fn gate_clients(ctx: &Ctx) -> GateResult {
    let chain = ctx.registry_chain();
    if chain.is_empty() {
        return Err("player chain is empty".into());
    }
    let mut rows = Vec::new();
    let mut accepted = 0usize;
    for profile in &chain {
        let t0 = Instant::now();
        let mut row = json!({
            "client": profile.key,
            "client_name": profile.client_name,
            "client_version": profile.client_version,
            "needs_js": profile.needs_js,
            "needs_pot": profile.needs_pot,
        });
        match ctx
            .engine
            .raw_player_call(&ctx.args.video, &profile.key)
            .await
        {
            Ok(raw) => {
                ctx.save_json(&format!("player_{}.json", profile.key), &raw);
                let status = raw
                    .pointer("/playabilityStatus/status")
                    .and_then(Value::as_str);
                row["status"] = json!(status);
                row["reason"] = json!(raw
                    .pointer("/playabilityStatus/reason")
                    .and_then(Value::as_str));
                if let Ok(pr) = parse_player_response(&raw, &ctx.args.video) {
                    row["formats"] = json!(pr.formats.len());
                    row["ciphered"] = json!(pr
                        .formats
                        .iter()
                        .filter(|f| f.sig_challenge.is_some())
                        .count());
                    row["n_throttled"] = json!(pr
                        .formats
                        .iter()
                        .filter(|f| f.n_challenge.is_some())
                        .count());
                    row["max_height"] = json!(pr
                        .formats
                        .iter()
                        .filter_map(|f| f.format.quality_height())
                        .max());
                    row["hls"] = json!(pr.hls_manifest_url.is_some());
                }
                if status == Some("OK") {
                    accepted += 1;
                }
            }
            Err(e) => row["error"] = json!(e.to_string()),
        }
        row["ms"] = json!(ms_since(t0));
        rows.push(row);
    }
    let detail = json!({ "accepted": accepted, "clients": rows });
    if accepted > 0 {
        Ok(detail)
    } else {
        Err(format!("no client accepted: {detail}").into())
    }
}

// ---------------------------------------------------------------------------
// Stability (remint path)
// ---------------------------------------------------------------------------

/// Per chain client: extract + play video X, then video Y, then extract X
/// again. The last step is exactly what re-minting an expired / refused
/// stream URL does; some client identities only work for the first
/// extraction after playback has started.
async fn gate_stability(ctx: &Ctx) -> GateResult {
    // Engine path first: raw calls below do not inform the engine of what
    // they played, so running them first would poison its first extraction.
    let engine_path = engine_reextract(ctx).await;
    let chain = ctx.registry_chain();
    let mut rows = Vec::new();
    let mut all_ok = true;
    for profile in &chain {
        let variant = profile
            .player_js_variant
            .clone()
            .unwrap_or_else(|| "main".into());
        let mut steps = Vec::new();
        let mut client_ok = true;
        for (step, video) in [
            ("x", &ctx.args.video),
            ("y", &ctx.args.video2),
            ("x_again", &ctx.args.video),
        ] {
            let result = async {
                let player = fetch_parsed_player(ctx, profile, video, None).await?;
                let solution =
                    if profile.needs_js && !(player.n.is_empty() && player.sig.is_empty()) {
                        ctx.engine
                            .solve_challenges(&variant, &player.n, &player.sig)
                            .await
                            .map_err(err_str)?
                    } else {
                        mchub_youtube::jsc::JscSolution::default()
                    };
                Ok::<Value, String>(play_solution(ctx, profile, &player, &solution).await)
            }
            .await;
            let row = match result {
                Ok(v) => {
                    json!({ "step": step, "video": video, "ok": v["ok"], "probes": v["probes"] })
                }
                Err(e) => json!({ "step": step, "video": video, "ok": false, "error": e }),
            };
            client_ok &= row["ok"].as_bool() == Some(true);
            steps.push(row);
        }
        all_ok &= client_ok;
        rows.push(json!({ "client": profile.key, "ok": client_ok, "steps": steps }));
    }
    let engine_ok = engine_path["ok"].as_bool() == Some(true);
    let detail = json!({ "clients": rows, "engine": engine_path });
    // Raw per-client instability is informational once the engine path
    // (reordering + cross-client re-minting) recovers from it.
    if engine_ok {
        Ok(json!({ "all_clients_stable": all_ok, "detail": detail }))
    } else {
        Err(format!("engine re-extraction path failed: {detail}").into())
    }
}

/// Engine-level remint path: extract + play, force-refresh + play, then
/// re-mint the format first played (with its original client) and play it.
async fn engine_reextract(ctx: &Ctx) -> Value {
    let mut steps = Vec::new();
    let mut ok = true;
    let mut first: Option<(String, u32, String)> = None;
    for step in ["extract", "force_refresh"] {
        match ctx.engine.extract_watch(&ctx.args.video, true).await {
            Ok(watch) => {
                let profile = watch.client_profile.clone();
                let format = watch
                    .selection
                    .audio
                    .iter()
                    .find(|f| !f.is_drc)
                    .or(watch.selection.audio.first())
                    .cloned();
                let status = match &format {
                    Some(f) => probe_media(ctx, f, &profile, 0, 1024)
                        .await
                        .map(|(c, _)| c)
                        .ok(),
                    None => None,
                };
                let played = status.is_some_and(|c| classify_media_status(c) == MediaStatus::Ok);
                ok &= played;
                if let (Some(f), None) = (&format, &first) {
                    first = Some((profile.key.clone(), f.itag, f.xtags_hash()));
                }
                steps.push(json!({ "step": step, "client_used": profile.key, "itag": format.map(|f| f.itag), "status": status, "ok": played }));
            }
            Err(e) => {
                ok = false;
                steps.push(json!({ "step": step, "ok": false, "error": e.to_string() }));
            }
        }
    }
    if let Some((client, itag, xtags)) = first {
        match ctx
            .engine
            .remint_format(&ctx.args.video, &client, itag, &xtags)
            .await
        {
            Ok((format, profile)) => {
                let status = probe_media(ctx, &format, &profile, 0, 1024)
                    .await
                    .map(|(c, _)| c)
                    .ok();
                let played = status.is_some_and(|c| classify_media_status(c) == MediaStatus::Ok);
                ok &= played;
                steps.push(json!({ "step": "remint", "from_client": client, "client_used": profile.key, "itag": itag, "status": status, "ok": played }));
            }
            Err(e) => {
                ok = false;
                steps.push(json!({ "step": "remint", "from_client": client, "ok": false, "error": e.to_string() }));
            }
        }
    }
    json!({ "ok": ok, "steps": steps })
}

async fn probe_media_range_206(
    ctx: &Ctx,
    format: &MediaFormat,
    profile: &ClientProfile,
    start: u64,
    len: u64,
) -> Result<(u16, Option<String>, Vec<u8>), String> {
    let source = DirectRangeStreamSource {
        use_range_header: true,
    };
    let range = RangeRequest {
        start,
        end_inclusive: Some(start + len.saturating_sub(1)),
    };
    let mut resp = source
        .fetch_range(ctx.engine.media_http(), format, profile, range)
        .await
        .map_err(err_str)?;
    let status = resp.status().as_u16();
    let content_range = resp
        .headers()
        .get("content-range")
        .and_then(|v| v.to_str().ok())
        .map(str::to_string);
    let mut buf = Vec::new();
    if classify_media_status(status) == MediaStatus::Ok {
        while let Some(chunk) = resp
            .chunk()
            .await
            .map_err(|e| e.without_url().to_string())?
        {
            buf.extend_from_slice(&chunk);
            if buf.len() as u64 >= len {
                break;
            }
        }
    }
    Ok((status, content_range, buf))
}

fn find_music_lyrics_browse_id(next_json: &Value) -> Option<String> {
    let tabs = next_json
        .pointer("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs")
        .and_then(Value::as_array)?;
    for tab in tabs {
        let Some(browse_id) = tab
            .pointer("/tabRenderer/endpoint/browseEndpoint/browseId")
            .and_then(Value::as_str)
        else {
            continue;
        };
        if browse_id.starts_with("MPLY") {
            return Some(browse_id.to_string());
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Canary
// ---------------------------------------------------------------------------

async fn gate_canary(ctx: &Ctx) -> GateResult {
    let report = ctx.engine.run_canary().await?;
    let value = serde_json::to_value(&report).map_err(err_str)?;
    if report.ok {
        Ok(value)
    } else {
        Err(format!("canary failed: {value}").into())
    }
}

// ---------------------------------------------------------------------------
// Whole-file playability
// ---------------------------------------------------------------------------

/// Reads the start, the middle and the end of the selected audio and video
/// streams. Some client identities get URLs that only serve the first part of
/// a file, which the 1 KiB reads of the other gates cannot notice. Combine with
/// `--clients <key>` to check one client.
async fn gate_ranges(ctx: &Ctx) -> GateResult {
    const MIB: u64 = 1024 * 1024;
    const PART: u64 = 64 * 1024;
    let mut rows = Vec::new();
    let mut ok = true;
    let mut streams = Vec::new();
    match ctx
        .engine
        .extract_audio(&ctx.args.video, true, Lane::Foreground)
        .await
    {
        Ok(audio) => streams.push(("audio", audio.format, audio.client_profile)),
        Err(e) => {
            ok = false;
            rows.push(json!({ "stream": "audio", "ok": false, "error": e.to_string() }));
        }
    }
    match ctx.engine.extract_watch(&ctx.args.video, true).await {
        Ok(watch) => {
            let profile = watch.client_profile;
            if let Some(format) = watch.selection.video.into_iter().next() {
                streams.push(("video", format, profile));
            }
        }
        Err(e) => {
            ok = false;
            rows.push(json!({ "stream": "video", "ok": false, "error": e.to_string() }));
        }
    }
    for (stream, format, profile) in streams {
        let len = format.effective_content_length().unwrap_or(0);
        let mut reads = vec![("first_kib", 0, 1024), ("first_mib", 0, MIB)];
        if len > MIB + PART {
            reads.push(("after_first_mib", MIB, PART));
            reads.push(("across_first_mib", 0, (2 * MIB).min(len)));
            reads.push(("middle", (len / 2).max(MIB), PART));
            reads.push(("end", len - PART, PART));
        }
        let mut stream_ok = true;
        let mut statuses = serde_json::Map::new();
        for (name, start, size) in reads {
            let result = probe_media(ctx, &format, &profile, start, size).await;
            stream_ok &= matches!(&result, Ok((code, bytes))
                if classify_media_status(*code) == MediaStatus::Ok && !bytes.is_empty());
            statuses.insert(
                name.to_string(),
                match result {
                    Ok((code, _)) => json!(code),
                    Err(e) => json!(e),
                },
            );
        }
        ok &= stream_ok;
        rows.push(json!({
            "stream": stream, "ok": stream_ok, "client": profile.key, "itag": format.itag,
            "bytes": len, "reads": statuses,
        }));
    }
    let detail = json!({ "video": ctx.args.video, "streams": rows });
    if ok {
        Ok(detail)
    } else {
        Err(format!("not every part of the media is readable: {detail}").into())
    }
}

// ---------------------------------------------------------------------------
// Music (B transport + C audio-only extraction + HTTP 206 range read)
// ---------------------------------------------------------------------------

async fn gate_music(ctx: &Ctx) -> GateResult {
    let mut checks = serde_json::Map::new();
    let mut failures: Vec<String> = Vec::new();
    let mut record = |name: &str, required: bool, result: Result<Value, String>| match result {
        Ok(v) => {
            checks.insert(
                name.to_string(),
                json!({ "ok": true, "required": required, "detail": v }),
            );
        }
        Err(e) => {
            if required {
                failures.push(format!("{name}: {e}"));
            }
            checks.insert(
                name.to_string(),
                json!({ "ok": false, "required": required, "error": e }),
            );
        }
    };

    // B1: WEB_REMIX browse (FEmusic_home)
    let home = ctx
        .engine
        .music_browse(
            Some("FEmusic_home"),
            None,
            None,
            MusicClient::WebRemix,
            Lane::Foreground,
        )
        .await;
    record(
        "music_browse_home",
        true,
        home.map_err(err_str).and_then(|v| {
            ctx.save_json("music_browse_home.json", &v);
            if v.get("contents").is_none() {
                return Err("response missing contents".into());
            }
            Ok(json!({
                "client": "web_remix",
                "has_contents": true,
                "top_keys": v.as_object().map(|o| o.len()).unwrap_or(0),
            }))
        }),
    );

    // B2: WEB_REMIX search
    let search = ctx
        .engine
        .music_search(Some(&ctx.args.query), None, None, Lane::Foreground)
        .await;
    record(
        "music_search",
        true,
        search.map_err(err_str).and_then(|v| {
            ctx.save_json("music_search.json", &v);
            if v.get("contents").is_none() {
                return Err("response missing contents".into());
            }
            Ok(json!({
                "query": ctx.args.query,
                "has_contents": true,
                "top_keys": v.as_object().map(|o| o.len()).unwrap_or(0),
            }))
        }),
    );

    // B3: WEB_REMIX search suggestions
    let suggestions = ctx
        .engine
        .music_suggestions(&ctx.args.query, Lane::Foreground)
        .await;
    record(
        "music_suggestions",
        true,
        suggestions.map_err(err_str).and_then(|v| {
            ctx.save_json("music_suggestions.json", &v);
            let sections = v
                .get("contents")
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0);
            if sections == 0 {
                return Err("response missing suggestion sections".into());
            }
            Ok(json!({ "sections": sections }))
        }),
    );

    // B4: WEB_REMIX next (radio / watch-next tabs)
    let mut lyrics_browse_id = None;
    let next = ctx
        .engine
        .music_next(
            Some(&ctx.args.video),
            None,
            None,
            None,
            MusicClient::WebRemix,
            Lane::Foreground,
        )
        .await;
    record(
        "music_next",
        true,
        next.map_err(err_str).and_then(|v| {
            ctx.save_json("music_next.json", &v);
            if v.get("contents").is_none() {
                return Err("response missing contents".into());
            }
            lyrics_browse_id = find_music_lyrics_browse_id(&v);
            Ok(json!({
                "video_id": ctx.args.video,
                "has_contents": true,
                "lyrics_browse_id": lyrics_browse_id,
            }))
        }),
    );

    // B5 (informational): ANDROID_MUSIC browse if the track exposed a lyrics tab
    if let Some(browse_id) = lyrics_browse_id {
        let lyrics = ctx
            .engine
            .music_browse(
                Some(&browse_id),
                None,
                None,
                MusicClient::AndroidMusic,
                Lane::Foreground,
            )
            .await;
        record(
            "music_lyrics_android",
            false,
            lyrics.map_err(err_str).and_then(|v| {
                ctx.save_json("music_lyrics_android.json", &v);
                if v.get("contents").is_none() {
                    return Err("lyrics response missing contents".into());
                }
                Ok(json!({
                    "client": "android_music",
                    "browse_id": browse_id,
                    "has_contents": true,
                }))
            }),
        );
    }

    // C: Audio-only extraction + HTTP 206 Range read
    let audio = ctx
        .engine
        .extract_audio(&ctx.args.video, true, Lane::Foreground)
        .await;
    match audio {
        Ok(audio) => {
            let content_length = audio.format.effective_content_length();
            record(
                "extract_audio",
                true,
                Ok(json!({
                    "video_id": audio.video_id,
                    "client_used": audio.client_used(),
                    "itag": audio.format.itag,
                    "mime": audio.format.mime_type,
                    "codecs": audio.format.codecs,
                    "bitrate": audio.format.bitrate,
                    "is_drc": audio.format.is_drc,
                    "content_length": content_length,
                    "duration_secs": audio.duration_secs,
                    "loudness_db": audio.loudness_db,
                    "title_len": audio.title.len(),
                    "expires_at": audio.expires_at.to_rfc3339_opts(SecondsFormat::Secs, true),
                })),
            );

            let want_len = content_length.unwrap_or(65_536).clamp(1, 65_536);
            let range_res =
                probe_media_range_206(ctx, &audio.format, &audio.client_profile, 0, want_len).await;
            record(
                "media_range_206",
                true,
                range_res.and_then(|(status, content_range, bytes)| {
                    let magic = container_magic(&audio.format, &bytes);
                    let detail = json!({
                        "status": status,
                        "content_range": content_range,
                        "bytes": bytes.len(),
                        "magic": magic,
                    });
                    if status != 206 {
                        return Err(format!("expected HTTP 206, got HTTP {status}: {detail}"));
                    }
                    if bytes.is_empty() || magic.is_none() {
                        return Err(format!(
                            "206 response missing valid container magic: {detail}"
                        ));
                    }
                    Ok(detail)
                }),
            );
        }
        Err(err) => {
            record("extract_audio", true, Err(err.to_string()));
            record(
                "media_range_206",
                true,
                Err("skipped because extract_audio failed".into()),
            );
        }
    }

    let detail = Value::Object(checks);
    if failures.is_empty() {
        Ok(detail)
    } else {
        Err(format!("{}; detail: {detail}", failures.join("; ")).into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redacts_public_ip_in_signed_urls() {
        let raw = r#"{"url":"https://rr1---sn-x.googlevideo.com/videoplayback?expire=1&ip=203.0.113.9&id=o-1","hls":"https://manifest.googlevideo.com/api/manifest/hls_variant/ip/2001%3Adb8%3A%3A1/id/x","enc":"s=abc&url=https%3A%2F%2Fr.googlevideo.com%2Fvideoplayback%3Fip%3D198.51.100.7%26id%3D1"}"#;
        let out = redact(raw);
        assert!(!out.contains("203.0.113.9"));
        assert!(!out.contains("2001%3Adb8"));
        assert!(!out.contains("198.51.100.7"));
        assert!(out.contains("&ip=0.0.0.0&id=o-1"));
        assert!(out.contains("/ip/0.0.0.0/id/x"));
        assert!(out.contains("ip%3D0.0.0.0%26id"));
    }

    #[test]
    fn parses_gate_lists_and_rejects_unknown_flags() {
        let ok = parse_args(vec![
            "--gate".into(),
            "g1,G4,canary,clients,music".into(),
            "--jsc".into(),
            "in-process".into(),
        ]);
        let Ok(ParseOutcome::Run(args)) = ok else {
            panic!("expected run");
        };
        assert_eq!(
            args.gates,
            vec![Gate::G1, Gate::G4, Gate::Canary, Gate::Clients, Gate::Music,]
        );
        assert_eq!(args.jsc, JscMode::InProcess);
        assert!(parse_args(vec!["--bogus".into()]).is_err());
        assert!(parse_args(vec!["--gate".into(), "g10".into()]).is_err());
        assert!(parse_args(vec!["--video".into()]).is_err());
        assert!(matches!(
            parse_args(vec!["-h".into()]),
            Ok(ParseOutcome::Help)
        ));
    }

    #[test]
    fn inspects_synthetic_mpd() {
        let mpd = r#"<?xml version="1.0"?><MPD><Period><AdaptationSet contentType="video"><Representation id="1"><BaseURL>https://a/b</BaseURL><SegmentBase indexRange="1-2"><Initialization range="0-1"/></SegmentBase></Representation></AdaptationSet><AdaptationSet contentType="audio"><Representation id="2"><BaseURL>https://a/c</BaseURL><SegmentBase indexRange="1-2"/></Representation></AdaptationSet></Period></MPD>"#;
        let stats = inspect_mpd(mpd).expect("valid");
        assert_eq!(
            (
                stats.video_reps,
                stats.audio_reps,
                stats.segment_bases,
                stats.base_urls
            ),
            (1, 1, 2, 2)
        );
        assert!(inspect_mpd("<MPD><Period></MPD>").is_err());
    }

    #[test]
    fn extracts_lyrics_browse_id_from_music_next() {
        let next = json!({
            "contents": {
                "singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {
                        "watchNextTabbedResultsRenderer": {
                            "tabs": [
                                { "tabRenderer": { "title": "Up next" } },
                                {
                                    "tabRenderer": {
                                        "title": "Lyrics",
                                        "endpoint": {
                                            "browseEndpoint": { "browseId": "MPLYt_abc123" }
                                        }
                                    }
                                }
                            ]
                        }
                    }
                }
            }
        });
        assert_eq!(
            find_music_lyrics_browse_id(&next).as_deref(),
            Some("MPLYt_abc123")
        );
        assert_eq!(find_music_lyrics_browse_id(&json!({})), None);
    }
}
