//! Normalised media formats, format selection, DASH MPD synthesis, YouTube
//! WebVTT clean-up, and the [`StreamSource`] abstraction used to fetch media bytes.

use crate::clients::ClientProfile;
use crate::egress::validate_googlevideo_url;
use crate::error::YouTubeError;
use crate::live::LiveFacts;
use base64::Engine as _;
use chrono::{DateTime, Utc};
use futures::future::BoxFuture;
use mchub_models::{
    TubeAudioTrackOption, TubeCaptionTrack, TubeChapter, TubeQualityOption, TubeStoryboardSpec,
    TubeVideoSummary,
};
use quick_xml::events::{BytesDecl, BytesText, Event};
use quick_xml::Writer;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use url::Url;

/// Inclusive byte range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

impl ByteRange {
    pub fn new(start: u64, end: u64) -> Option<Self> {
        (start <= end).then_some(Self { start, end })
    }

    /// `start-end` as used by DASH `indexRange` / `range`.
    pub fn as_dash(&self) -> String {
        format!("{}-{}", self.start, self.end)
    }
}

/// Codec family used to group DASH AdaptationSets.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodecFamily {
    Avc1,
    Vp9,
    Av1,
    Aac,
    Opus,
    Ec3,
    Ac3,
    Other,
}

impl CodecFamily {
    pub fn from_codecs(codecs: &str) -> Self {
        let c = codecs.trim().to_ascii_lowercase();
        if c.starts_with("avc1") || c.starts_with("avc3") {
            Self::Avc1
        } else if c.starts_with("vp9") || c.starts_with("vp09") {
            Self::Vp9
        } else if c.starts_with("av01") {
            Self::Av1
        } else if c.starts_with("mp4a") {
            Self::Aac
        } else if c.starts_with("opus") {
            Self::Opus
        } else if c.starts_with("ec-3") {
            Self::Ec3
        } else if c.starts_with("ac-3") {
            Self::Ac3
        } else {
            Self::Other
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Avc1 => "avc1",
            Self::Vp9 => "vp9",
            Self::Av1 => "av01",
            Self::Aac => "mp4a",
            Self::Opus => "opus",
            Self::Ec3 => "ec-3",
            Self::Ac3 => "ac-3",
            Self::Other => "other",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Avc1 => "H.264",
            Self::Vp9 => "VP9",
            Self::Av1 => "AV1",
            Self::Aac => "AAC",
            Self::Opus => "Opus",
            Self::Ec3 => "E-AC-3",
            Self::Ac3 => "AC-3",
            Self::Other => "Other",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FormatKind {
    VideoOnly,
    AudioOnly,
    Progressive,
}

/// Audio track metadata for multi-language / dubbed videos.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrackInfo {
    pub id: String,
    pub display_name: String,
    pub lang: String,
    #[serde(default)]
    pub is_default: bool,
    #[serde(default)]
    pub is_original: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub track_type: Option<String>,
}

/// One normalised, playable (deciphered) stream.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MediaFormat {
    pub itag: u32,
    /// Fully deciphered googlevideo URL (validated by the extractor).
    pub url: String,
    /// Container MIME type without parameters (`video/mp4`, `audio/webm`).
    pub mime_type: String,
    /// RFC 6381 codecs string (`avc1.640028`, `opus`).
    pub codecs: String,
    pub codec_family: CodecFamily,
    pub kind: FormatKind,
    pub bitrate: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub average_bitrate: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_length: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approx_duration_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub init_range: Option<ByteRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub index_range: Option<ByteRange>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_sample_rate: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_channels: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio_track: Option<AudioTrackInfo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub xtags: Option<String>,
    #[serde(default)]
    pub is_drc: bool,
    #[serde(default)]
    pub is_hdr: bool,
    /// CICP transfer characteristics (16 = PQ, 18 = HLG) when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transfer_characteristics: Option<u8>,
    /// Enhanced-bitrate YouTube Premium video rendition (`1080p Premium`, `1080p60 Premium`).
    #[serde(default)]
    pub is_premium: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_db: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_modified: Option<String>,
    /// OTF / segmented streams cannot be described with `SegmentBase`.
    #[serde(default)]
    pub is_otf: bool,
    /// Live / post-live segment duration (present on live adaptive formats).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_duration_sec: Option<f64>,
}

/// Decode YouTube `xtags` (base64url protobuf of key/value pairs) into pairs
/// such as `("lang","en-US")`, `("acont","original")`, `("drc","1")`.
pub fn decode_xtags(xtags: &str) -> Vec<(String, String)> {
    let cleaned: String = urlencoding::decode(xtags)
        .map(|c| c.into_owned())
        .unwrap_or_else(|_| xtags.to_string())
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_");
    let Ok(bytes) = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(cleaned.as_bytes())
    else {
        return plaintext_xtags(xtags);
    };
    let mut pairs = Vec::new();
    for entry in proto_length_fields(&bytes, 1) {
        let key = proto_length_fields(entry, 1)
            .first()
            .map(|b| String::from_utf8_lossy(b).into_owned());
        let value = proto_length_fields(entry, 2)
            .first()
            .map(|b| String::from_utf8_lossy(b).into_owned());
        if let (Some(k), Some(v)) = (key, value) {
            pairs.push((k, v));
        }
    }
    if pairs.is_empty() {
        plaintext_xtags(xtags)
    } else {
        pairs
    }
}

/// Some clients surface `xtags` as `key=value:key=value` plaintext.
fn plaintext_xtags(raw: &str) -> Vec<(String, String)> {
    raw.split([':', ',', '&'])
        .filter_map(|part| part.split_once('='))
        .filter(|(k, v)| !k.is_empty() && !v.is_empty())
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn read_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    for shift in (0..64).step_by(7) {
        let byte = *buf.get(*pos)?;
        *pos += 1;
        result |= u64::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            return Some(result);
        }
    }
    None
}

/// All length-delimited payloads with field number `field` (best effort).
fn proto_length_fields(buf: &[u8], field: u64) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut pos = 0usize;
    while pos < buf.len() {
        let Some(tag) = read_varint(buf, &mut pos) else {
            break;
        };
        let (num, wire) = (tag >> 3, tag & 7);
        match wire {
            0 => {
                if read_varint(buf, &mut pos).is_none() {
                    break;
                }
            }
            1 => pos += 8,
            2 => {
                let Some(len) = read_varint(buf, &mut pos) else {
                    break;
                };
                let Ok(len) = usize::try_from(len) else { break };
                let Some(end) = pos.checked_add(len).filter(|e| *e <= buf.len()) else {
                    break;
                };
                if num == field {
                    out.push(&buf[pos..end]);
                }
                pos = end;
            }
            5 => pos += 4,
            _ => break,
        }
    }
    out
}

/// Known YouTube enhanced-bitrate ("Premium") video itags:
/// - `356`: 1080p VP9 Premium (DASH WebM)
/// - `616`: 1080p VP9 Premium (HLS MP4)
/// - `721`: 1080p / 1080p60 AV1 Premium (DASH MP4)
pub fn is_premium_video_itag(itag: u32) -> bool {
    matches!(itag, 356 | 616 | 721)
}

/// True when YouTube's `qualityLabel` denotes an enhanced-bitrate Premium rendition
/// (e.g. `"1080p Premium"`, `"1080p60 Premium"`).
pub fn quality_label_is_premium(label: &str) -> bool {
    label
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|word| word.eq_ignore_ascii_case("premium"))
}

impl MediaFormat {
    /// `mp4` / `webm` / other subtype of the MIME type.
    pub fn container(&self) -> &str {
        self.mime_type.split('/').nth(1).unwrap_or("bin")
    }

    pub fn is_video(&self) -> bool {
        matches!(self.kind, FormatKind::VideoOnly | FormatKind::Progressive)
    }

    /// True when this is an enhanced-bitrate YouTube Premium video stream.
    ///
    /// Also checks `quality_label` and known Premium video itags (`356`, `616`, `721`)
    /// so cached formats serialized before `is_premium` existed are still recognized.
    pub fn is_premium_video(&self) -> bool {
        self.is_video()
            && (self.is_premium
                || is_premium_video_itag(self.itag)
                || self
                    .quality_label
                    .as_deref()
                    .is_some_and(quality_label_is_premium))
    }

    pub fn is_audio_only(&self) -> bool {
        self.kind == FormatKind::AudioOnly
    }

    /// Stable short hash of `xtags` (`"0"` when absent, `"drc"` for tagless DRC
    /// variants) used in sealed stream keys.
    pub fn xtags_hash(&self) -> String {
        match self.xtags.as_deref().filter(|x| !x.is_empty()) {
            Some(x) => hex::encode(&Sha256::digest(x.as_bytes())[..8]),
            None if self.is_drc => "drc".to_string(),
            None => "0".to_string(),
        }
    }

    /// Unique representation id (`itag` or `itag-xtagshash`).
    pub fn representation_id(&self) -> String {
        let xh = self.xtags_hash();
        if xh == "0" {
            self.itag.to_string()
        } else {
            format!("{}-{xh}", self.itag)
        }
    }

    /// Height for quality capping: the shorter edge, so a 1080x1920 Short is "1080p".
    pub fn quality_height(&self) -> Option<u32> {
        match (self.width, self.height) {
            (Some(w), Some(h)) if w > 0 && h > 0 => Some(w.min(h)),
            (_, h) => h,
        }
    }

    /// `contentLength`, falling back to the URL's `clen=` parameter.
    pub fn effective_content_length(&self) -> Option<u64> {
        self.content_length
            .or_else(|| self.url_param("clen").and_then(|v| v.parse().ok()))
    }

    /// A query parameter of the media URL.
    pub fn url_param(&self, name: &str) -> Option<String> {
        Url::parse(&self.url)
            .ok()?
            .query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    }

    /// Unix expiry from the URL's `expire=` parameter.
    pub fn url_expiry(&self) -> Option<i64> {
        self.url_param("expire").and_then(|v| v.parse().ok())
    }

    /// True when `initRange` and `indexRange` are present, ordered, and lie
    /// inside the known content length.
    pub fn has_valid_segment_base(&self) -> bool {
        let (Some(init), Some(index)) = (self.init_range, self.index_range) else {
            return false;
        };
        let Some(len) = self.effective_content_length().filter(|l| *l > 0) else {
            return false;
        };
        init.start <= init.end
            && index.start <= index.end
            && init.end < len
            && index.end < len
            && init.end < index.start
    }

    /// Language of the audio track (BCP-47-ish), from `audioTrack.id`, xtags, or `und`.
    pub fn language(&self) -> String {
        if let Some(track) = &self.audio_track {
            if !track.lang.is_empty() {
                return track.lang.clone();
            }
        }
        if let Some(x) = &self.xtags {
            if let Some((_, v)) = decode_xtags(x).into_iter().find(|(k, _)| k == "lang") {
                return v;
            }
        }
        "und".to_string()
    }

    /// Group key for audio tracks (`id` of the audio track, else language + role suffix).
    pub fn audio_track_key(&self) -> String {
        match &self.audio_track {
            Some(t) if !t.id.is_empty() => t.id.clone(),
            _ => {
                let lang = self.language();
                if self.is_descriptive_audio() {
                    format!("{lang}.descriptive")
                } else {
                    lang
                }
            }
        }
    }

    /// Whether this audio stream is an audio-description (visually impaired) track.
    pub fn is_descriptive_audio(&self) -> bool {
        if let Some(track) = &self.audio_track {
            if track
                .track_type
                .as_deref()
                .is_some_and(|t| t.to_ascii_uppercase().contains("DESCRIPTIVE"))
                || track
                    .display_name
                    .to_ascii_lowercase()
                    .contains("descriptive")
            {
                return true;
            }
        }
        self.xtags.as_deref().is_some_and(|x| {
            decode_xtags(x)
                .iter()
                .any(|(k, v)| k == "acont" && v.eq_ignore_ascii_case("descriptive"))
        })
    }

    /// Whether this audio stream is an auto-generated dub (`DUBBED_AUTO` / `acont=dubbed-auto`).
    pub fn is_auto_dubbed_audio(&self) -> bool {
        if let Some(track) = &self.audio_track {
            if track
                .track_type
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("DUBBED_AUTO"))
                || track
                    .display_name
                    .to_ascii_lowercase()
                    .contains("auto-dubbed")
            {
                return true;
            }
        }
        self.xtags.as_deref().is_some_and(|x| {
            decode_xtags(x)
                .iter()
                .any(|(k, v)| k == "acont" && v.eq_ignore_ascii_case("dubbed-auto"))
        })
    }

    /// Whether this audio stream is the original (not dubbed / auto-translated) track.
    pub fn is_original_audio(&self) -> bool {
        if let Some(track) = &self.audio_track {
            if track.is_original
                || track
                    .track_type
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case("ORIGINAL"))
            {
                return true;
            }
        }
        self.xtags.as_deref().is_some_and(|x| {
            decode_xtags(x)
                .iter()
                .any(|(k, v)| k == "acont" && v == "original")
        })
    }

    pub(crate) fn bandwidth(&self) -> u64 {
        if self.bitrate > 0 {
            self.bitrate
        } else {
            self.average_bitrate.unwrap_or(1)
        }
    }
}

/// True when a BCP-47 / ISO-639 language tag refers to English (`en`, `en-US`, `en_GB`, `eng`).
pub fn is_english_lang(lang: &str) -> bool {
    let primary = lang.trim().split(['-', '_']).next().unwrap_or_default();
    primary.eq_ignore_ascii_case("en") || primary.eq_ignore_ascii_case("eng")
}

/// Priority rank for choosing the default audio track (English first, then original/default):
/// 1. Standard (non-descriptive) English track
/// 2. Normal audio before audio-description
/// 3. Standard dynamic range before DRC ("stable volume")
/// 4. Original track before dubbed
/// 5. Manual dub before auto-dub
/// 6. Upstream `audioIsDefault` flag
fn audio_default_rank(f: &MediaFormat) -> (bool, bool, bool, bool, bool, bool) {
    let is_en = is_english_lang(&f.language());
    let is_desc = f.is_descriptive_audio();
    let is_orig = f.is_original_audio();
    let is_auto_dub = f.is_auto_dubbed_audio();
    let is_def = f.audio_track.as_ref().is_some_and(|t| t.is_default);
    (
        is_en && !is_desc,
        !is_desc,
        !f.is_drc,
        is_orig,
        !is_auto_dub,
        is_def,
    )
}

fn preferred_main_audio_key<'a>(
    audio: impl IntoIterator<Item = &'a MediaFormat>,
) -> Option<(String, bool)> {
    audio
        .into_iter()
        .max_by(|a, b| {
            audio_default_rank(a)
                .cmp(&audio_default_rank(b))
                .then_with(|| a.bandwidth().cmp(&b.bandwidth()))
                .then_with(|| b.audio_track_key().cmp(&a.audio_track_key()))
        })
        .map(|f| (f.audio_track_key(), f.is_drc))
}

pub(crate) fn format_audio_label(f: &MediaFormat, is_drc: bool) -> String {
    let base = f
        .audio_track
        .as_ref()
        .map(|t| t.display_name.clone())
        .filter(|n| !n.is_empty())
        .unwrap_or_else(|| f.language());
    if is_drc && !base.to_ascii_lowercase().contains("stable volume") {
        format!("{base} (stable volume)")
    } else {
        base
    }
}

/// Detect DRC (dynamic range compression) audio from `xtags` / flags.
pub fn xtags_is_drc(xtags: Option<&str>) -> bool {
    let Some(raw) = xtags else { return false };
    raw.contains("drc=1")
        || decode_xtags(raw)
            .iter()
            .any(|(k, v)| k == "drc" && v == "1")
}

/// Everything extracted from one successful `/player` call (+ `next` merge).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractedPlayer {
    /// Card-level metadata (title, channel, duration, views, thumbnail, kind).
    pub video: TubeVideoSummary,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub formats: Vec<MediaFormat>,
    #[serde(default)]
    pub captions: Vec<TubeCaptionTrack>,
    #[serde(default)]
    pub chapters: Vec<TubeChapter>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub storyboard: Option<TubeStoryboardSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hls_manifest_url: Option<String>,
    pub expires_at: DateTime<Utc>,
    #[serde(default)]
    pub expires_in_secs: u64,
    /// When the visitor session these URLs belong to was minted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub client_used: String,
    #[serde(default)]
    pub is_live: bool,
    #[serde(default)]
    pub is_upcoming: bool,
    /// Set for broadcasts that are on air, or ended with their segments still being served.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live: Option<LiveFacts>,
    #[serde(default)]
    pub is_made_for_kids: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quality_note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub like_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub upload_date: Option<String>,
    #[serde(default)]
    pub keywords: Vec<String>,
    #[serde(default)]
    pub related: Vec<TubeVideoSummary>,
    /// Comments continuation token discovered in `next` (opaque cursor).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comments_cursor: Option<String>,
    /// Display comment count from `next` (e.g. `"1.2K"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub comments_count_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subscriber_count_text: Option<String>,
    /// Player-level loudness metadata (`/playerConfig/audioConfig/loudnessDb`),
    /// used as a fallback when individual format objects omit `loudnessDb`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loudness_db: Option<f64>,
}

impl ExtractedPlayer {
    /// Duration in seconds (video details, else longest format).
    pub fn duration_secs(&self) -> f64 {
        if let Some(d) = self.video.duration_secs.filter(|d| *d > 0) {
            return d as f64;
        }
        self.formats
            .iter()
            .filter_map(|f| f.approx_duration_ms)
            .max()
            .map(|ms| ms as f64 / 1000.0)
            .unwrap_or(0.0)
    }
}

/// Result of [`select_formats`].
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct FormatSelection {
    /// Adaptive video-only streams with valid SegmentBase ranges (best first).
    pub video: Vec<MediaFormat>,
    /// Adaptive audio-only streams, deduplicated by `(itag, xtags)` (best first).
    pub audio: Vec<MediaFormat>,
    /// Progressive muxed fallback (itag 18 preferred).
    pub progressive: Option<MediaFormat>,
    /// Single-file audio-only fallback (itag 140, original / default track).
    pub audio_only_m4a: Option<MediaFormat>,
    /// True when `max_height` removed at least one stream.
    pub capped_by_max_height: bool,
}

impl FormatSelection {
    pub fn is_empty(&self) -> bool {
        self.video.is_empty()
            && self.audio.is_empty()
            && self.progressive.is_none()
            && self.audio_only_m4a.is_none()
    }

    /// True when a DASH manifest can be built (adaptive video + audio).
    pub fn supports_dash(&self) -> bool {
        !self.video.is_empty() && !self.audio.is_empty()
    }

    /// Distinct quality options (height/fps/codec/premium/HDR), best first.
    pub fn qualities(&self) -> Vec<TubeQualityOption> {
        let mut seen = Vec::new();
        let mut out = Vec::new();
        for f in &self.video {
            let height = f.quality_height().unwrap_or(0).min(u32::from(u16::MAX)) as u16;
            let fps = f.fps.unwrap_or(30).min(u32::from(u16::MAX)) as u16;
            let is_premium = f.is_premium_video();
            let key = (height, fps, f.codec_family, is_premium, f.is_hdr);
            if seen.contains(&key) {
                continue;
            }
            seen.push(key);
            let fps_suffix = if fps > 30 {
                fps.to_string()
            } else {
                String::new()
            };
            let premium = if is_premium { " Premium" } else { "" };
            let hdr = if f.is_hdr { " HDR" } else { "" };
            out.push(TubeQualityOption {
                height,
                fps,
                codec: f.codec_family.as_str().to_string(),
                label: format!(
                    "{height}p{fps_suffix}{premium}{hdr} · {}",
                    f.codec_family.label()
                ),
                is_premium,
            });
        }
        out
    }

    /// Distinct audio track options (one per track/DRC group).
    pub fn audio_tracks(&self) -> Vec<TubeAudioTrackOption> {
        let mut out: Vec<TubeAudioTrackOption> = Vec::new();
        for f in &self.audio {
            let base = f.audio_track_key();
            let id = if f.is_drc {
                format!("{base}.drc")
            } else {
                base
            };
            if out.iter().any(|t| t.id == id) {
                continue;
            }
            let label = format_audio_label(f, f.is_drc);
            out.push(TubeAudioTrackOption {
                id,
                lang: f.language(),
                label,
                is_original: f.is_original_audio(),
                is_drc: f.is_drc,
            });
        }
        out
    }
}

/// Applies the server's height cap (`0` = none) and sorts best first. The flag says whether
/// anything was removed.
pub(crate) fn cap_and_rank_video(
    mut video: Vec<MediaFormat>,
    max_height: u16,
) -> (Vec<MediaFormat>, bool) {
    let before = video.len();
    if max_height > 0 {
        let height = |f: &MediaFormat| f.quality_height().unwrap_or(0);
        // A cap below the smallest rung keeps that rung.
        let smallest = video.iter().map(height).min().unwrap_or(0);
        let cap = u32::from(max_height).max(smallest);
        video.retain(|f| height(f) <= cap);
    }
    video.sort_by(|a, b| {
        b.quality_height()
            .cmp(&a.quality_height())
            .then(b.fps.cmp(&a.fps))
            .then(b.is_premium_video().cmp(&a.is_premium_video()))
            .then(b.bandwidth().cmp(&a.bandwidth()))
    });
    let capped = video.len() < before;
    (video, capped)
}

/// One entry per `(itag, xtags)`, the default track first.
pub(crate) fn dedupe_and_rank_audio<'a>(
    formats: impl Iterator<Item = &'a MediaFormat>,
) -> Vec<MediaFormat> {
    let mut audio: Vec<MediaFormat> = Vec::new();
    for f in formats {
        if audio.iter().any(|a| a.itag == f.itag && a.xtags == f.xtags) {
            continue;
        }
        let mut f = f.clone();
        f.is_drc = f.is_drc || xtags_is_drc(f.xtags.as_deref());
        audio.push(f);
    }
    let main_audio_key = preferred_main_audio_key(audio.iter());
    let is_main = |f: &MediaFormat| {
        main_audio_key
            .as_ref()
            .is_some_and(|(k, drc)| f.audio_track_key() == *k && f.is_drc == *drc)
    };
    audio.sort_by(|a, b| {
        is_main(b)
            .cmp(&is_main(a))
            .then_with(|| a.is_drc.cmp(&b.is_drc))
            .then_with(|| audio_default_rank(b).cmp(&audio_default_rank(a)))
            .then_with(|| b.bandwidth().cmp(&a.bandwidth()))
            .then_with(|| a.audio_track_key().cmp(&b.audio_track_key()))
    });
    audio
}

/// Filter, validate, deduplicate and rank formats. `max_height == 0` = uncapped.
pub fn select_formats(formats: &[MediaFormat], max_height: u16) -> FormatSelection {
    let mut selection = FormatSelection::default();
    // Unknown codec families (e.g. IAMF immersive audio, `iamf.*`) are not
    // MSE-playable in browsers; keep them out of the synthesized MPD.
    let dash_codec = |f: &&MediaFormat| f.codec_family != CodecFamily::Other;

    let on_demand = |f: &&MediaFormat| {
        !f.is_otf && f.target_duration_sec.is_none() && f.has_valid_segment_base()
    };

    let video = formats
        .iter()
        .filter(|f| f.kind == FormatKind::VideoOnly)
        .filter(dash_codec)
        .filter(on_demand)
        .cloned()
        .collect();
    (selection.video, selection.capped_by_max_height) = cap_and_rank_video(video, max_height);
    selection.audio = dedupe_and_rank_audio(
        formats
            .iter()
            .filter(|f| f.kind == FormatKind::AudioOnly)
            .filter(dash_codec)
            .filter(on_demand),
    );

    let progressive: Vec<&MediaFormat> = formats
        .iter()
        .filter(|f| f.kind == FormatKind::Progressive)
        .collect();
    selection.progressive = progressive
        .iter()
        .copied()
        .filter(|f| f.itag == 18)
        .max_by(|a, b| audio_default_rank(a).cmp(&audio_default_rank(b)))
        .or_else(|| {
            progressive.iter().copied().min_by(|a, b| {
                a.quality_height()
                    .unwrap_or(u32::MAX)
                    .cmp(&b.quality_height().unwrap_or(u32::MAX))
                    .then_with(|| audio_default_rank(b).cmp(&audio_default_rank(a)))
            })
        })
        .cloned();

    let m4a: Vec<MediaFormat> = formats
        .iter()
        .filter(|f| f.itag == 140 && f.kind == FormatKind::AudioOnly)
        .map(|f| {
            let mut f = f.clone();
            f.is_drc = f.is_drc || xtags_is_drc(f.xtags.as_deref());
            f
        })
        .collect();
    selection.audio_only_m4a = m4a
        .iter()
        .max_by(|a, b| {
            audio_default_rank(a)
                .cmp(&audio_default_rank(b))
                .then_with(|| a.bandwidth().cmp(&b.bandwidth()))
                .then_with(|| b.audio_track_key().cmp(&a.audio_track_key()))
        })
        .cloned();
    selection
}

/// Priority rank for choosing a Music audio-only stream:
/// 1. Standard audio before audio-description
/// 2. Standard dynamic range before DRC ("stable volume")
/// 3. Original-language track before dubbed
/// 4. Non-auto-dubbed before auto-dubbed
/// 5. Upstream `audioIsDefault` flag
/// 6. Format tier: itag 140 (AAC m4a) > other AAC m4a > Opus (webm) > other audio/mp4
/// 7. Higher bandwidth within the same tier
fn music_audio_rank(f: &MediaFormat) -> (bool, bool, bool, bool, bool, u8, u64) {
    let not_desc = !f.is_descriptive_audio();
    let not_drc = !f.is_drc;
    let is_orig = f.is_original_audio();
    let not_auto_dub = !f.is_auto_dubbed_audio();
    let is_def = f.audio_track.as_ref().is_some_and(|t| t.is_default);
    let tier = if f.itag == 140 && f.mime_type == "audio/mp4" {
        4u8
    } else if f.mime_type == "audio/mp4" && f.codec_family == CodecFamily::Aac {
        3u8
    } else if f.codec_family == CodecFamily::Opus || f.mime_type == "audio/webm" {
        2u8
    } else {
        1u8
    };
    (
        not_desc,
        not_drc,
        is_orig,
        not_auto_dub,
        is_def,
        tier,
        f.bandwidth(),
    )
}

/// Select the best single-file audio-only format for Music playback.
///
/// Prefers AAC `itag 140`, then other AAC `audio/mp4`, then `opus` (`audio/webm`),
/// never picks a DRC variant when a normal one exists, and prefers the
/// original-language track over dubs. Requires a positive content length so the
/// format can be sealed and range-proxied.
pub fn select_audio_format(formats: &[MediaFormat]) -> Option<MediaFormat> {
    let candidates: Vec<MediaFormat> = formats
        .iter()
        .filter(|f| {
            f.kind == FormatKind::AudioOnly
                && !f.is_otf
                && f.target_duration_sec.is_none()
                && f.codec_family != CodecFamily::Other
                && matches!(f.mime_type.as_str(), "audio/mp4" | "audio/webm")
                && f.effective_content_length().is_some_and(|len| len > 0)
        })
        .map(|f| {
            let mut cloned = f.clone();
            cloned.is_drc = cloned.is_drc || xtags_is_drc(cloned.xtags.as_deref());
            cloned
        })
        .collect();
    candidates.into_iter().max_by(|a, b| {
        music_audio_rank(a)
            .cmp(&music_audio_rank(b))
            .then_with(|| b.audio_track_key().cmp(&a.audio_track_key()))
    })
}

/// External WebVTT track attached to a synthesized MPD.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MpdTextTrack {
    pub lang: String,
    pub label: String,
    pub url: String,
    #[serde(default)]
    pub is_auto: bool,
}

impl MpdTextTrack {
    /// Build from caption tracks with a URL mapper (e.g. McHub caption proxy routes).
    pub fn from_captions(
        captions: &[TubeCaptionTrack],
        url_for: impl Fn(&TubeCaptionTrack) -> String,
    ) -> Vec<Self> {
        captions
            .iter()
            .map(|c| Self {
                lang: c.lang.clone(),
                label: c.label.clone(),
                url: url_for(c),
                is_auto: c.is_auto,
            })
            .collect()
    }
}

fn mpd_duration(secs: f64) -> String {
    let secs = if secs.is_finite() && secs > 0.0 {
        secs
    } else {
        0.0
    };
    format!("PT{secs:.3}S")
}

pub(crate) type XmlResult = std::io::Result<()>;

fn write_text_element(w: &mut Writer<Vec<u8>>, name: &str, text: &str) -> XmlResult {
    w.create_element(name)
        .write_text_content(BytesText::new(text))?;
    Ok(())
}

fn write_segment_base(w: &mut Writer<Vec<u8>>, f: &MediaFormat) -> XmlResult {
    let (Some(init), Some(index)) = (f.init_range, f.index_range) else {
        return Ok(());
    };
    let index_range = index.as_dash();
    let init_range = init.as_dash();
    w.create_element("SegmentBase")
        .with_attribute(("indexRange", index_range.as_str()))
        .with_attribute(("indexRangeExact", "true"))
        .write_inner_content(|w| {
            w.create_element("Initialization")
                .with_attribute(("range", init_range.as_str()))
                .write_empty()?;
            Ok(())
        })?;
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct VideoGroupKey {
    family: CodecFamily,
    mime: String,
    hdr: bool,
    premium: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct AudioGroupKey {
    track: String,
    mime: String,
    drc: bool,
}

/// Synthesize a static on-demand DASH MPD (`isoff-on-demand`) for the selected
/// formats. Video is grouped into AdaptationSets by codec family (and MIME /
/// HDR), audio by track + MIME (+ DRC) with a `main`/`alternate` Role, and
/// WebVTT tracks become text AdaptationSets. `url_for_format` maps each format
/// to the URL emitted in `<BaseURL>` (McHub uses `/api/hub/tube/s/{sealed}`).
pub fn synthesize_dash_mpd<F>(
    duration_secs: f64,
    video: &[MediaFormat],
    audio: &[MediaFormat],
    text: &[MpdTextTrack],
    url_for_format: F,
) -> String
where
    F: Fn(&MediaFormat) -> String,
{
    let mut writer = Writer::new_with_indent(Vec::new(), ' ', 2);
    // Writing into a Vec<u8> cannot fail; errors are impossible by construction.
    let _ = write_mpd(
        &mut writer,
        duration_secs,
        video,
        audio,
        text,
        &url_for_format,
    );
    String::from_utf8(writer.into_inner()).unwrap_or_default()
}

fn write_mpd(
    w: &mut Writer<Vec<u8>>,
    duration_secs: f64,
    video: &[MediaFormat],
    audio: &[MediaFormat],
    text: &[MpdTextTrack],
    url_for_format: &dyn Fn(&MediaFormat) -> String,
) -> XmlResult {
    w.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))?;
    let duration = mpd_duration(duration_secs);

    let mut video_groups: BTreeMap<VideoGroupKey, Vec<&MediaFormat>> = BTreeMap::new();
    for f in video.iter().filter(|f| f.has_valid_segment_base()) {
        video_groups
            .entry(VideoGroupKey {
                family: f.codec_family,
                mime: f.mime_type.clone(),
                hdr: f.is_hdr,
                premium: f.is_premium_video(),
            })
            .or_default()
            .push(f);
    }
    let valid_audio: Vec<&MediaFormat> = audio
        .iter()
        .filter(|f| f.has_valid_segment_base())
        .collect();
    let mut audio_groups: BTreeMap<AudioGroupKey, Vec<&MediaFormat>> = BTreeMap::new();
    for f in &valid_audio {
        audio_groups
            .entry(AudioGroupKey {
                track: f.audio_track_key(),
                mime: f.mime_type.clone(),
                drc: f.is_drc,
            })
            .or_default()
            .push(*f);
    }
    // Which track is "main": standard English first, else original/default non-DRC,
    // else best available track. Emit main AdaptationSet(s) FIRST in the Period so
    // players that pick the first audio set (or lack an explicit language preference)
    // never land on an alphabetically earlier dub like Arabic or German.
    let main_key = preferred_main_audio_key(valid_audio.iter().copied());
    let is_main_group = |key: &AudioGroupKey| -> bool {
        main_key
            .as_ref()
            .is_some_and(|(track, drc)| key.track == *track && key.drc == *drc)
    };
    let mut ordered_audio_groups: Vec<(AudioGroupKey, Vec<&MediaFormat>)> =
        audio_groups.into_iter().collect();
    ordered_audio_groups.sort_by(|(ka, ra), (kb, rb)| {
        let a_main = is_main_group(ka);
        let b_main = is_main_group(kb);
        let a_rank = ra.iter().map(|f| audio_default_rank(f)).max();
        let b_rank = rb.iter().map(|f| audio_default_rank(f)).max();
        b_main
            .cmp(&a_main)
            .then_with(|| ka.drc.cmp(&kb.drc))
            .then_with(|| b_rank.cmp(&a_rank))
            .then_with(|| ka.cmp(kb))
    });

    w.create_element("MPD")
        .with_attribute(("xmlns", "urn:mpeg:dash:schema:mpd:2011"))
        .with_attribute(("profiles", "urn:mpeg:dash:profile:isoff-on-demand:2011"))
        .with_attribute(("type", "static"))
        .with_attribute(("minBufferTime", "PT1.500S"))
        .with_attribute(("mediaPresentationDuration", duration.as_str()))
        .write_inner_content(|w| {
            w.create_element("Period")
                .with_attribute(("id", "0"))
                .with_attribute(("start", "PT0S"))
                .with_attribute(("duration", duration.as_str()))
                .write_inner_content(|w| {
                    let mut set_id = 0u32;
                    for (key, mut reps) in video_groups {
                        reps.sort_by(|a, b| {
                            b.quality_height()
                                .cmp(&a.quality_height())
                                .then(b.fps.cmp(&a.fps))
                                .then(b.bandwidth().cmp(&a.bandwidth()))
                        });
                        let max_w = reps.iter().filter_map(|f| f.width).max().unwrap_or(0).to_string();
                        let max_h = reps.iter().filter_map(|f| f.height).max().unwrap_or(0).to_string();
                        let max_fps = reps.iter().filter_map(|f| f.fps).max().unwrap_or(30).to_string();
                        let id = set_id.to_string();
                        set_id += 1;
                        w.create_element("AdaptationSet")
                            .with_attribute(("id", id.as_str()))
                            .with_attribute(("contentType", "video"))
                            .with_attribute(("mimeType", key.mime.as_str()))
                            .with_attribute(("subsegmentAlignment", "true"))
                            .with_attribute(("subsegmentStartsWithSAP", "1"))
                            .with_attribute(("maxWidth", max_w.as_str()))
                            .with_attribute(("maxHeight", max_h.as_str()))
                            .with_attribute(("maxFrameRate", max_fps.as_str()))
                            .write_inner_content(|w| {
                                if let Some(tc) = reps.iter().find_map(|f| f.transfer_characteristics) {
                                    let tc = tc.to_string();
                                    w.create_element("SupplementalProperty")
                                        .with_attribute(("schemeIdUri", "urn:mpeg:mpegB:cicp:TransferCharacteristics"))
                                        .with_attribute(("value", tc.as_str()))
                                        .write_empty()?;
                                }
                                if key.premium {
                                    write_text_element(w, "Label", "Premium")?;
                                }
                                for f in reps {
                                    let rep_id = f.representation_id();
                                    let bw = f.bandwidth().to_string();
                                    let width = f.width.unwrap_or(0).to_string();
                                    let height = f.height.unwrap_or(0).to_string();
                                    let fps = f.fps.unwrap_or(30).to_string();
                                    let url = url_for_format(f);
                                    w.create_element("Representation")
                                        .with_attribute(("id", rep_id.as_str()))
                                        .with_attribute(("bandwidth", bw.as_str()))
                                        .with_attribute(("codecs", f.codecs.as_str()))
                                        .with_attribute(("width", width.as_str()))
                                        .with_attribute(("height", height.as_str()))
                                        .with_attribute(("frameRate", fps.as_str()))
                                        .write_inner_content(|w| {
                                            write_text_element(w, "BaseURL", &url)?;
                                            write_segment_base(w, f)
                                        })?;
                                }
                                Ok(())
                            })?;
                    }

                    for (key, mut reps) in ordered_audio_groups {
                        reps.sort_by_key(|f| std::cmp::Reverse(f.bandwidth()));
                        let Some(first) = reps.first().copied() else { continue };
                        let lang = first.language();
                        let role = if is_main_group(&key) { "main" } else { "alternate" };
                        let label = format_audio_label(first, key.drc);
                        let id = set_id.to_string();
                        set_id += 1;
                        w.create_element("AdaptationSet")
                            .with_attribute(("id", id.as_str()))
                            .with_attribute(("contentType", "audio"))
                            .with_attribute(("mimeType", key.mime.as_str()))
                            .with_attribute(("lang", lang.as_str()))
                            .with_attribute(("subsegmentAlignment", "true"))
                            .with_attribute(("subsegmentStartsWithSAP", "1"))
                            .write_inner_content(|w| {
                                w.create_element("Role")
                                    .with_attribute(("schemeIdUri", "urn:mpeg:dash:role:2011"))
                                    .with_attribute(("value", role))
                                    .write_empty()?;
                                write_text_element(w, "Label", &label)?;
                                for f in reps {
                                    let rep_id = f.representation_id();
                                    let bw = f.bandwidth().to_string();
                                    let rate = f.audio_sample_rate.unwrap_or(48_000).to_string();
                                    let channels = f.audio_channels.unwrap_or(2).to_string();
                                    let url = url_for_format(f);
                                    w.create_element("Representation")
                                        .with_attribute(("id", rep_id.as_str()))
                                        .with_attribute(("bandwidth", bw.as_str()))
                                        .with_attribute(("codecs", f.codecs.as_str()))
                                        .with_attribute(("audioSamplingRate", rate.as_str()))
                                        .write_inner_content(|w| {
                                            w.create_element("AudioChannelConfiguration")
                                                .with_attribute((
                                                    "schemeIdUri",
                                                    "urn:mpeg:dash:23003:3:audio_channel_configuration:2011",
                                                ))
                                                .with_attribute(("value", channels.as_str()))
                                                .write_empty()?;
                                            write_text_element(w, "BaseURL", &url)?;
                                            write_segment_base(w, f)
                                        })?;
                                }
                                Ok(())
                            })?;
                    }

                    for (idx, track) in text.iter().enumerate() {
                        let id = set_id.to_string();
                        set_id += 1;
                        let rep_id = format!("text-{idx}-{}", sanitize_id(&track.lang));
                        let role = if track.is_auto { "caption" } else { "subtitle" };
                        w.create_element("AdaptationSet")
                            .with_attribute(("id", id.as_str()))
                            .with_attribute(("contentType", "text"))
                            .with_attribute(("mimeType", "text/vtt"))
                            .with_attribute(("lang", track.lang.as_str()))
                            .write_inner_content(|w| {
                                w.create_element("Role")
                                    .with_attribute(("schemeIdUri", "urn:mpeg:dash:role:2011"))
                                    .with_attribute(("value", role))
                                    .write_empty()?;
                                write_text_element(w, "Label", &track.label)?;
                                w.create_element("Representation")
                                    .with_attribute(("id", rep_id.as_str()))
                                    .with_attribute(("bandwidth", "256"))
                                    .write_inner_content(|w| write_text_element(w, "BaseURL", &track.url))?;
                                Ok(())
                            })?;
                    }
                    Ok(())
                })?;
            Ok(())
        })?;
    Ok(())
}

fn sanitize_id(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Clean YouTube WebVTT for native text renderers: strips inline karaoke
/// timestamps and `<c>` class spans, drops ~10 ms transition cues and the
/// ASR "rolling" repetition of the previous line, and drops ASR-only
/// `align:start position:0%` positioning.
pub fn normalize_youtube_vtt(raw_vtt: &str) -> String {
    let text = raw_vtt.replace("\r\n", "\n").replace('\r', "\n");
    let text = text.trim_start_matches('\u{feff}');
    let mut blocks = text.split("\n\n").filter(|b| !b.trim().is_empty());
    let mut out = String::new();
    match blocks.next() {
        Some(header) if header.trim_start().starts_with("WEBVTT") => {
            out.push_str(header.trim_end());
        }
        Some(first) => {
            out.push_str("WEBVTT");
            // Not a header: treat it as a cue block below.
            let mut rest = vec![first];
            rest.extend(blocks);
            return finish_vtt(out, rest.into_iter());
        }
        None => return "WEBVTT\n".to_string(),
    }
    finish_vtt(out, blocks)
}

fn finish_vtt<'a>(mut out: String, blocks: impl Iterator<Item = &'a str>) -> String {
    let mut previous_lines: Vec<String> = Vec::new();
    for block in blocks {
        let lines: Vec<&str> = block.lines().collect();
        let Some(timing_idx) = lines.iter().position(|l| l.contains("-->")) else {
            // NOTE / STYLE / REGION blocks are kept verbatim.
            out.push_str("\n\n");
            out.push_str(block.trim_end());
            continue;
        };
        let timing = lines[timing_idx];
        if let Some(ms) = cue_duration_ms(timing) {
            if ms < 50 {
                continue;
            }
        }
        let timing = clean_cue_settings(timing);
        let payload: Vec<String> = lines[timing_idx + 1..]
            .iter()
            .map(|l| strip_inline_tags(l))
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .collect();
        // Rolling captions repeat the previous cue's last line(s) first.
        let mut fresh: Vec<String> = payload.clone();
        while let Some(first) = fresh.first() {
            if previous_lines.iter().any(|p| p == first) {
                fresh.remove(0);
            } else {
                break;
            }
        }
        if fresh.is_empty() {
            continue;
        }
        previous_lines = payload;
        out.push_str("\n\n");
        for id_line in &lines[..timing_idx] {
            if !id_line.trim().is_empty() {
                out.push_str(id_line.trim());
                out.push('\n');
            }
        }
        out.push_str(&timing);
        for line in fresh {
            out.push('\n');
            out.push_str(&line);
        }
    }
    out.push('\n');
    out
}

fn parse_vtt_ts(raw: &str) -> Option<u64> {
    let raw = raw.trim();
    let (hms, ms) = raw.split_once('.')?;
    let ms: u64 = ms.get(..3)?.parse().ok()?;
    let parts: Vec<u64> = hms
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<Vec<_>>>()?;
    let secs = match parts.as_slice() {
        [h, m, s] => h * 3600 + m * 60 + s,
        [m, s] => m * 60 + s,
        _ => return None,
    };
    Some(secs * 1000 + ms)
}

fn cue_duration_ms(timing: &str) -> Option<u64> {
    let (start, rest) = timing.split_once("-->")?;
    let end = rest.split_whitespace().next()?;
    Some(parse_vtt_ts(end)?.saturating_sub(parse_vtt_ts(start)?))
}

fn clean_cue_settings(timing: &str) -> String {
    let Some((start, rest)) = timing.split_once("-->") else {
        return timing.to_string();
    };
    let mut parts = rest.split_whitespace();
    let end = parts.next().unwrap_or_default();
    let settings: Vec<&str> = parts.collect();
    let asr_positioning = settings.contains(&"align:start") && settings.contains(&"position:0%");
    let kept: Vec<&str> = settings
        .into_iter()
        .filter(|s| !(asr_positioning && (*s == "align:start" || *s == "position:0%")))
        .collect();
    let mut line = format!("{} --> {}", start.trim(), end);
    if !kept.is_empty() {
        line.push(' ');
        line.push_str(&kept.join(" "));
    }
    line
}

/// Remove `<00:00:01.234>` timestamps and `<c>`/`<c.class>`/`</c>` spans.
fn strip_inline_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        let after = &rest[open..];
        let Some(close) = after.find('>') else {
            out.push_str(after);
            rest = "";
            break;
        };
        let tag = &after[1..close];
        let is_timestamp = tag.chars().next().is_some_and(|c| c.is_ascii_digit())
            && tag
                .chars()
                .all(|c| c.is_ascii_digit() || c == ':' || c == '.');
        let is_class_span = tag == "c" || tag == "/c" || tag.starts_with("c.");
        if !(is_timestamp || is_class_span) {
            out.push_str(&after[..=close]);
        }
        rest = &after[close + 1..];
    }
    out.push_str(rest);
    out
}

/// Byte range requested from a [`StreamSource`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RangeRequest {
    pub start: u64,
    /// Inclusive end; `None` = to the end of the stream.
    pub end_inclusive: Option<u64>,
}

/// How an upstream media response status should be handled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaStatus {
    /// 200 / 206: relay the body.
    Ok,
    /// 403 / 404 / 410: the signed URL expired or is bound elsewhere; re-mint.
    Expired,
    /// 416: requested range is past the end.
    RangeNotSatisfiable,
    /// 429 / 503: back off.
    RateLimited,
    /// Anything else.
    Failed,
}

/// Classify a googlevideo response status.
pub fn classify_media_status(status: u16) -> MediaStatus {
    match status {
        200 | 206 => MediaStatus::Ok,
        403 | 404 | 410 => MediaStatus::Expired,
        416 => MediaStatus::RangeNotSatisfiable,
        429 | 503 => MediaStatus::RateLimited,
        _ => MediaStatus::Failed,
    }
}

/// Abstraction over how media bytes are fetched (direct byte ranges today,
/// SABR/UMP later). Implementations return the raw upstream response; callers
/// inspect it with [`classify_media_status`].
pub trait StreamSource: Send + Sync {
    fn name(&self) -> &'static str;

    fn fetch_range<'a>(
        &'a self,
        http: &'a reqwest::Client,
        format: &'a MediaFormat,
        profile: &'a ClientProfile,
        range: RangeRequest,
    ) -> BoxFuture<'a, Result<reqwest::Response, YouTubeError>>;
}

/// Plain HTTP range reads against the deciphered googlevideo URL.
///
/// By default the range is sent as googlevideo's `range=` query parameter
/// (which avoids per-request throttling; upstream answers `200` with exactly
/// the slice); with `use_range_header` a standard `Range` header is sent and
/// upstream answers `206`.
#[derive(Clone, Copy, Debug, Default)]
pub struct DirectRangeStreamSource {
    pub use_range_header: bool,
}

impl DirectRangeStreamSource {
    /// Build the request URL for a range (validated googlevideo URL).
    pub fn range_url(
        &self,
        format: &MediaFormat,
        range: RangeRequest,
    ) -> Result<Url, YouTubeError> {
        let mut url = validate_googlevideo_url(&format.url)?;
        if !self.use_range_header {
            let value = match range.end_inclusive {
                Some(end) => format!("{}-{}", range.start, end),
                None => match format.effective_content_length() {
                    Some(len) if len > 0 => format!("{}-{}", range.start, len - 1),
                    _ => format!("{}-", range.start),
                },
            };
            url = crate::util::with_query_param(&url, "range", &value);
        }
        Ok(url)
    }
}

impl StreamSource for DirectRangeStreamSource {
    fn name(&self) -> &'static str {
        "direct-range"
    }

    fn fetch_range<'a>(
        &'a self,
        http: &'a reqwest::Client,
        format: &'a MediaFormat,
        profile: &'a ClientProfile,
        range: RangeRequest,
    ) -> BoxFuture<'a, Result<reqwest::Response, YouTubeError>> {
        Box::pin(async move {
            if let Some(end) = range.end_inclusive {
                if end < range.start {
                    return Err(YouTubeError::InvalidInput(
                        "range end precedes start".into(),
                    ));
                }
            }
            let url = self.range_url(format, range)?;
            let mut req = http
                .get(url)
                .header("Accept", "*/*")
                .header("Accept-Encoding", "identity");
            for (k, v) in profile.media_headers() {
                req = req.header(k, v);
            }
            if self.use_range_header {
                let value = match range.end_inclusive {
                    Some(end) => format!("bytes={}-{}", range.start, end),
                    None => format!("bytes={}-", range.start),
                };
                req = req.header("Range", value);
            }
            Ok(req.send().await?)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fmt(itag: u32, kind: FormatKind, mime: &str, codecs: &str) -> MediaFormat {
        MediaFormat {
            itag,
            url: format!("https://rr1---sn-abc.googlevideo.com/videoplayback?itag={itag}&clen=100000&expire=1900000000"),
            mime_type: mime.into(),
            codecs: codecs.into(),
            codec_family: CodecFamily::from_codecs(codecs),
            kind,
            bitrate: 1000 + u64::from(itag),
            average_bitrate: None,
            width: None,
            height: None,
            fps: None,
            quality_label: None,
            content_length: None,
            approx_duration_ms: Some(60_000),
            init_range: ByteRange::new(0, 740),
            index_range: ByteRange::new(741, 1200),
            audio_sample_rate: None,
            audio_channels: None,
            audio_track: None,
            xtags: None,
            is_drc: false,
            is_hdr: false,
            transfer_characteristics: None,
            is_premium: false,
            loudness_db: None,
            last_modified: None,
            is_otf: false,
            target_duration_sec: None,
        }
    }

    fn video(itag: u32, h: u32, codecs: &str, mime: &str) -> MediaFormat {
        let mut f = fmt(itag, FormatKind::VideoOnly, mime, codecs);
        f.width = Some(h * 16 / 9);
        f.height = Some(h);
        f.fps = Some(30);
        f
    }

    fn audio(
        itag: u32,
        codecs: &str,
        mime: &str,
        track: Option<(&str, &str, bool)>,
        xtags: Option<&str>,
    ) -> MediaFormat {
        let mut f = fmt(itag, FormatKind::AudioOnly, mime, codecs);
        f.audio_sample_rate = Some(48_000);
        f.audio_channels = Some(2);
        f.audio_track = track.map(|(id, name, original)| AudioTrackInfo {
            id: id.into(),
            display_name: name.into(),
            lang: id.split('.').next().unwrap_or("und").into(),
            is_default: original,
            is_original: original,
            track_type: original.then(|| "ORIGINAL".to_string()),
        });
        f.xtags = xtags.map(String::from);
        f
    }

    #[test]
    fn segment_base_validation_uses_clen() {
        let mut f = video(137, 1080, "avc1.640028", "video/mp4");
        assert!(f.has_valid_segment_base());
        assert_eq!(f.effective_content_length(), Some(100_000));
        f.index_range = ByteRange::new(741, 200_000);
        assert!(!f.has_valid_segment_base(), "index range beyond clen");
        f.index_range = None;
        assert!(!f.has_valid_segment_base());
    }

    #[test]
    fn xtags_protobuf_decoding() {
        // message { 1: {1:"lang",2:"en-US"}, 1: {1:"acont",2:"original"}, 1: {1:"drc",2:"1"} }
        fn kv(k: &str, v: &str) -> Vec<u8> {
            let mut inner = vec![0x0a, k.len() as u8];
            inner.extend_from_slice(k.as_bytes());
            inner.push(0x12);
            inner.push(v.len() as u8);
            inner.extend_from_slice(v.as_bytes());
            let mut outer = vec![0x0a, inner.len() as u8];
            outer.extend(inner);
            outer
        }
        let mut bytes = kv("lang", "en-US");
        bytes.extend(kv("acont", "original"));
        bytes.extend(kv("drc", "1"));
        let encoded = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&bytes);
        let pairs = decode_xtags(&encoded);
        assert!(pairs.contains(&("lang".into(), "en-US".into())));
        assert!(pairs.contains(&("acont".into(), "original".into())));
        assert!(xtags_is_drc(Some(&encoded)));
        assert!(xtags_is_drc(Some("lang=en:drc=1")));
        assert!(!xtags_is_drc(Some("lang=en")));
        let mut f = audio(251, "opus", "audio/webm", None, Some(&encoded));
        f.is_drc = false;
        assert!(f.is_original_audio());
        assert_eq!(f.language(), "en-US");
    }

    #[test]
    fn selection_excludes_non_mse_codecs() {
        let iamf = audio(773, "iamf.001.001.Opus", "audio/mp4", None, None);
        assert_eq!(iamf.codec_family, CodecFamily::Other);
        let formats = vec![
            video(137, 1080, "avc1.640028", "video/mp4"),
            iamf,
            audio(251, "opus", "audio/webm", None, None),
        ];
        let sel = select_formats(&formats, 0);
        assert_eq!(
            sel.audio.iter().map(|f| f.itag).collect::<Vec<_>>(),
            vec![251]
        );
        assert!(sel.supports_dash());
    }

    #[test]
    fn select_audio_format_prefers_140_then_m4a_then_opus_non_drc_original() {
        // 1. Prefers itag 140 over higher-bitrate m4a (141) and opus (251).
        let mut f140 = audio(140, "mp4a.40.2", "audio/mp4", None, None);
        f140.bitrate = 128_000;
        f140.init_range = None; // Plain audio does not require DASH SegmentBase.
        f140.index_range = None;
        let mut f141 = audio(141, "mp4a.40.2", "audio/mp4", None, None);
        f141.bitrate = 256_000;
        let mut f251 = audio(251, "opus", "audio/webm", None, None);
        f251.bitrate = 160_000;
        let mut f139 = audio(139, "mp4a.40.5", "audio/mp4", None, None);
        f139.bitrate = 48_000;

        let picked = select_audio_format(&[f251.clone(), f141.clone(), f140.clone()]).unwrap();
        assert_eq!(picked.itag, 140);

        // 2. Without 140, prefers other AAC m4a (highest bitrate) over opus.
        let picked = select_audio_format(&[f251.clone(), f139.clone(), f141.clone()]).unwrap();
        assert_eq!(picked.itag, 141);
        let picked = select_audio_format(&[f251.clone(), f139.clone()]).unwrap();
        assert_eq!(picked.itag, 139);

        // 3. Without m4a, falls back to opus (highest bitrate).
        let mut f249 = audio(249, "opus", "audio/webm", None, None);
        f249.bitrate = 50_000;
        let picked = select_audio_format(&[f249, f251.clone()]).unwrap();
        assert_eq!(picked.itag, 251);

        // 4. Never picks DRC when a normal format exists (even if only opus is normal).
        let mut f140_drc = f140.clone();
        f140_drc.is_drc = true;
        let picked = select_audio_format(&[f140_drc.clone(), f251.clone()]).unwrap();
        assert_eq!(picked.itag, 251);
        assert!(!picked.is_drc);

        // Falls back to DRC only when nothing non-DRC exists.
        let picked = select_audio_format(std::slice::from_ref(&f140_drc)).unwrap();
        assert_eq!(picked.itag, 140);
        assert!(picked.is_drc);

        // 5. Prefers original-language track over English auto-dub (even if dub is default).
        let mut en_dub = audio(
            140,
            "mp4a.40.2",
            "audio/mp4",
            Some(("en.3", "English (auto-dubbed)", false)),
            Some("lang=en:acont=dubbed-auto"),
        );
        en_dub.audio_track.as_mut().unwrap().is_default = true;
        en_dub.audio_track.as_mut().unwrap().track_type = Some("DUBBED_AUTO".into());
        let es_orig = audio(
            140,
            "mp4a.40.2",
            "audio/mp4",
            Some(("es.4", "Spanish (original)", true)),
            Some("lang=es:acont=original"),
        );
        let picked = select_audio_format(&[en_dub, es_orig]).unwrap();
        assert_eq!(picked.language(), "es");
        assert!(picked.is_original_audio());

        // 6. Ignores video-only, progressive, OTF, IAMF, and unknown-length streams.
        let mut zero_len = f140.clone();
        zero_len.url = "https://rr1---sn-abc.googlevideo.com/videoplayback?itag=140".into();
        zero_len.content_length = None;
        let mut otf = f140.clone();
        otf.is_otf = true;
        let iamf = audio(773, "iamf.001.001.Opus", "audio/mp4", None, None);
        let vid = video(137, 1080, "avc1.640028", "video/mp4");
        assert!(select_audio_format(&[zero_len, otf, iamf, vid]).is_none());
    }

    #[test]
    fn selection_filters_dedupes_and_caps() {
        let mut otf = video(400, 1440, "av01.0.12M.08", "video/mp4");
        otf.is_otf = true;
        let mut no_ranges = video(399, 1080, "av01.0.08M.08", "video/mp4");
        no_ranges.init_range = None;
        let formats = vec![
            video(137, 1080, "avc1.640028", "video/mp4"),
            video(248, 1080, "vp9", "video/webm"),
            video(136, 720, "avc1.4d401f", "video/mp4"),
            video(313, 2160, "vp9", "video/webm"),
            otf,
            no_ranges,
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("en.4", "English original", true)),
                Some("lang=en:acont=original"),
            ),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("en.4", "English original", true)),
                Some("lang=en:acont=original"),
            ),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("es.3", "Spanish", false)),
                Some("lang=es:acont=dubbed"),
            ),
            audio(
                251,
                "opus",
                "audio/webm",
                Some(("en.4", "English original", true)),
                Some("lang=en:acont=original:drc=1"),
            ),
            fmt(
                18,
                FormatKind::Progressive,
                "video/mp4",
                "avc1.42001E, mp4a.40.2",
            ),
        ];
        let sel = select_formats(&formats, 1080);
        assert!(sel.capped_by_max_height);
        let heights: Vec<u32> = sel.video.iter().filter_map(|f| f.height).collect();
        assert_eq!(heights, vec![1080, 1080, 720]);
        assert_eq!(sel.audio.len(), 3, "duplicate (itag, xtags) removed");
        assert!(
            sel.audio[0].is_original_audio() && !sel.audio[0].is_drc,
            "original non-DRC first"
        );
        assert!(sel.audio.iter().any(|a| a.is_drc));
        assert_eq!(sel.progressive.as_ref().map(|f| f.itag), Some(18));
        let m4a = sel.audio_only_m4a.as_ref().unwrap();
        assert_eq!(m4a.itag, 140);
        assert!(m4a.is_original_audio());

        let uncapped = select_formats(&formats, 0);
        assert_eq!(uncapped.video[0].height, Some(2160));
        assert!(!uncapped.capped_by_max_height);

        let tiny = select_formats(&formats, 144);
        assert!(tiny.video.iter().all(|f| f.height == Some(720)));

        let tracks = sel.audio_tracks();
        assert!(tracks.iter().any(|t| t.is_original && !t.is_drc));
        assert!(tracks.iter().any(|t| t.is_drc && t.id.ends_with(".drc")));
        assert!(tracks.iter().any(|t| t.lang == "es"));
        let q = sel.qualities();
        assert_eq!(q[0].height, 1080);
        assert!(q.iter().any(|o| o.codec == "vp9"));
    }

    #[test]
    fn dash_mpd_structure_and_escaping() {
        let formats = vec![
            video(137, 1080, "avc1.640028", "video/mp4"),
            video(248, 1080, "vp9", "video/webm"),
            video(399, 1080, "av01.0.08M.08", "video/mp4"),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("en.4", "English original", true)),
                Some("lang=en:acont=original"),
            ),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("es.3", "Spanish", false)),
                Some("lang=es:acont=dubbed"),
            ),
        ];
        let sel = select_formats(&formats, 0);
        let text = vec![MpdTextTrack {
            lang: "en".into(),
            label: "English <auto> & more".into(),
            url: "/api/hub/tube/cc/x?lang=en&fmt=vtt".into(),
            is_auto: true,
        }];
        let mpd = synthesize_dash_mpd(212.5, &sel.video, &sel.audio, &text, |f| {
            format!("/api/hub/tube/s/sealed-{}?a=1&b=2", f.representation_id())
        });
        assert!(mpd.starts_with("<?xml"));
        assert!(mpd.contains(r#"mediaPresentationDuration="PT212.500S""#));
        assert_eq!(
            mpd.matches(r#"contentType="video""#).count(),
            3,
            "avc1 / vp9 / av01 sets"
        );
        assert_eq!(mpd.matches(r#"contentType="audio""#).count(), 2);
        assert!(mpd.contains(r#"value="main""#));
        assert!(mpd.contains(r#"value="alternate""#));
        assert!(mpd.contains(r#"contentType="text""#));
        assert!(
            mpd.contains("?a=1&amp;b=2</BaseURL>"),
            "BaseURL must be XML-escaped"
        );
        assert!(!mpd.contains("?a=1&b=2"));
        assert!(mpd.contains("English &lt;auto&gt; &amp; more"));
        assert!(mpd.contains(r#"<SegmentBase indexRange="741-1200" indexRangeExact="true">"#));
        assert!(mpd.contains(r#"<Initialization range="0-740"/>"#));
        // Well-formed: parse it back.
        let mut reader = quick_xml::Reader::from_str(&mpd);
        loop {
            match reader.read_event() {
                Ok(quick_xml::events::Event::Eof) => break,
                Ok(_) => {}
                Err(e) => panic!("malformed MPD: {e}"),
            }
        }
    }

    #[test]
    fn vtt_normalization_strips_tags_and_rolling_duplicates() {
        let raw = "WEBVTT\nKind: captions\nLanguage: en\n\n00:00:00.000 --> 00:00:02.000 align:start position:0%\n \nhello<00:00:00.320><c> world</c>\n\n00:00:02.000 --> 00:00:02.010 align:start position:0%\nhello world\n \n\n00:00:02.010 --> 00:00:04.000 align:start position:0%\nhello world\nthis is<00:00:02.500><c.colorE5E5E5> next</c>\n\n00:00:04.000 --> 00:00:05.000 line:90%\n<i>keep italics</i>\n";
        let out = normalize_youtube_vtt(raw);
        assert!(out.starts_with("WEBVTT\nKind: captions\nLanguage: en"));
        assert!(!out.contains("<c"));
        assert!(!out.contains("<00:"));
        assert!(
            !out.contains("00:00:02.000 --> 00:00:02.010"),
            "10ms transition cue dropped"
        );
        assert!(out.contains("00:00:00.000 --> 00:00:02.000\nhello world"));
        assert!(out.contains("00:00:02.010 --> 00:00:04.000\nthis is next"));
        assert_eq!(
            out.matches("hello world").count(),
            1,
            "rolling duplicate removed"
        );
        assert!(out.contains("00:00:04.000 --> 00:00:05.000 line:90%\n<i>keep italics</i>"));
        assert!(!out.contains("position:0%"));
    }

    #[test]
    fn direct_range_url_and_status_classification() {
        let f = video(137, 1080, "avc1.640028", "video/mp4");
        let src = DirectRangeStreamSource::default();
        let url = src
            .range_url(
                &f,
                RangeRequest {
                    start: 0,
                    end_inclusive: Some(1023),
                },
            )
            .unwrap();
        assert!(url.as_str().ends_with("&range=0-1023"));
        let open = src
            .range_url(
                &f,
                RangeRequest {
                    start: 50,
                    end_inclusive: None,
                },
            )
            .unwrap();
        assert!(open.as_str().ends_with("&range=50-99999"));
        let mut bad = f.clone();
        bad.url = "https://evil.example.com/videoplayback".into();
        assert!(src
            .range_url(
                &bad,
                RangeRequest {
                    start: 0,
                    end_inclusive: None
                }
            )
            .is_err());
        assert_eq!(classify_media_status(206), MediaStatus::Ok);
        assert_eq!(classify_media_status(403), MediaStatus::Expired);
        assert_eq!(classify_media_status(429), MediaStatus::RateLimited);
        assert_eq!(classify_media_status(416), MediaStatus::RangeNotSatisfiable);
        assert_eq!(f.url_expiry(), Some(1_900_000_000));
        assert_eq!(f.xtags_hash(), "0");
    }

    #[test]
    fn english_is_default_and_first_in_mpd_even_with_earlier_alphabetical_dubs() {
        let mut en_desc = audio(
            140,
            "mp4a.40.2",
            "audio/mp4",
            Some(("en-US.2", "English (United States) descriptive", false)),
            Some("lang=en-US:acont=descriptive"),
        );
        en_desc.audio_track.as_mut().unwrap().track_type = Some("DESCRIPTIVE".into());

        let mut en_drc = audio(
            251,
            "opus",
            "audio/webm",
            Some(("en-US.4", "English (United States) original", true)),
            Some("lang=en-US:acont=original:drc=1"),
        );
        en_drc.is_drc = true;
        en_drc.bitrate = 160_000; // higher bitrate than plain en-US

        let formats = vec![
            video(137, 1080, "avc1.640028", "video/mp4"),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("ar.3", "Arabic", false)),
                Some("lang=ar:acont=dubbed"),
            ),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("de.3", "German", false)),
                Some("lang=de:acont=dubbed"),
            ),
            en_desc,
            en_drc,
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("en-US.4", "English (United States) original", true)),
                Some("lang=en-US:acont=original"),
            ),
            audio(
                251,
                "opus",
                "audio/webm",
                Some(("en-US.4", "English (United States) original", true)),
                Some("lang=en-US:acont=original"),
            ),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("es.3", "Spanish", false)),
                Some("lang=es:acont=dubbed"),
            ),
        ];

        let sel = select_formats(&formats, 0);
        assert_eq!(sel.audio[0].language(), "en-US");
        assert!(!sel.audio[0].is_drc);
        assert!(!sel.audio[0].is_descriptive_audio());
        assert_eq!(sel.audio_only_m4a.as_ref().unwrap().language(), "en-US");
        assert!(!sel.audio_only_m4a.as_ref().unwrap().is_drc);

        let tracks = sel.audio_tracks();
        assert_eq!(tracks[0].id, "en-US.4");
        assert_eq!(tracks[0].lang, "en-US");
        assert!(!tracks[0].is_drc);
        // Every other track remains selectable.
        for lang in ["ar", "de", "es"] {
            assert!(
                tracks.iter().any(|t| t.lang == lang),
                "missing {lang}: {tracks:?}"
            );
        }
        assert!(tracks.iter().any(|t| t.id == "en-US.4.drc" && t.is_drc));
        assert!(tracks.iter().any(|t| t.id == "en-US.2"));

        let mpd = synthesize_dash_mpd(120.0, &sel.video, &sel.audio, &[], |f| {
            format!("/s/{}", f.representation_id())
        });
        // The first audio AdaptationSet in the MPD must be English main, not Arabic.
        let first_audio_pos = mpd
            .find(r#"contentType="audio""#)
            .expect("audio AdaptationSet present");
        let after_first = &mpd[first_audio_pos..];
        let first_end = after_first
            .find("</AdaptationSet>")
            .expect("closing AdaptationSet");
        let first_block = &after_first[..first_end];
        assert!(
            first_block.contains(r#"lang="en-US""#),
            "first audio set must be English:\n{first_block}"
        );
        assert!(
            first_block.contains(r#"value="main""#),
            "first audio set must have Role=main:\n{first_block}"
        );
        assert!(
            !first_block.contains("stable volume"),
            "first audio set must not be DRC:\n{first_block}"
        );
        // Arabic and German remain present as alternates after English.
        let ar_pos = mpd.find(r#"lang="ar""#).expect("Arabic present");
        assert!(
            first_audio_pos < ar_pos,
            "English must precede Arabic in MPD"
        );
    }

    #[test]
    fn english_dub_is_default_over_non_english_original_and_falls_back_when_no_english() {
        // Case 1: Spanish original + English dub + Arabic dub -> English dub defaults, Spanish stays selectable.
        let formats = vec![
            video(137, 1080, "avc1.640028", "video/mp4"),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("ar.3", "Arabic", false)),
                Some("lang=ar:acont=dubbed"),
            ),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("es.4", "Spanish original", true)),
                Some("lang=es:acont=original"),
            ),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("en.3", "English", false)),
                Some("lang=en:acont=dubbed"),
            ),
        ];
        let sel = select_formats(&formats, 0);
        assert_eq!(sel.audio[0].language(), "en");
        assert_eq!(sel.audio_only_m4a.as_ref().unwrap().language(), "en");
        let tracks = sel.audio_tracks();
        assert_eq!(tracks[0].lang, "en");
        assert!(tracks.iter().any(|t| t.lang == "es" && t.is_original));
        assert!(tracks.iter().any(|t| t.lang == "ar"));

        let mpd = synthesize_dash_mpd(90.0, &sel.video, &sel.audio, &[], |f| {
            format!("/s/{}", f.representation_id())
        });
        let first_audio = &mpd[mpd.find(r#"contentType="audio""#).unwrap()..];
        let first_block = &first_audio[..first_audio.find("</AdaptationSet>").unwrap()];
        assert!(first_block.contains(r#"lang="en""#), "{first_block}");
        assert!(first_block.contains(r#"value="main""#), "{first_block}");

        // Case 2: No English track (Japanese original + Arabic dub) -> Japanese original wins, not Arabic.
        let no_en = vec![
            video(137, 1080, "avc1.640028", "video/mp4"),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("ar.3", "Arabic", false)),
                Some("lang=ar:acont=dubbed"),
            ),
            audio(
                140,
                "mp4a.40.2",
                "audio/mp4",
                Some(("ja.4", "Japanese original", true)),
                Some("lang=ja:acont=original"),
            ),
        ];
        let sel_no_en = select_formats(&no_en, 0);
        assert_eq!(sel_no_en.audio[0].language(), "ja");
        assert_eq!(sel_no_en.audio_only_m4a.as_ref().unwrap().language(), "ja");
        let mpd_no_en = synthesize_dash_mpd(90.0, &sel_no_en.video, &sel_no_en.audio, &[], |f| {
            format!("/s/{}", f.representation_id())
        });
        let first_audio = &mpd_no_en[mpd_no_en.find(r#"contentType="audio""#).unwrap()..];
        let first_block = &first_audio[..first_audio.find("</AdaptationSet>").unwrap()];
        assert!(first_block.contains(r#"lang="ja""#), "{first_block}");
        assert!(first_block.contains(r#"value="main""#), "{first_block}");
    }

    #[test]
    fn premium_video_formats_rank_above_standard_stay_distinct_and_label_mpd_sets() {
        // 1080p30: VP9 standard (248) vs VP9 Premium (356), plus AV1 standard (399) and H.264 (137).
        let mut f137 = video(137, 1080, "avc1.640028", "video/mp4");
        f137.bitrate = 2_500_000;
        let mut f248 = video(248, 1080, "vp9", "video/webm");
        f248.bitrate = 1_500_000;
        let mut f399 = video(399, 1080, "av01.0.08M.08", "video/mp4");
        f399.bitrate = 1_000_000;
        let mut f356 = video(356, 1080, "vp9", "video/webm");
        f356.bitrate = 4_500_000;
        f356.quality_label = Some("1080p Premium".into());
        // Leave `is_premium = false` to verify fallback recognition by itag/quality_label.
        assert!(f356.is_premium_video());
        assert!(!f248.is_premium_video());

        // 1080p60: AV1 Premium (721) has lower numeric bitrate than H.264 (299) / VP9 (303),
        // yet must rank ahead of standard 1080p60 and remain distinct from standard AV1 (399).
        let mut f299 = video(299, 1080, "avc1.64002a", "video/mp4");
        f299.fps = Some(60);
        f299.bitrate = 3_690_000;
        let mut f303 = video(303, 1080, "vp9", "video/webm");
        f303.fps = Some(60);
        f303.bitrate = 2_605_000;
        let mut f399_60 = video(399, 1080, "av01.0.09M.08", "video/mp4");
        f399_60.fps = Some(60);
        f399_60.bitrate = 1_374_000;
        let mut f721 = video(721, 1080, "av01.0.09M.08", "video/mp4");
        f721.fps = Some(60);
        f721.bitrate = 1_942_000;
        f721.quality_label = Some("1080p60 Premium".into());
        f721.is_premium = true;

        // Future unknown itag flagged purely via qualityLabel.
        let mut future_prem = video(999, 1080, "vp9", "video/webm");
        future_prem.quality_label = Some("1080p Premium HDR".into());
        future_prem.is_hdr = true;
        assert!(future_prem.is_premium_video());

        let en_audio = audio(
            140,
            "mp4a.40.2",
            "audio/mp4",
            Some(("en.4", "English original", true)),
            Some("lang=en:acont=original"),
        );

        let sel = select_formats(
            &[
                f137,
                f248,
                f399,
                f356,
                f299,
                f303,
                f399_60,
                f721,
                en_audio.clone(),
            ],
            1080,
        );
        assert!(!sel.capped_by_max_height, "1080p cap keeps 1080p Premium");
        let ranked_itags: Vec<u32> = sel.video.iter().map(|f| f.itag).collect();
        assert_eq!(ranked_itags[0], 721, "1080p60 Premium ranks first");
        assert_eq!(
            ranked_itags[4], 356,
            "1080p Premium ranks ahead of 1080p standard"
        );

        let qualities = sel.qualities();
        assert_eq!(qualities[0].label, "1080p60 Premium · AV1");
        assert!(qualities[0].is_premium);
        assert!(
            qualities
                .iter()
                .any(|q| q.label == "1080p60 · AV1" && !q.is_premium),
            "standard AV1 1080p60 stays separate from Premium: {qualities:?}"
        );
        assert!(
            qualities
                .iter()
                .any(|q| q.label == "1080p Premium · VP9" && q.is_premium),
            "1080p Premium VP9 present: {qualities:?}"
        );
        assert!(
            qualities
                .iter()
                .any(|q| q.label == "1080p · VP9" && !q.is_premium),
            "standard VP9 1080p stays separate from Premium: {qualities:?}"
        );

        // MPD emits separate video AdaptationSets with <Label>Premium</Label> and NO <Role>
        // (so Shaka ABR keeps standard + Premium in the same AdaptationSet).
        let mpd = synthesize_dash_mpd(180.0, &sel.video, &sel.audio, &[], |f| {
            format!("/s/{}", f.representation_id())
        });
        assert_eq!(
            mpd.matches("<Label>Premium</Label>").count(),
            2,
            "one Premium AdaptationSet per codec (vp9 + av01):\n{mpd}"
        );
        let video_blocks: Vec<&str> = mpd
            .split("<AdaptationSet ")
            .skip(1)
            .filter(|b| b.contains(r#"contentType="video""#))
            .collect();
        assert_eq!(video_blocks.len(), 5, "3 standard + 2 premium sets");
        for block in &video_blocks {
            assert!(
                !block.contains("<Role "),
                "video sets must not split Shaka ABR roles:\n{block}"
            );
            if block.contains("<Label>Premium</Label>") {
                assert!(
                    block.contains(r#"id="356""#) || block.contains(r#"id="721""#),
                    "only premium reps in Premium set:\n{block}"
                );
                assert!(
                    !block.contains(r#"id="248""#) && !block.contains(r#"id="399""#),
                    "standard reps must not be in Premium set:\n{block}"
                );
            }
        }

        // Height cap below 1080p removes 1080p Premium too.
        let mut f136 = video(136, 720, "avc1.4d401f", "video/mp4");
        f136.bitrate = 1_200_000;
        let capped = select_formats(&[f136, future_prem, en_audio], 720);
        assert!(capped.capped_by_max_height);
        assert!(capped.video.iter().all(|f| !f.is_premium_video()));
    }
}
