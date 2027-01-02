//! `/player` and `/next` request builders and parsers, player-JS discovery,
//! and signature / `n` application.

use super::parse::{
    best_thumbnail, browse_id_of, collect_videos, find_all, find_key, parse_count,
    parse_duration_text, text, text_at, video_thumbnail,
};
use crate::egress::{
    validate_caption_url, validate_googlevideo_url, validate_hls_manifest_url,
    validate_yt_image_url,
};
use crate::error::YouTubeError;
use crate::formats::{
    is_premium_video_itag, quality_label_is_premium, xtags_is_drc, AudioTrackInfo, ByteRange,
    CodecFamily, FormatKind, MediaFormat,
};
use crate::jsc::JscSolution;
use crate::live::{is_text_mime, parse_live_facts, LiveFacts};
use crate::util::with_query_param;
use mchub_models::{
    is_valid_yt_channel_id, TubeCaptionTrack, TubeChapter, TubeStoryboardSpec, TubeVideoKind,
    TubeVideoSummary,
};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;
use url::Url;

/// URL fetched to discover the current player build id.
pub const IFRAME_API_URL: &str = "https://www.youtube.com/iframe_api";

/// Body for `/player` (context is added by the transport).
pub fn build_player_body(video_id: &str, sts: Option<u64>, po_token: Option<&str>) -> Value {
    let mut body = json!({
        "videoId": video_id,
        "contentCheckOk": true,
        "racyCheckOk": true,
        "playbackContext": {
            "contentPlaybackContext": {
                "html5Preference": "HTML5_PREF_WANTS",
            }
        },
    });
    if let Some(sts) = sts {
        body["playbackContext"]["contentPlaybackContext"]["signatureTimestamp"] = json!(sts);
    }
    if let Some(pot) = po_token {
        body["serviceIntegrityDimensions"] = json!({ "poToken": pot });
    }
    body
}

/// Body for `/next` (watch metadata / related / comments entry point).
pub fn build_next_body(video_id: &str) -> Value {
    json!({ "videoId": video_id, "contentCheckOk": true, "racyCheckOk": true })
}

/// Player build id from the iframe API bootstrap script.
pub fn extract_player_id(iframe_api: &str) -> Option<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re =
        RE.get_or_init(|| Regex::new(r"player\\?/([0-9a-fA-F]{8})\\?/").expect("static regex"));
    re.captures(iframe_api).map(|c| c[1].to_ascii_lowercase())
}

/// 5-digit `signatureTimestamp` from player JS.
pub fn extract_sts(player_js: &str) -> Option<u64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"(?:signatureTimestamp|sts)\s*:\s*(\d{5})").expect("static regex")
    });
    re.captures(player_js).and_then(|c| c[1].parse().ok())
}

/// Absolute player JS URL for a build id + variant path.
pub fn player_js_url(player_id: &str, variant_path: &str) -> Result<String, YouTubeError> {
    let id_ok = player_id.len() == 8 && player_id.bytes().all(|b| b.is_ascii_hexdigit());
    if !id_ok {
        return Err(YouTubeError::InvalidInput(format!(
            "invalid player id {player_id:?}"
        )));
    }
    Ok(format!(
        "https://www.youtube.com/s/player/{player_id}/{variant_path}"
    ))
}

/// Normalize curly apostrophes, case, and whitespace for playability matching.
fn normalize_playability_text(raw: &str) -> String {
    let replaced: String = raw
        .chars()
        .map(|c| match c {
            '\u{2019}' | '\u{2018}' | '\u{02bc}' | '\u{201b}' => '\'',
            _ => c,
        })
        .collect();
    replaced
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// True when `playabilityStatus` carries YouTube's guest-session / IP rate-limit
/// wording ("This content isn't available, try again later.") under a matching
/// failure status. Genuine unavailability (removed, private, region, age,
/// members-only, "Video unavailable") stays `Playability` / `NotFound`.
fn is_rate_limit_playability(status: &str, reason: &str, subreason: Option<&str>) -> bool {
    if !matches!(status, "UNPLAYABLE" | "ERROR" | "LOGIN_REQUIRED") {
        return false;
    }
    let combined = match subreason {
        Some(sub) if !sub.is_empty() && !reason.contains(sub) => format!("{reason} {sub}"),
        _ => reason.to_string(),
    };
    let norm = normalize_playability_text(&combined);
    let content_unavailable =
        norm.contains("content isn't available") || norm.contains("content is not available");
    content_unavailable && norm.contains("try again later")
}

/// Inspect `playabilityStatus`; `Ok(())` when the video is playable.
pub fn check_playability(json: &Value) -> Result<(), YouTubeError> {
    let Some(ps) = json.get("playabilityStatus") else {
        return Err(YouTubeError::Parse(
            "player response has no playabilityStatus".into(),
        ));
    };
    let status = ps
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    if status == "OK" {
        return Ok(());
    }
    let subreason = text_at(ps, "/errorScreen/playerErrorMessageRenderer/subreason");
    let reason = ps
        .get("reason")
        .and_then(text)
        .or_else(|| text_at(ps, "/errorScreen/playerErrorMessageRenderer/reason"))
        .or_else(|| subreason.clone())
        .or_else(|| ps.pointer("/messages/0").and_then(text))
        .unwrap_or_else(|| "unknown reason".to_string());
    let lower = reason.to_ascii_lowercase();
    if lower.contains("not a bot") || (lower.contains("confirm") && lower.contains("bot")) {
        return Err(YouTubeError::BotCheck(reason));
    }
    if is_rate_limit_playability(status, &reason, subreason.as_deref()) {
        let message = match subreason.as_deref() {
            Some(sub) if !sub.is_empty() && !reason.contains(sub) => {
                format!("{reason} ({sub})")
            }
            _ => reason,
        };
        return Err(YouTubeError::RateLimited(message));
    }
    if status == "ERROR"
        && (lower.contains("removed")
            || lower.contains("does not exist")
            || lower.contains("terminated")
            || lower.contains("is private")
            || lower.contains("private video"))
    {
        return Err(YouTubeError::NotFound(reason));
    }
    Err(YouTubeError::Playability {
        status: status.to_string(),
        reason,
    })
}

/// True when a playability reason indicates a "made for kids" restriction.
pub fn is_made_for_kids_reason(err: &YouTubeError) -> bool {
    match err {
        YouTubeError::Playability { reason, .. } => {
            let l = reason.to_ascii_lowercase();
            l.contains("made for kids") || l.contains("for kids")
        }
        _ => false,
    }
}

/// A format before signature / `n` application.
#[derive(Clone, Debug, PartialEq)]
pub struct PendingFormat {
    /// `url` holds the base (unsigned) URL.
    pub format: MediaFormat,
    /// Ciphered signature (`s`) when the format uses `signatureCipher`.
    pub sig_challenge: Option<String>,
    /// Query parameter that receives the solved signature (`sp`, default `signature`).
    pub sig_param: String,
    /// `n` throttling challenge present in the URL.
    pub n_challenge: Option<String>,
}

fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn byte_range(v: Option<&Value>) -> Option<ByteRange> {
    let v = v?;
    ByteRange::new(json_u64(v.get("start")?)?, json_u64(v.get("end")?)?)
}

fn split_mime(raw: &str) -> (String, String) {
    let mut parts = raw.splitn(2, ';');
    let mime = parts.next().unwrap_or_default().trim().to_ascii_lowercase();
    let codecs = parts
        .next()
        .and_then(|p| {
            let start = p.find("codecs=\"")? + 8;
            let end = p[start..].find('"')? + start;
            Some(p[start..end].trim().to_string())
        })
        .unwrap_or_default();
    (mime, codecs)
}

fn transfer_from_color(v: &Value) -> Option<u8> {
    match v
        .pointer("/colorInfo/transferCharacteristics")
        .and_then(Value::as_str)?
    {
        "COLOR_TRANSFER_CHARACTERISTICS_SMPTEST2084" => Some(16),
        "COLOR_TRANSFER_CHARACTERISTICS_ARIB_STD_B67" => Some(18),
        "COLOR_TRANSFER_CHARACTERISTICS_BT709" => Some(1),
        _ => None,
    }
}

/// Parse one entry of `streamingData.formats[]` / `adaptiveFormats[]`.
pub fn parse_format(v: &Value, from_progressive_list: bool) -> Option<PendingFormat> {
    if v.get("drmFamilies")
        .and_then(Value::as_array)
        .is_some_and(|families| !families.is_empty())
    {
        return None;
    }
    let itag = u32::try_from(json_u64(v.get("itag")?)?).ok()?;
    let (mime_type, codecs) = split_mime(v.get("mimeType").and_then(Value::as_str)?);
    let (base_url, sig_challenge, sig_param) =
        if let Some(url) = v.get("url").and_then(Value::as_str) {
            (url.to_string(), None, "signature".to_string())
        } else {
            let cipher = v
                .get("signatureCipher")
                .or_else(|| v.get("cipher"))
                .and_then(Value::as_str)?;
            let mut url = None;
            let mut s = None;
            let mut sp = None;
            for (k, val) in url::form_urlencoded::parse(cipher.as_bytes()) {
                match k.as_ref() {
                    "url" => url = Some(val.into_owned()),
                    "s" => s = Some(val.into_owned()),
                    "sp" => sp = Some(val.into_owned()),
                    _ => {}
                }
            }
            (url?, s, sp.unwrap_or_else(|| "signature".to_string()))
        };
    let parsed = Url::parse(&base_url).ok()?;
    let n_challenge = parsed
        .query_pairs()
        .find(|(k, _)| k == "n")
        .map(|(_, v)| v.into_owned())
        .filter(|n| !n.is_empty());

    let is_audio = mime_type.starts_with("audio/");
    let kind = if is_audio {
        FormatKind::AudioOnly
    } else if from_progressive_list || codecs.contains(',') {
        FormatKind::Progressive
    } else {
        FormatKind::VideoOnly
    };
    let audio_track = v.get("audioTrack").map(|t| {
        let id = t
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let display_name = t
            .get("displayName")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let track_type = t
            .get("audioTrackType")
            .and_then(Value::as_str)
            .map(String::from);
        let is_default = t
            .get("audioIsDefault")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let is_original = track_type.as_deref() == Some("ORIGINAL")
            || display_name.to_ascii_lowercase().contains("original");
        AudioTrackInfo {
            lang: id.split('.').next().unwrap_or_default().to_string(),
            id,
            display_name,
            is_default,
            is_original,
            track_type,
        }
    });
    let xtags = v.get("xtags").and_then(Value::as_str).map(String::from);
    let quality_label = v
        .get("qualityLabel")
        .and_then(Value::as_str)
        .map(String::from);
    let transfer = transfer_from_color(v);
    let is_hdr = matches!(transfer, Some(16 | 18))
        || v.pointer("/colorInfo/primaries").and_then(Value::as_str)
            == Some("COLOR_PRIMARIES_BT2020")
        || quality_label.as_deref().is_some_and(|q| q.contains("HDR"));
    let is_premium = !is_audio
        && (is_premium_video_itag(itag)
            || quality_label
                .as_deref()
                .is_some_and(quality_label_is_premium));
    let format = MediaFormat {
        itag,
        url: base_url,
        codec_family: CodecFamily::from_codecs(codecs.split(',').next().unwrap_or_default()),
        mime_type,
        codecs,
        kind,
        bitrate: v.get("bitrate").and_then(json_u64).unwrap_or(0),
        average_bitrate: v.get("averageBitrate").and_then(json_u64),
        width: v
            .get("width")
            .and_then(json_u64)
            .and_then(|w| u32::try_from(w).ok()),
        height: v
            .get("height")
            .and_then(json_u64)
            .and_then(|h| u32::try_from(h).ok()),
        fps: v
            .get("fps")
            .and_then(json_u64)
            .and_then(|f| u32::try_from(f).ok()),
        quality_label,
        content_length: v.get("contentLength").and_then(json_u64),
        approx_duration_ms: v.get("approxDurationMs").and_then(json_u64),
        init_range: byte_range(v.get("initRange")),
        index_range: byte_range(v.get("indexRange")),
        audio_sample_rate: v
            .get("audioSampleRate")
            .and_then(json_u64)
            .and_then(|r| u32::try_from(r).ok()),
        audio_channels: v
            .get("audioChannels")
            .and_then(json_u64)
            .and_then(|c| u32::try_from(c).ok()),
        is_drc: v.get("isDrc").and_then(Value::as_bool).unwrap_or(false)
            || xtags_is_drc(xtags.as_deref()),
        audio_track,
        xtags,
        is_hdr,
        transfer_characteristics: transfer,
        is_premium,
        loudness_db: v.get("loudnessDb").and_then(Value::as_f64),
        last_modified: v
            .get("lastModified")
            .and_then(Value::as_str)
            .map(String::from),
        is_otf: v.get("type").and_then(Value::as_str) == Some("FORMAT_STREAM_TYPE_OTF"),
        target_duration_sec: v.get("targetDurationSec").and_then(Value::as_f64),
    };
    Some(PendingFormat {
        format,
        sig_challenge,
        sig_param,
        n_challenge,
    })
}

/// Parsed (not yet deciphered) player response.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PlayerResponse {
    pub video: TubeVideoSummary,
    pub description: String,
    pub keywords: Vec<String>,
    pub is_live: bool,
    pub is_upcoming: bool,
    pub live: Option<LiveFacts>,
    pub is_made_for_kids: bool,
    pub upload_date: Option<String>,
    pub formats: Vec<PendingFormat>,
    pub hls_manifest_url: Option<String>,
    pub expires_in_secs: u64,
    pub captions: Vec<TubeCaptionTrack>,
    pub storyboard: Option<TubeStoryboardSpec>,
    pub loudness_db: Option<f64>,
}

impl PlayerResponse {
    /// Distinct `n` challenges across formats.
    pub fn n_challenges(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in &self.formats {
            if let Some(n) = &f.n_challenge {
                if !out.contains(n) {
                    out.push(n.clone());
                }
            }
        }
        out
    }

    /// Distinct signature challenges across formats.
    pub fn sig_challenges(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for f in &self.formats {
            if let Some(s) = &f.sig_challenge {
                if !out.contains(s) {
                    out.push(s.clone());
                }
            }
        }
        out
    }
}

/// Parse a successful player response (call [`check_playability`] first).
pub fn parse_player_response(
    json: &Value,
    expected_video_id: &str,
) -> Result<PlayerResponse, YouTubeError> {
    let details = json
        .get("videoDetails")
        .ok_or_else(|| YouTubeError::Parse("player response has no videoDetails".into()))?;
    let video_id = details
        .get("videoId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if video_id != expected_video_id {
        return Err(YouTubeError::Parse(format!(
            "player returned video {video_id:?} instead of {expected_video_id:?}"
        )));
    }
    let micro = json.pointer("/microformat/playerMicroformatRenderer");
    let is_upcoming = details
        .get("isUpcoming")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_live = !is_upcoming
        && (details
            .get("isLive")
            .and_then(Value::as_bool)
            .unwrap_or(false)
            || micro
                .and_then(|m| m.pointer("/liveBroadcastDetails/isLiveNow"))
                .and_then(Value::as_bool)
                .unwrap_or(false));
    let duration_secs = details
        .get("lengthSeconds")
        .and_then(json_u64)
        .or_else(|| {
            micro
                .and_then(|m| m.get("lengthSeconds"))
                .and_then(json_u64)
        })
        .filter(|d| *d > 0);
    let channel_id = details
        .get("channelId")
        .and_then(Value::as_str)
        .filter(|c| is_valid_yt_channel_id(c))
        .unwrap_or_default()
        .to_string();
    let published_at = micro
        .and_then(|m| m.get("publishDate").or_else(|| m.get("uploadDate")))
        .and_then(Value::as_str)
        .map(String::from);
    let is_made_for_kids = ["madeForKids", "isMadeForKids"].iter().any(|k| {
        find_key(json.get("microformat").unwrap_or(&Value::Null), k)
            .or_else(|| details.get(*k))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    });
    let video = TubeVideoSummary {
        video_id: video_id.to_string(),
        title: details.get("title").and_then(text).unwrap_or_default(),
        channel_id,
        channel_name: details
            .get("author")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        thumbnail_url: details
            .get("thumbnail")
            .and_then(best_thumbnail)
            .unwrap_or_else(|| video_thumbnail(video_id)),
        duration_secs,
        published_at,
        views: details.get("viewCount").and_then(json_u64),
        kind: if is_upcoming {
            TubeVideoKind::Upcoming
        } else if is_live {
            TubeVideoKind::Live
        } else {
            TubeVideoKind::Video
        },
        ..Default::default()
    };

    let streaming = json.get("streamingData");
    let mut formats = Vec::new();
    if let Some(sd) = streaming {
        for (list, progressive) in [("formats", true), ("adaptiveFormats", false)] {
            if let Some(items) = sd.get(list).and_then(Value::as_array) {
                formats.extend(
                    items
                        .iter()
                        .filter_map(|f| parse_format(f, progressive))
                        // Caption segments of a broadcast; see `LiveFacts::captions`.
                        .filter(|f| !is_text_mime(&f.format.mime_type)),
                );
            }
        }
    }
    let hls_manifest_url = streaming
        .and_then(|s| s.get("hlsManifestUrl"))
        .and_then(Value::as_str)
        .and_then(|u| validate_hls_manifest_url(u).ok())
        .map(String::from);
    let expires_in_secs = streaming
        .and_then(|s| s.get("expiresInSeconds"))
        .and_then(json_u64)
        .unwrap_or(21_540);

    Ok(PlayerResponse {
        description: details
            .get("shortDescription")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        keywords: details
            .get("keywords")
            .and_then(Value::as_array)
            .map(|k| {
                k.iter()
                    .filter_map(Value::as_str)
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        is_live,
        is_upcoming,
        live: parse_live_facts(json, is_live, is_upcoming),
        is_made_for_kids,
        upload_date: micro
            .and_then(|m| m.get("uploadDate"))
            .and_then(Value::as_str)
            .map(String::from),
        captions: parse_captions(json),
        storyboard: json
            .pointer("/storyboards/playerStoryboardSpecRenderer/spec")
            .and_then(Value::as_str)
            .and_then(|spec| parse_storyboard_spec(spec, duration_secs.unwrap_or(0) as f64)),
        loudness_db: json
            .pointer("/playerConfig/audioConfig/loudnessDb")
            .and_then(Value::as_f64),
        video,
        formats,
        hls_manifest_url,
        expires_in_secs,
    })
}

/// Caption tracks with absolute `fmt=vtt` timedtext URLs.
pub fn parse_captions(json: &Value) -> Vec<TubeCaptionTrack> {
    let Some(tracks) = json
        .pointer("/captions/playerCaptionsTracklistRenderer/captionTracks")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for t in tracks {
        let Some(base) = t.get("baseUrl").and_then(Value::as_str) else {
            continue;
        };
        let absolute = if base.starts_with('/') {
            format!("https://www.youtube.com{base}")
        } else {
            base.to_string()
        };
        let Ok(url) = validate_caption_url(&absolute) else {
            continue;
        };
        let vtt = with_query_param(&url, "fmt", "vtt");
        let lang = t
            .get("languageCode")
            .and_then(Value::as_str)
            .unwrap_or("und")
            .to_string();
        let is_auto = t.get("kind").and_then(Value::as_str) == Some("asr")
            || t.get("vssId")
                .and_then(Value::as_str)
                .is_some_and(|v| v.starts_with("a."));
        let mut label = t.get("name").and_then(text).unwrap_or_else(|| lang.clone());
        if is_auto && !label.to_ascii_lowercase().contains("auto") {
            label.push_str(" (auto-generated)");
        }
        out.push(TubeCaptionTrack {
            lang,
            label,
            is_auto,
            vtt_url: vtt.to_string(),
        });
    }
    out
}

/// Parse a `playerStoryboardSpecRenderer.spec` string, choosing the
/// highest-resolution level.
pub fn parse_storyboard_spec(spec: &str, duration_secs: f64) -> Option<TubeStoryboardSpec> {
    let mut parts = spec.split('|');
    let base = parts.next()?;
    let levels: Vec<&str> = parts.collect();
    let level_index = levels.len().checked_sub(1)?;
    let level = levels[level_index];
    let fields: Vec<&str> = level.split('#').collect();
    if fields.len() < 8 {
        return None;
    }
    let frame_width: u32 = fields[0].parse().ok()?;
    let frame_height: u32 = fields[1].parse().ok()?;
    let count: u32 = fields[2].parse().ok()?;
    let cols: u32 = fields[3].parse().ok()?;
    let rows: u32 = fields[4].parse().ok()?;
    let interval_ms: f64 = fields[5].parse().ok()?;
    let name = fields[6];
    let sigh = fields[7];
    if cols == 0 || rows == 0 || count == 0 {
        return None;
    }
    let interval_secs = if interval_ms > 0.0 {
        interval_ms / 1000.0
    } else if duration_secs > 0.0 {
        duration_secs / f64::from(count)
    } else {
        return None;
    };
    let per_sheet = cols * rows;
    let sheets = count.div_ceil(per_sheet).min(200);
    let mut sheet_urls = Vec::new();
    for m in 0..sheets {
        let file = name.replace("$M", &m.to_string());
        let mut url = base
            .replace("$L", &level_index.to_string())
            .replace("$N", &file);
        url.push_str(if url.contains('?') {
            "&sigh="
        } else {
            "?sigh="
        });
        url.push_str(sigh);
        match validate_yt_image_url(&url) {
            Ok(valid) => sheet_urls.push(valid.to_string()),
            Err(_) => return None,
        }
    }
    Some(TubeStoryboardSpec {
        frame_width,
        frame_height,
        cols,
        rows,
        interval_secs,
        sheet_urls,
    })
}

/// Apply solved challenges (and an optional GVS PO token) and validate URLs.
/// Formats whose challenges could not be solved are dropped when
/// `require_solutions` is set (JS clients); otherwise kept as-is.
pub fn finalize_formats(
    pending: &[PendingFormat],
    solution: Option<&JscSolution>,
    gvs_pot: Option<&str>,
    require_solutions: bool,
) -> Vec<MediaFormat> {
    let mut out = Vec::new();
    for p in pending {
        let Ok(mut url) = Url::parse(&p.format.url) else {
            continue;
        };
        if let Some(s) = &p.sig_challenge {
            match solution.and_then(|sol| sol.sig.get(s)) {
                Some(solved) => url = with_query_param(&url, &p.sig_param, solved),
                None => continue,
            }
        }
        if let Some(n) = &p.n_challenge {
            match solution.and_then(|sol| sol.n.get(n)) {
                Some(solved) => url = with_query_param(&url, "n", solved),
                None if require_solutions => continue,
                None => {}
            }
        }
        if let Some(pot) = gvs_pot {
            url = with_query_param(&url, "pot", pot);
        }
        if validate_googlevideo_url(url.as_str()).is_err() {
            continue;
        }
        let mut format = p.format.clone();
        format.url = url.to_string();
        out.push(format);
    }
    out
}

/// Metadata extracted from `/next`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NextInfo {
    pub title: Option<String>,
    pub description: Option<String>,
    pub published_text: Option<String>,
    pub view_count: Option<u64>,
    pub like_count: Option<u64>,
    pub channel_id: Option<String>,
    pub channel_name: Option<String>,
    pub channel_avatar_url: Option<String>,
    pub channel_verified: bool,
    pub subscriber_count_text: Option<String>,
    pub chapters: Vec<TubeChapter>,
    pub related: Vec<TubeVideoSummary>,
    pub comments_cursor: Option<String>,
    pub comments_count_text: Option<String>,
}

/// Parse a `/next` response.
pub fn parse_next_response(json: &Value) -> NextInfo {
    let mut info = NextInfo::default();
    if let Some(primary) = find_key(json, "videoPrimaryInfoRenderer") {
        info.title = primary.get("title").and_then(text);
        info.published_text = primary.get("dateText").and_then(text);
        info.view_count = text_at(primary, "/viewCount/videoViewCountRenderer/viewCount")
            .as_deref()
            .and_then(parse_count);
    }
    if let Some(owner) = find_key(json, "videoOwnerRenderer") {
        info.channel_name = owner.get("title").and_then(text);
        info.channel_id = owner
            .get("title")
            .and_then(browse_id_of)
            .or_else(|| browse_id_of(owner))
            .filter(|c| is_valid_yt_channel_id(c));
        info.channel_avatar_url = owner.get("thumbnail").and_then(best_thumbnail);
        info.subscriber_count_text = owner.get("subscriberCountText").and_then(text);
        info.channel_verified = owner
            .get("badges")
            .and_then(Value::as_array)
            .is_some_and(|b| {
                b.iter().any(|x| {
                    x.pointer("/metadataBadgeRenderer/style")
                        .and_then(Value::as_str)
                        .is_some_and(|s| s.contains("VERIFIED"))
                })
            });
    }
    if let Some(secondary) = find_key(json, "videoSecondaryInfoRenderer") {
        info.description = secondary
            .pointer("/attributedDescription/content")
            .and_then(Value::as_str)
            .map(String::from)
            .or_else(|| secondary.get("description").and_then(text));
    }
    info.like_count = parse_like_count(json);
    info.chapters = parse_chapters(json);
    if let Some(secondary_results) =
        json.pointer("/contents/twoColumnWatchNextResults/secondaryResults")
    {
        info.related = collect_videos(secondary_results);
    }
    info.comments_cursor = super::comments::extract_comments_token_from_next(json);
    info.comments_count_text = super::comments::extract_comments_count_from_next(json);
    info
}

fn parse_like_count(json: &Value) -> Option<u64> {
    for like in find_all(json, "likeButtonViewModel") {
        for label in find_all(like, "accessibilityText")
            .into_iter()
            .chain(find_all(like, "title"))
            .filter_map(Value::as_str)
        {
            if let Some(n) = parse_count(label).filter(|n| *n > 0) {
                return Some(n);
            }
        }
    }
    for factoid in find_all(json, "factoidRenderer")
        .into_iter()
        .chain(find_all(json, "factoidViewModel"))
    {
        let label = factoid
            .get("label")
            .and_then(text)
            .unwrap_or_default()
            .to_ascii_lowercase();
        if label.contains("like") {
            if let Some(n) = factoid
                .get("value")
                .and_then(text)
                .as_deref()
                .and_then(parse_count)
            {
                return Some(n);
            }
        }
    }
    None
}

/// Chapters from `chapterRenderer` (player bar) or `macroMarkersListItemRenderer`.
pub fn parse_chapters(json: &Value) -> Vec<TubeChapter> {
    let mut chapters: Vec<TubeChapter> = find_all(json, "chapterRenderer")
        .into_iter()
        .filter_map(|c| {
            Some(TubeChapter {
                title: c.get("title").and_then(text)?,
                start_secs: c.get("timeRangeStartMillis").and_then(json_u64)? as f64 / 1000.0,
                thumbnail_url: c.get("thumbnail").and_then(best_thumbnail),
            })
        })
        .collect();
    if chapters.is_empty() {
        chapters = find_all(json, "macroMarkersListItemRenderer")
            .into_iter()
            .filter_map(|m| {
                let start = m
                    .pointer("/onTap/watchEndpoint/startTimeSeconds")
                    .and_then(json_u64)
                    .or_else(|| {
                        m.get("timeDescription")
                            .and_then(text)
                            .as_deref()
                            .and_then(parse_duration_text)
                    })?;
                Some(TubeChapter {
                    title: m.get("title").and_then(text)?,
                    start_secs: start as f64,
                    thumbnail_url: m.get("thumbnail").and_then(best_thumbnail),
                })
            })
            .collect();
    }
    chapters.sort_by(|a, b| a.start_secs.total_cmp(&b.start_secs));
    chapters.dedup_by(|a, b| (a.start_secs - b.start_secs).abs() < 0.001);
    chapters
}

/// Fallback chapters from description timestamps (`0:00 Intro` lines; needs
/// at least three, starting at 0:00, strictly increasing).
pub fn chapters_from_description(description: &str) -> Vec<TubeChapter> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"^\s*(?:[-•*]\s*)?\(?((?:\d{1,2}:)?\d{1,2}:\d{2})\)?\s*[-–—:|]?\s*(.+?)\s*$")
            .expect("static regex")
    });
    let mut out: Vec<TubeChapter> = Vec::new();
    for line in description.lines() {
        if let Some(c) = re.captures(line) {
            let Some(start) = parse_duration_text(&c[1]) else {
                continue;
            };
            if out
                .last()
                .is_some_and(|prev| start as f64 <= prev.start_secs)
            {
                continue;
            }
            out.push(TubeChapter {
                title: c[2].to_string(),
                start_secs: start as f64,
                thumbnail_url: None,
            });
        }
    }
    if out.len() >= 3 && out[0].start_secs == 0.0 {
        out
    } else {
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn player_js_discovery() {
        let iframe = r#"var scriptUrl = 'https:\/\/www.youtube.com\/s\/player\/0004DE42\/www-widgetapi.vflset\/www-widgetapi.js';"#;
        assert_eq!(extract_player_id(iframe).as_deref(), Some("0004de42"));
        assert_eq!(
            extract_sts("var x={signatureTimestamp:20431,foo:1}"),
            Some(20431)
        );
        assert_eq!(extract_sts("sts:19876"), Some(19876));
        assert_eq!(
            player_js_url("0004de42", "player_ias.vflset/en_US/base.js").unwrap(),
            "https://www.youtube.com/s/player/0004de42/player_ias.vflset/en_US/base.js"
        );
        assert!(player_js_url("../../x", "a").is_err());
    }

    #[test]
    fn playability_classification() {
        assert!(check_playability(&json!({"playabilityStatus": {"status": "OK"}})).is_ok());
        let bot = json!({"playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "Sign in to confirm you’re not a bot"}});
        assert!(matches!(
            check_playability(&bot),
            Err(YouTubeError::BotCheck(_))
        ));
        let removed = json!({"playabilityStatus": {"status": "ERROR", "reason": "This video has been removed by the uploader"}});
        assert!(matches!(
            check_playability(&removed),
            Err(YouTubeError::NotFound(_))
        ));
        let age = json!({"playabilityStatus": {"status": "LOGIN_REQUIRED", "reason": "Sign in to confirm your age"}});
        assert!(matches!(
            check_playability(&age),
            Err(YouTubeError::Playability { .. })
        ));
        let offline = json!({"playabilityStatus": {"status": "LIVE_STREAM_OFFLINE", "reason": "Premieres in 2 hours"}});
        let err = check_playability(&offline).unwrap_err();
        assert!(err.is_definitive());
        let kids = json!({"playabilityStatus": {"status": "UNPLAYABLE",
            "errorScreen": {"playerErrorMessageRenderer": {"reason": {"simpleText": "This video is made for kids"}}}}});
        assert!(is_made_for_kids_reason(
            &check_playability(&kids).unwrap_err()
        ));
    }

    #[test]
    fn playability_rate_limit_exact_variants_and_near_misses() {
        // Exact wording across statuses, case variations, and straight/curly apostrophes.
        for (status, reason) in [
            (
                "UNPLAYABLE",
                "This content isn't available, try again later.",
            ),
            ("ERROR", "This content isn't available, try again later."),
            (
                "LOGIN_REQUIRED",
                "This content isn't available, try again later.",
            ),
            (
                "UNPLAYABLE",
                "This content isn\u{2019}t available, try again later.",
            ),
            (
                "UNPLAYABLE",
                "THIS CONTENT ISN'T AVAILABLE, TRY AGAIN LATER",
            ),
            ("ERROR", "This content is not available, try again later."),
            (
                "UNPLAYABLE",
                "This content isn\u{2018}t available. Try again later.",
            ),
        ] {
            let payload = json!({"playabilityStatus": {"status": status, "reason": reason}});
            assert!(
                matches!(
                    check_playability(&payload),
                    Err(YouTubeError::RateLimited(_))
                ),
                "expected RateLimited for ({status}, {reason:?}), got {:?}",
                check_playability(&payload)
            );
        }

        // Split reason + subreason in playerErrorMessageRenderer.
        let split = json!({
            "playabilityStatus": {
                "status": "UNPLAYABLE",
                "errorScreen": {
                    "playerErrorMessageRenderer": {
                        "reason": { "simpleText": "This content isn\u{2019}t available." },
                        "subreason": { "simpleText": "Try again later." }
                    }
                }
            }
        });
        assert!(matches!(
            check_playability(&split),
            Err(YouTubeError::RateLimited(ref m)) if m.contains("Try again later")
        ));

        // Near-misses and genuine unavailability MUST NOT map to RateLimited.
        for (status, reason) in [
            ("ERROR", "Video unavailable"),
            ("UNPLAYABLE", "Video unavailable"),
            ("UNPLAYABLE", "This content isn't available."),
            ("UNPLAYABLE", "This video isn't available anymore."),
            (
                "UNPLAYABLE",
                "This video is still processing, try again later.",
            ),
            (
                "LIVE_STREAM_OFFLINE",
                "This content isn't available, try again later.",
            ),
            ("LOGIN_REQUIRED", "This video is private"),
            ("UNPLAYABLE", "This video has been removed by the uploader"),
            (
                "UNPLAYABLE",
                "The uploader has not made this video available in your country",
            ),
            ("LOGIN_REQUIRED", "Sign in to confirm your age"),
            (
                "UNPLAYABLE",
                "Join this channel to get access to members-only content",
            ),
        ] {
            let payload = json!({"playabilityStatus": {"status": status, "reason": reason}});
            assert!(
                matches!(
                    check_playability(&payload),
                    Err(YouTubeError::Playability { .. })
                ),
                "expected Playability for ({status}, {reason:?}), got {:?}",
                check_playability(&payload)
            );
        }
    }

    #[test]
    fn storyboard_spec_highest_level() {
        let spec = "https://i.ytimg.com/sb/dQw4w9WgXcQ/storyboard3_L$L/$N.jpg?sqp=-oaymwGbA|48#27#100#10#10#0#default#rs$AOn4CLA|80#45#212#10#10#2000#M$M#rs$AOn4CLB|160#90#212#5#5#2000#M$M#rs$AOn4CLC";
        let sb = parse_storyboard_spec(spec, 212.0).unwrap();
        assert_eq!(
            (sb.frame_width, sb.frame_height, sb.cols, sb.rows),
            (160, 90, 5, 5)
        );
        assert_eq!(sb.interval_secs, 2.0);
        assert_eq!(sb.sheet_urls.len(), 9);
        assert_eq!(
            sb.sheet_urls[0],
            "https://i.ytimg.com/sb/dQw4w9WgXcQ/storyboard3_L2/M0.jpg?sqp=-oaymwGbA&sigh=rs$AOn4CLC"
        );
        assert!(parse_storyboard_spec(
            "https://evil.example/sb/$L/$N.jpg|48#27#100#10#10#0#M$M#rs$X",
            10.0
        )
        .is_none());
    }

    #[test]
    fn cipher_formats_and_finalize() {
        let v = json!({
            "itag": 251,
            "signatureCipher": "s=AOq0QJ8wRQIhAL&sp=sig&url=https%3A%2F%2Frr1---sn-abc.googlevideo.com%2Fvideoplayback%3Fexpire%3D1900000000%26n%3DnChallenge1%26clen%3D5000",
            "mimeType": "audio/webm; codecs=\"opus\"",
            "bitrate": 160000,
            "initRange": {"start": "0", "end": "265"},
            "indexRange": {"start": "266", "end": "999"},
            "contentLength": "5000",
            "audioSampleRate": "48000",
            "audioChannels": 2,
            "audioTrack": {"displayName": "English (US) original", "id": "en-US.4", "audioIsDefault": true},
            "xtags": "lang=en-US:acont=original",
            "isDrc": true
        });
        let p = parse_format(&v, false).unwrap();
        assert_eq!(p.sig_challenge.as_deref(), Some("AOq0QJ8wRQIhAL"));
        assert_eq!(p.sig_param, "sig");
        assert_eq!(p.n_challenge.as_deref(), Some("nChallenge1"));
        assert_eq!(p.format.kind, FormatKind::AudioOnly);
        assert_eq!(p.format.codec_family, CodecFamily::Opus);
        assert!(p.format.is_drc);
        assert!(p.format.audio_track.as_ref().unwrap().is_original);
        assert_eq!(p.format.audio_sample_rate, Some(48_000));
        assert!(p.format.has_valid_segment_base());

        let mut sol = JscSolution::default();
        sol.sig.insert("AOq0QJ8wRQIhAL".into(), "SOLVEDSIG".into());
        assert!(
            finalize_formats(std::slice::from_ref(&p), Some(&sol), None, true).is_empty(),
            "n unsolved"
        );
        sol.n.insert("nChallenge1".into(), "nSolved1".into());
        let out = finalize_formats(&[p], Some(&sol), Some("POTOKEN"), true);
        assert_eq!(out.len(), 1);
        let url = &out[0].url;
        assert!(
            url.contains("n=nSolved1")
                && url.contains("sig=SOLVEDSIG")
                && url.contains("pot=POTOKEN")
        );
        assert!(!url.contains("nChallenge1"));
    }

    #[test]
    fn description_chapters() {
        let desc = "Intro text\n0:00 Intro\n1:30 - Setup\n12:05 Deep dive\n1:02:03 Outro\nThanks";
        let ch = chapters_from_description(desc);
        assert_eq!(ch.len(), 4);
        assert_eq!(ch[1].title, "Setup");
        assert_eq!(ch[3].start_secs, 3723.0);
        assert!(
            chapters_from_description("1:00 a\n2:00 b\n3:00 c").is_empty(),
            "must start at 0:00"
        );
    }

    #[test]
    fn parse_format_detects_premium_video_and_skips_drm_streams() {
        let base_url =
            "https://rr1---sn-abc.googlevideo.com/videoplayback?expire=1900000000&clen=9000000";
        let f356 = parse_format(
            &json!({
                "itag": 356,
                "url": base_url,
                "mimeType": "video/webm; codecs=\"vp9\"",
                "bitrate": 4_500_000,
                "width": 1920,
                "height": 1080,
                "fps": 30,
                "qualityLabel": "1080p Premium",
                "contentLength": "9000000",
                "initRange": {"start": "0", "end": "219"},
                "indexRange": {"start": "220", "end": "1400"}
            }),
            false,
        )
        .expect("356 parses");
        assert!(f356.format.is_premium);
        assert!(f356.format.is_premium_video());
        assert_eq!(f356.format.quality_label.as_deref(), Some("1080p Premium"));

        let f721 = parse_format(
            &json!({
                "itag": 721,
                "url": base_url,
                "mimeType": "video/mp4; codecs=\"av01.0.09M.08\"",
                "bitrate": 2_200_000,
                "width": 1920,
                "height": 1080,
                "fps": 60,
                "qualityLabel": "1080p60 Premium",
                "contentLength": "9000000",
                "initRange": {"start": "0", "end": "699"},
                "indexRange": {"start": "700", "end": "1400"}
            }),
            false,
        )
        .expect("721 parses");
        assert!(f721.format.is_premium);
        assert!(f721.format.is_premium_video());
        assert_eq!(f721.format.fps, Some(60));

        // Audio streams are never flagged as Premium video even if an unexpected label appears.
        let audio_141 = parse_format(
            &json!({
                "itag": 141,
                "url": base_url,
                "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                "bitrate": 256_000,
                "qualityLabel": "Premium",
                "contentLength": "9000000"
            }),
            false,
        )
        .expect("141 parses");
        assert!(!audio_141.format.is_premium);
        assert!(!audio_141.format.is_premium_video());

        // DRM-protected streams cannot play through MSE without a CDM license and are skipped.
        let drm = parse_format(
            &json!({
                "itag": 356,
                "url": base_url,
                "mimeType": "video/webm; codecs=\"vp9\"",
                "bitrate": 4_500_000,
                "width": 1920,
                "height": 1080,
                "qualityLabel": "1080p Premium",
                "drmFamilies": ["WIDEVINE", "PLAYREADY"]
            }),
            false,
        );
        assert!(drm.is_none(), "DRM formats must be skipped");
    }
}
