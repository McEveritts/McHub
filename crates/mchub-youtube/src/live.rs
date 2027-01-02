//! Broadcasts: what the player response says about them, which formats play, where every segment
//! sits on the media timeline, and the DASH manifest made from that.
//!
//! A live googlevideo URL with `&sq=N` returns segment `N` as a file of its own (fMP4 with its
//! `moov`, or WebM with its header). Its media times count from the start of the broadcast and
//! never change, so they are used as presentation times as they are: two viewers, or one viewer
//! before and after a server restart, always mean the same moment by the same number.
//!
//! Everything here is pure. `mchub-server` does the fetching.

use crate::egress::validate_googlevideo_url;
use crate::error::YouTubeError;
use crate::formats::{
    cap_and_rank_video, dedupe_and_rank_audio, format_audio_label, CodecFamily, FormatKind,
    FormatSelection, MediaFormat, XmlResult,
};
use crate::util::with_query_param;
use chrono::{DateTime, SecondsFormat, Utc};
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesDecl, BytesStart, BytesText, Event};
use quick_xml::{Reader, Writer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::VecDeque;
use std::fmt::Write as _;
use url::Url;

/// Used when the player response does not say how long a segment is.
const DEFAULT_SEGMENT_SECS: f64 = 5.0;
/// Most `<S>` entries in a manifest. Only a broadcast whose segments all differ in length comes
/// near it, and then a shorter rewind window is better than a manifest nobody can poll.
const MAX_RUNS: usize = 1_800;
/// A segment starting this far before the end of the one before it means the encoder started
/// over with a new clock.
const RESTART_MS: u64 = 60_000;
/// Captions that differ for less than this are not worth a flicker.
const MIN_CUE_MS: u64 = 150;

// ---------------------------------------------------------------------------
// Facts
// ---------------------------------------------------------------------------

/// What the player response says about a broadcast.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct LiveFacts {
    /// Still being broadcast. `false`: it ended and its segments are still served.
    pub on_air: bool,
    /// The broadcaster lets viewers rewind.
    pub dvr: bool,
    /// Segments are served while they are still being recorded.
    pub low_latency: bool,
    pub segment_secs: f64,
    /// How far back YouTube serves segments, in seconds.
    pub max_dvr_secs: u64,
    #[serde(default)]
    pub captions: Vec<LiveCaption>,
}

/// A caption track of a broadcast. Its segments are fMP4 files holding one XML document each,
/// see [`caption_segment_to_vtt`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LiveCaption {
    /// Representation id, stable across extractions.
    pub id: String,
    pub lang: String,
    pub label: String,
    pub is_auto: bool,
    pub url: String,
}

/// Facts about the broadcast in a `/player` response. `None` for a plain video and for a
/// broadcast that has not started.
pub fn parse_live_facts(json: &Value, is_live: bool, is_upcoming: bool) -> Option<LiveFacts> {
    let formats = json
        .pointer("/streamingData/adaptiveFormats")
        .and_then(Value::as_array);
    let number = |key: &str| {
        formats
            .into_iter()
            .flatten()
            .filter_map(|f| f.get(key)?.as_f64())
            .find(|v| v.is_finite() && *v > 0.0)
    };
    let segment_secs = number("targetDurationSec");
    if is_upcoming || !(is_live || segment_secs.is_some()) {
        return None;
    }
    let flag = |key: &str| {
        json.get("videoDetails")
            .and_then(|d| d.get(key))
            .and_then(Value::as_bool)
    };
    let mut captions: Vec<LiveCaption> = Vec::new();
    for caption in formats.into_iter().flatten().filter_map(parse_live_caption) {
        if !captions.iter().any(|c| c.id == caption.id) {
            captions.push(caption);
        }
    }
    Some(LiveFacts {
        on_air: is_live,
        // An ended broadcast is a recording: all of it can be watched.
        dvr: !is_live || flag("isLiveDvrEnabled").unwrap_or(true),
        low_latency: flag("isLowLatencyLiveStream").unwrap_or(false),
        segment_secs: segment_secs.unwrap_or(DEFAULT_SEGMENT_SECS),
        max_dvr_secs: number("maxDvrDurationSec").unwrap_or(0.0) as u64,
        captions,
    })
}

fn parse_live_caption(format: &Value) -> Option<LiveCaption> {
    if !is_text_mime(format.get("mimeType")?.as_str()?) {
        return None;
    }
    let url = validate_googlevideo_url(format.get("url")?.as_str()?).ok()?;
    let track = format.get("captionTrack")?;
    let field = |key: &str| track.get(key).and_then(Value::as_str).unwrap_or_default();
    let lang = field("languageCode").trim();
    let is_auto = field("kind") == "asr" || field("vssId").starts_with("a.");
    let mut label = field("displayName").trim().to_string();
    if label.is_empty() {
        label = lang.to_string();
    }
    if is_auto && !label.to_ascii_lowercase().contains("auto") {
        label.push_str(" (auto-generated)");
    }
    let digest = Sha256::digest(format!("{lang}\n{label}\n{is_auto}"));
    Some(LiveCaption {
        id: format!("text-{}", hex::encode(&digest[..4])),
        lang: if lang.is_empty() { "und" } else { lang }.to_string(),
        label,
        is_auto,
        url: url.to_string(),
    })
}

/// Caption segments are listed among the video formats as `text/mp4`.
pub(crate) fn is_text_mime(mime: &str) -> bool {
    mime.trim_start().to_ascii_lowercase().starts_with("text/")
}

/// The formats of a broadcast that a DASH player can play, ranked like
/// [`crate::formats::select_formats`] ranks those of a video. `max_height == 0` = uncapped.
pub fn select_live_formats(formats: &[MediaFormat], max_height: u16) -> FormatSelection {
    let playable = |f: &&MediaFormat| {
        f.target_duration_sec.is_some() && !f.is_otf && f.codec_family != CodecFamily::Other
    };
    let of_kind = |kind: FormatKind| {
        formats
            .iter()
            .filter(playable)
            .filter(move |f| f.kind == kind)
    };
    let (video, capped_by_max_height) = cap_and_rank_video(
        of_kind(FormatKind::VideoOnly).cloned().collect(),
        max_height,
    );
    FormatSelection {
        video,
        audio: dedupe_and_rank_audio(of_kind(FormatKind::AudioOnly)),
        capped_by_max_height,
        ..Default::default()
    }
}

/// Which run of the broadcast a URL belongs to (`VIDEOID.N`). Media times start over when a
/// broadcaster goes live again under the same video id, and then this changes.
pub fn broadcast_id(url: &str) -> Option<String> {
    Url::parse(url)
        .ok()?
        .query_pairs()
        .find(|(k, _)| k == "id")
        .map(|(_, v)| v.into_owned())
        .filter(|id| !id.is_empty())
}

/// URL of one segment of a live format.
pub fn live_segment_url(format_url: &str, seq: u64) -> Result<Url, YouTubeError> {
    let url = validate_googlevideo_url(format_url)?;
    Ok(with_query_param(&url, "sq", &seq.to_string()))
}

// ---------------------------------------------------------------------------
// Segment headers
// ---------------------------------------------------------------------------

/// Where a segment sits on the media timeline, read from its first bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentTiming {
    pub start_ms: u64,
    /// Known when the header gives one length for all samples.
    pub duration_ms: Option<u64>,
}

/// Reads the timing of an fMP4 or WebM segment. About the first 1.5 KB are enough.
pub fn segment_timing(bytes: &[u8]) -> Option<SegmentTiming> {
    if bytes.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        webm_timing(bytes)
    } else {
        fmp4_timing(bytes)
    }
}

/// Boxes of an ISO-BMFF buffer: name and as much of the payload as is there.
fn boxes(mut buf: &[u8]) -> impl Iterator<Item = ([u8; 4], &[u8])> {
    std::iter::from_fn(move || {
        let size = u64::from(be_u32(buf, 0)?);
        let name: [u8; 4] = buf.get(4..8)?.try_into().ok()?;
        let (header, size) = match size {
            0 => (8, buf.len() as u64),
            1 => (16, be_u64(buf, 8)?),
            n => (8, n),
        };
        if size < header {
            return None;
        }
        let end = usize::try_from(size).unwrap_or(usize::MAX).min(buf.len());
        let payload = buf.get(header as usize..end)?;
        buf = &buf[end..];
        Some((name, payload))
    })
}

fn find_box<'a>(buf: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    path.iter().try_fold(buf, |buf, wanted| {
        boxes(buf)
            .find(|(name, _)| name == *wanted)
            .map(|(_, payload)| payload)
    })
}

fn be_u32(buf: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(buf.get(at..at + 4)?.try_into().ok()?))
}

fn be_u64(buf: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(buf.get(at..at + 8)?.try_into().ok()?))
}

fn ticks_to_ms(ticks: u64, timescale: u32) -> Option<u64> {
    let scale = u128::from(timescale);
    let ms = (u128::from(ticks) * 1000 + scale / 2).checked_div(scale)?;
    u64::try_from(ms).ok()
}

fn fmp4_timing(bytes: &[u8]) -> Option<SegmentTiming> {
    let mdhd = find_box(bytes, &[b"moov", b"trak", b"mdia", b"mdhd"])?;
    let timescale = be_u32(mdhd, if mdhd.first()? == &1 { 20 } else { 12 })?;
    let traf = find_box(bytes, &[b"moof", b"traf"])?;
    let tfdt = find_box(traf, &[b"tfdt"])?;
    let start = if tfdt.first()? == &1 {
        be_u64(tfdt, 4)?
    } else {
        u64::from(be_u32(tfdt, 4)?)
    };
    Some(SegmentTiming {
        start_ms: ticks_to_ms(start, timescale)?,
        duration_ms: fmp4_duration(traf).and_then(|ticks| ticks_to_ms(ticks, timescale)),
    })
}

/// Samples times their common length. `None` when lengths are listed per sample.
fn fmp4_duration(traf: &[u8]) -> Option<u64> {
    let tfhd = find_box(traf, &[b"tfhd"])?;
    let flags = be_u32(tfhd, 0)? & 0x00FF_FFFF;
    if flags & 0x08 == 0 {
        return None;
    }
    // Optional fields before the default length: base data offset, sample description index.
    let at = 8 + if flags & 0x01 != 0 { 8 } else { 0 } + if flags & 0x02 != 0 { 4 } else { 0 };
    let sample = u64::from(be_u32(tfhd, at)?);
    let trun = find_box(traf, &[b"trun"])?;
    if be_u32(trun, 0)? & 0x100 != 0 {
        return None;
    }
    sample
        .checked_mul(u64::from(be_u32(trun, 4)?))
        .filter(|ticks| *ticks > 0)
}

/// One EBML variable-length number. `keep_marker` for element ids, which include it.
fn ebml_number(buf: &[u8], at: usize, keep_marker: bool) -> Option<(u64, usize)> {
    let first = *buf.get(at)?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 {
        return None;
    }
    let mut value = u64::from(first);
    if !keep_marker {
        value &= (1u64 << (8 - len)) - 1;
    }
    for byte in buf.get(at + 1..at + len)? {
        value = (value << 8) | u64::from(*byte);
    }
    Some((value, at + len))
}

fn webm_timing(bytes: &[u8]) -> Option<SegmentTiming> {
    const SEGMENT: u64 = 0x1853_8067;
    const INFO: u64 = 0x1549_A966;
    const TIMECODE_SCALE: u64 = 0x2A_D7B1;
    const CLUSTER: u64 = 0x1F43_B675;
    const TIMECODE: u64 = 0xE7;

    let mut scale_ns = 1_000_000u64;
    let mut at = 0;
    while at < bytes.len() {
        let (id, after_id) = ebml_number(bytes, at, true)?;
        let (size, body) = ebml_number(bytes, after_id, false)?;
        // Containers are entered, everything else is stepped over.
        if matches!(id, SEGMENT | INFO | CLUSTER) {
            at = body;
            continue;
        }
        let end = body.checked_add(usize::try_from(size).ok()?)?;
        if matches!(id, TIMECODE_SCALE | TIMECODE) {
            let value = bytes
                .get(body..end)
                .filter(|v| v.len() <= 8)?
                .iter()
                .fold(0u64, |n, b| (n << 8) | u64::from(*b));
            if id == TIMECODE {
                let ns = u128::from(value) * u128::from(scale_ns);
                return Some(SegmentTiming {
                    start_ms: u64::try_from(ns / 1_000_000).ok()?,
                    duration_ms: None,
                });
            }
            scale_ns = value;
        }
        at = end;
    }
    None
}

/// Number of the first segment and the length of every segment in an HLS media playlist.
pub fn hls_segment_durations(playlist: &str) -> Option<(u64, Vec<u64>)> {
    let mut first = None;
    let mut durations = Vec::new();
    for line in playlist.lines() {
        if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
            first = value.trim().parse().ok();
        } else if let Some(value) = line.strip_prefix("#EXTINF:") {
            let secs: f64 = value.split(',').next()?.trim().parse().ok()?;
            if !(secs.is_finite() && secs > 0.0 && secs < 600.0) {
                return None;
            }
            durations.push((secs * 1000.0).round() as u64);
        }
    }
    Some((first?, durations)).filter(|(_, d)| !d.is_empty())
}

/// The rendition of an HLS master playlist with the least to download.
pub fn smallest_hls_rendition(master: &str, base: &Url) -> Option<Url> {
    let audio = master
        .lines()
        .filter(|l| l.starts_with("#EXT-X-MEDIA:") && l.contains("TYPE=AUDIO"))
        .find_map(|l| l.split_once("URI=\"")?.1.split('"').next());
    let uri = audio.or_else(|| {
        master
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty() && !l.starts_with('#'))
    })?;
    base.join(uri).ok()
}

// ---------------------------------------------------------------------------
// Timeline
// ---------------------------------------------------------------------------

/// What [`LiveTimeline::append`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Appended {
    /// The segment is now the newest one.
    Listed,
    /// It was listed already.
    Known,
    /// Something is missing in between, so the timeline starts over at this segment.
    Jumped,
    /// Its media time lies far before what was published: the broadcast began anew.
    Restarted,
}

/// Consecutive segments and where they start, in milliseconds of media time.
///
/// Players remember the segments of every manifest they saw, so a boundary never moves once it
/// is in here. A gap in the media belongs to the segment after it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveTimeline {
    first: u64,
    /// `bounds[i]` is the start of segment `first + i` and the end of the one before it, so
    /// there is one more bound than there are segments. Strictly increasing.
    bounds: VecDeque<u64>,
}

/// Segments of equal length in a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Run {
    duration: u64,
    count: u64,
}

impl LiveTimeline {
    pub fn new(seq: u64, start_ms: u64, duration_ms: u64) -> Self {
        Self {
            first: seq,
            bounds: VecDeque::from([start_ms, start_ms + duration_ms.max(1)]),
        }
    }

    pub fn first_seq(&self) -> u64 {
        self.first
    }

    pub fn newest_seq(&self) -> u64 {
        self.first + self.bounds.len() as u64 - 2
    }

    pub fn start_ms(&self) -> u64 {
        self.bounds.front().copied().unwrap_or(0)
    }

    pub fn end_ms(&self) -> u64 {
        self.bounds.back().copied().unwrap_or(0)
    }

    /// Start of a listed segment, or of the one that follows the newest.
    pub fn start_of(&self, seq: u64) -> Option<u64> {
        let at = usize::try_from(seq.checked_sub(self.first)?).ok()?;
        self.bounds.get(at).copied()
    }

    /// The segment playing at `ms`, clamped to what is listed.
    pub fn seq_at(&self, ms: u64) -> u64 {
        let after = self.bounds.partition_point(|b| *b <= ms) as u64;
        (self.first + after.saturating_sub(1)).min(self.newest_seq())
    }

    /// Adds a segment after the newest one.
    pub fn append(&mut self, seq: u64, start_ms: u64, duration_ms: u64) -> Appended {
        if seq <= self.newest_seq() {
            return Appended::Known;
        }
        let edge = self.end_ms();
        if start_ms + RESTART_MS < edge {
            return Appended::Restarted;
        }
        // One long segment would push the live edge back for everybody (players subtract the
        // longest segment from the clock), so a real hole starts a new timeline instead.
        let largest_gap = (3 * duration_ms).max(10_000);
        if seq != self.newest_seq() + 1 || start_ms > edge + largest_gap {
            *self = Self::new(seq, start_ms, duration_ms);
            return Appended::Jumped;
        }
        self.bounds
            .push_back((start_ms + duration_ms).max(edge + 1));
        Appended::Listed
    }

    /// Adds the segment before the oldest one. `false` when `start_ms` does not lie before it.
    pub fn prepend(&mut self, start_ms: u64) -> bool {
        let fits = self.first > 0 && start_ms < self.start_ms();
        if fits {
            self.first -= 1;
            self.bounds.push_front(start_ms);
        }
        fits
    }

    /// Forgets segments that end more than `keep_ms` before the newest one does.
    pub fn trim(&mut self, keep_ms: u64) {
        let oldest = self.end_ms().saturating_sub(keep_ms);
        while self.bounds.len() > 2 && self.bounds[1] <= oldest {
            self.bounds.pop_front();
            self.first += 1;
        }
    }

    /// The first segment of a manifest that reaches `window_ms` back.
    pub fn window_start(&self, window_ms: u64) -> u64 {
        let oldest = self.end_ms().saturating_sub(window_ms);
        let from = self.bounds.partition_point(|b| *b < oldest);
        let from = from.min(self.bounds.len() - 2);
        let mut runs = 0;
        let mut length = None;
        for at in (from..self.bounds.len() - 1).rev() {
            let this = self.bounds[at + 1] - self.bounds[at];
            if length != Some(this) {
                length = Some(this);
                runs += 1;
                if runs > MAX_RUNS {
                    return self.first + at as u64 + 1;
                }
            }
        }
        self.first + from as u64
    }

    fn runs(&self, from_seq: u64) -> Vec<Run> {
        let from = usize::try_from(from_seq.saturating_sub(self.first)).unwrap_or(usize::MAX);
        let mut runs: Vec<Run> = Vec::new();
        for at in from..self.bounds.len() - 1 {
            let duration = self.bounds[at + 1] - self.bounds[at];
            match runs.last_mut() {
                Some(run) if run.duration == duration => run.count += 1,
                _ => runs.push(Run { duration, count: 1 }),
            }
        }
        runs
    }
}

/// Starts of the segments `from..to` when they lie evenly between two known starts, given the
/// segment length measured elsewhere in the broadcast. `None` when something in between is
/// shorter or longer than the rest.
pub fn even_stretch(
    from: (u64, u64),
    to: (u64, u64),
    segment_ms: u64,
) -> Option<impl DoubleEndedIterator<Item = u64>> {
    let (from_seq, from_ms) = from;
    let (to_seq, to_ms) = to;
    let count = to_seq.checked_sub(from_seq).filter(|n| *n > 0)?;
    let span = to_ms.checked_sub(from_ms)?;
    // Headers are rounded to a millisecond, so a long stretch may be off by a few.
    let expected = count * segment_ms;
    if span.abs_diff(expected) > 40 + count / 120 {
        return None;
    }
    Some((0..count).map(move |i| {
        if span == expected {
            from_ms + i * segment_ms
        } else {
            from_ms + (u128::from(span) * u128::from(i) / u128::from(count)) as u64
        }
    }))
}

// ---------------------------------------------------------------------------
// Manifest
// ---------------------------------------------------------------------------

/// How a manifest maps media time to what the viewer sees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveClock {
    /// On air: presentation time is media time.
    OnAir {
        /// Wall clock at media time zero.
        epoch: DateTime<Utc>,
        now: DateTime<Utc>,
        /// How far behind the newest segment playback stays.
        delay_ms: u64,
        /// When the player should ask again.
        refresh_ms: u64,
    },
    /// Ended. The recording begins at `zero_ms` of media time. For a player that was watching
    /// that is [`LiveManifest::from_ms`], because that is where Shaka places its beginning.
    Ended { zero_ms: u64 },
}

/// Everything a broadcast's DASH manifest is made of. Segments are addressed relative to the
/// manifest as `{representation id}/{sequence number}`.
pub struct LiveManifest<'a> {
    pub timeline: &'a LiveTimeline,
    /// How far back viewers may rewind, however much of that is listed. Players drop what is
    /// older, so on air it must not shrink when the timeline starts over.
    pub window_ms: u64,
    /// Start of the first segment in the manifest a player loaded. While on air every manifest
    /// tells the player to send it along as `?from=` when it asks again. Shaka only adds newer
    /// segments to those it has, and to some qualities it has none yet: listing older ones now
    /// would give each quality another window. `None` for a player that loads the broadcast.
    pub from_ms: Option<u64>,
    pub video: &'a [MediaFormat],
    pub audio: &'a [MediaFormat],
    pub captions: &'a [LiveCaption],
    pub clock: LiveClock,
}

fn mpd_time(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn mpd_duration(ms: u64) -> String {
    format!("PT{}.{:03}S", ms / 1000, ms % 1000)
}

impl LiveManifest<'_> {
    pub fn to_xml(&self) -> String {
        let mut writer = Writer::new(Vec::new());
        // Writing into a Vec<u8> cannot fail.
        let _ = self.write(&mut writer);
        String::from_utf8(writer.into_inner()).unwrap_or_default()
    }

    fn write(&self, w: &mut Writer<Vec<u8>>) -> XmlResult {
        w.write_event(Event::Decl(BytesDecl::new("1.0", Some("UTF-8"), None)))?;
        let mut first = self.timeline.window_start(self.window_ms);
        if let Some(from_ms) = self.from_ms {
            first = first.max(self.timeline.seq_at(from_ms));
        }
        let start_ms = self.timeline.start_of(first).unwrap_or_default();
        let end_ms = self.timeline.end_ms();
        let mut attrs: Vec<(&str, String)> = vec![
            ("xmlns", "urn:mpeg:dash:schema:mpd:2011".into()),
            ("profiles", "urn:mpeg:dash:profile:isoff-live:2011".into()),
            ("minBufferTime", "PT2S".into()),
        ];
        let mut offset_ms = 0;
        match self.clock {
            LiveClock::OnAir {
                epoch,
                now,
                delay_ms,
                refresh_ms,
            } => attrs.extend([
                ("type", "dynamic".into()),
                ("availabilityStartTime", mpd_time(epoch)),
                ("publishTime", mpd_time(now)),
                ("minimumUpdatePeriod", mpd_duration(refresh_ms)),
                ("timeShiftBufferDepth", mpd_duration(self.window_ms)),
                ("suggestedPresentationDelay", mpd_duration(delay_ms)),
            ]),
            LiveClock::Ended { zero_ms } => {
                offset_ms = zero_ms;
                let mut length_ms = end_ms.saturating_sub(zero_ms);
                if self.from_ms.is_some() {
                    // Shaka adds the start of its window, rounded up to a millisecond. With an
                    // end that much too late it waits for ever for the last millisecond.
                    length_ms = length_ms.saturating_sub(1);
                }
                attrs.extend([
                    ("type", "static".into()),
                    ("mediaPresentationDuration", mpd_duration(length_ms)),
                ]);
            }
        }
        let attrs = attrs.iter().map(|(k, v)| (*k, v.as_str()));
        w.create_element("MPD")
            .with_attributes(attrs)
            .write_inner_content(|w| {
                if let LiveClock::OnAir { .. } = self.clock {
                    let from_ms = self.from_ms.unwrap_or(start_ms);
                    w.create_element("Location")
                        .write_text_content(BytesText::new(&format!("?from={from_ms}")))?;
                }
                w.create_element("Period")
                    .with_attribute(("id", "0"))
                    .with_attribute(("start", "PT0S"))
                    .write_inner_content(|w| {
                        self.write_segments(w, first, start_ms, offset_ms)?;
                        let mut set_id = 0;
                        self.write_video(w, &mut set_id)?;
                        self.write_audio(w, &mut set_id)?;
                        self.write_captions(w, &mut set_id)
                    })?;
                if let LiveClock::OnAir { now, .. } = self.clock {
                    w.create_element("UTCTiming")
                        .with_attribute(("schemeIdUri", "urn:mpeg:dash:utc:direct:2014"))
                        .with_attribute(("value", mpd_time(now).as_str()))
                        .write_empty()?;
                }
                Ok(())
            })?;
        Ok(())
    }

    /// One segment list for every representation: YouTube cuts them all at the same places.
    fn write_segments(
        &self,
        w: &mut Writer<Vec<u8>>,
        first: u64,
        start_ms: u64,
        offset_ms: u64,
    ) -> XmlResult {
        w.create_element("SegmentTemplate")
            .with_attribute(("timescale", "1000"))
            .with_attribute(("presentationTimeOffset", offset_ms.to_string().as_str()))
            .with_attribute(("startNumber", first.to_string().as_str()))
            .with_attribute(("media", "$RepresentationID$/$Number$"))
            .write_inner_content(|w| {
                w.create_element("SegmentTimeline")
                    .write_inner_content(|w| {
                        for (i, run) in self.timeline.runs(first).into_iter().enumerate() {
                            let mut entry = w.create_element("S");
                            if i == 0 {
                                entry = entry.with_attribute(("t", start_ms.to_string().as_str()));
                            }
                            entry = entry.with_attribute(("d", run.duration.to_string().as_str()));
                            if run.count > 1 {
                                entry = entry
                                    .with_attribute(("r", (run.count - 1).to_string().as_str()));
                            }
                            entry.write_empty()?;
                        }
                        Ok(())
                    })?;
                Ok(())
            })?;
        Ok(())
    }

    fn write_video(&self, w: &mut Writer<Vec<u8>>, set_id: &mut u32) -> XmlResult {
        let same_set = |a: &MediaFormat, b: &MediaFormat| {
            a.codec_family == b.codec_family
                && a.mime_type == b.mime_type
                && a.is_hdr == b.is_hdr
                && a.is_premium_video() == b.is_premium_video()
        };
        for set in grouped(self.video, same_set) {
            let mut element = adaptation_set(set_id, "video", &set[0].mime_type);
            if set[0].is_premium_video() {
                element.label = Some("Premium".to_string());
            }
            element.write(w, |w| {
                if let Some(tc) = set.iter().find_map(|f| f.transfer_characteristics) {
                    w.create_element("SupplementalProperty")
                        .with_attribute((
                            "schemeIdUri",
                            "urn:mpeg:mpegB:cicp:TransferCharacteristics",
                        ))
                        .with_attribute(("value", tc.to_string().as_str()))
                        .write_empty()?;
                }
                for f in &set {
                    w.create_element("Representation")
                        .with_attribute(("id", f.representation_id().as_str()))
                        .with_attribute(("bandwidth", f.bandwidth().to_string().as_str()))
                        .with_attribute(("codecs", f.codecs.as_str()))
                        .with_attribute(("width", f.width.unwrap_or(0).to_string().as_str()))
                        .with_attribute(("height", f.height.unwrap_or(0).to_string().as_str()))
                        .with_attribute(("frameRate", f.fps.unwrap_or(30).to_string().as_str()))
                        .write_empty()?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn write_audio(&self, w: &mut Writer<Vec<u8>>, set_id: &mut u32) -> XmlResult {
        let same_set = |a: &MediaFormat, b: &MediaFormat| {
            a.audio_track_key() == b.audio_track_key()
                && a.mime_type == b.mime_type
                && a.is_drc == b.is_drc
        };
        let main = self.audio.first().map(|f| (f.audio_track_key(), f.is_drc));
        for set in grouped(self.audio, same_set) {
            let lead = set[0];
            let is_main = main == Some((lead.audio_track_key(), lead.is_drc));
            let mut element = adaptation_set(set_id, "audio", &lead.mime_type);
            element.lang = Some(lead.language());
            element.role = Some(if is_main { "main" } else { "alternate" });
            element.label = Some(format_audio_label(lead, lead.is_drc));
            element.write(w, |w| {
                for f in &set {
                    let rate = f.audio_sample_rate.unwrap_or(44_100).to_string();
                    let channels = f.audio_channels.unwrap_or(2).to_string();
                    w.create_element("Representation")
                        .with_attribute(("id", f.representation_id().as_str()))
                        .with_attribute(("bandwidth", f.bandwidth().to_string().as_str()))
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
                            Ok(())
                        })?;
                }
                Ok(())
            })?;
        }
        Ok(())
    }

    fn write_captions(&self, w: &mut Writer<Vec<u8>>, set_id: &mut u32) -> XmlResult {
        for caption in self.captions {
            let mut element = adaptation_set(set_id, "text", "text/vtt");
            element.lang = Some(caption.lang.clone());
            element.role = Some(if caption.is_auto {
                "caption"
            } else {
                "subtitle"
            });
            element.label = Some(caption.label.clone());
            element.write(w, |w| {
                w.create_element("Representation")
                    .with_attribute(("id", caption.id.as_str()))
                    .with_attribute(("bandwidth", "256"))
                    .write_empty()?;
                Ok(())
            })?;
        }
        Ok(())
    }
}

/// Formats that belong in one AdaptationSet, keeping the order they came in.
fn grouped(
    formats: &[MediaFormat],
    same: impl Fn(&MediaFormat, &MediaFormat) -> bool,
) -> Vec<Vec<&MediaFormat>> {
    let mut sets: Vec<Vec<&MediaFormat>> = Vec::new();
    for f in formats {
        match sets.iter_mut().find(|set| same(set[0], f)) {
            Some(set) => set.push(f),
            None => sets.push(vec![f]),
        }
    }
    sets
}

struct AdaptationSet<'a> {
    id: String,
    content_type: &'a str,
    mime_type: &'a str,
    lang: Option<String>,
    role: Option<&'a str>,
    label: Option<String>,
}

fn adaptation_set<'a>(
    next_id: &mut u32,
    content_type: &'a str,
    mime_type: &'a str,
) -> AdaptationSet<'a> {
    let id = next_id.to_string();
    *next_id += 1;
    AdaptationSet {
        id,
        content_type,
        mime_type,
        lang: None,
        role: None,
        label: None,
    }
}

impl AdaptationSet<'_> {
    fn write(
        self,
        w: &mut Writer<Vec<u8>>,
        representations: impl FnOnce(&mut Writer<Vec<u8>>) -> XmlResult,
    ) -> XmlResult {
        let mut element = w
            .create_element("AdaptationSet")
            .with_attribute(("id", self.id.as_str()))
            .with_attribute(("contentType", self.content_type))
            .with_attribute(("mimeType", self.mime_type))
            .with_attribute(("segmentAlignment", "true"))
            .with_attribute(("startWithSAP", "1"));
        if let Some(lang) = &self.lang {
            element = element.with_attribute(("lang", lang.as_str()));
        }
        element.write_inner_content(|w| {
            if let Some(role) = self.role {
                w.create_element("Role")
                    .with_attribute(("schemeIdUri", "urn:mpeg:dash:role:2011"))
                    .with_attribute(("value", role))
                    .write_empty()?;
            }
            if let Some(label) = &self.label {
                w.create_element("Label")
                    .write_text_content(BytesText::new(label))?;
            }
            representations(w)
        })?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Captions
// ---------------------------------------------------------------------------

/// One `<p>`: text that is in its window from `start` to `end`, in milliseconds of the segment.
#[derive(Default)]
struct Paragraph {
    window: String,
    start: u64,
    end: u64,
    text: String,
}

/// Turns a caption segment into WebVTT with absolute media times.
///
/// YouTube describes live captions as text painted into windows: a paragraph is on screen for a
/// while, a later one may append to it, and the window shows its last rows only. WebVTT has none
/// of that, so what each window shows between two changes becomes one cue.
pub fn caption_segment_to_vtt(segment: &[u8]) -> Option<String> {
    let timing = segment_timing(segment)?;
    let document = find_box(segment, &[b"mdat"])?;
    let document = std::str::from_utf8(document).ok()?;
    let (paragraphs, rows) = parse_timed_text(document)?;
    let limit = timing.duration_ms.unwrap_or(u64::MAX);

    let mut windows: Vec<&str> = Vec::new();
    for p in &paragraphs {
        if !windows.contains(&p.window.as_str()) {
            windows.push(&p.window);
        }
    }
    let mut cues: Vec<(u64, u64, String)> = Vec::new();
    for window in windows {
        let shown: Vec<&Paragraph> = paragraphs.iter().filter(|p| p.window == window).collect();
        let rows = rows
            .iter()
            .find(|(id, _)| id == window)
            .map_or(usize::MAX, |(_, rows)| *rows);
        cues.extend(window_cues(&shown, rows, limit));
    }
    cues.sort_by_key(|(start, end, _)| (*start, *end));

    let mut out = String::from("WEBVTT\n\n");
    for (start, end, text) in cues {
        let _ = writeln!(
            out,
            "{} --> {}\n{text}\n",
            vtt_time(timing.start_ms + start),
            vtt_time(timing.start_ms + end)
        );
    }
    Some(out)
}

/// What one window shows over time.
fn window_cues(shown: &[&Paragraph], rows: usize, limit: u64) -> Vec<(u64, u64, String)> {
    let mut changes: Vec<u64> = shown
        .iter()
        .flat_map(|p| [p.start.min(limit), p.end.min(limit)])
        .collect();
    changes.sort_unstable();
    changes.dedup();

    let mut cues: Vec<(u64, u64, String)> = Vec::new();
    for pair in changes.windows(2) {
        let (from, to) = (pair[0], pair[1]);
        let text: String = shown
            .iter()
            .filter(|p| p.start <= from && p.end > from)
            .map(|p| p.text.as_str())
            .collect();
        let lines: Vec<&str> = text
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        let text = lines[lines.len().saturating_sub(rows)..].join("\n");
        match cues.last_mut() {
            Some((_, end, last)) if *end == from && (*last == text || to - from < MIN_CUE_MS) => {
                *end = to;
            }
            _ if text.is_empty() => {}
            _ => cues.push((from, to, text)),
        }
    }
    cues
}

fn vtt_time(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02}.{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

type WindowRows = Vec<(String, usize)>;

/// Paragraphs in document order, and how many rows each window shows.
fn parse_timed_text(document: &str) -> Option<(Vec<Paragraph>, WindowRows)> {
    let mut reader = Reader::from_str(document);
    let mut paragraphs = Vec::new();
    let mut styles: WindowRows = Vec::new();
    let mut windows: WindowRows = Vec::new();
    let mut open: Option<Paragraph> = None;
    loop {
        match reader.read_event().ok()? {
            Event::Start(e) | Event::Empty(e) if matches!(e.name().as_ref(), "wp" | "w") => {
                let attr = |name: &str| attribute(&e, name);
                let id = attr("id").unwrap_or_default();
                if e.name().as_ref() == "wp" {
                    if let Some(rows) = attr("rc").and_then(|v| v.parse().ok()) {
                        styles.push((id, rows));
                    }
                } else if let Some((_, rows)) =
                    attr("wp").and_then(|wp| styles.iter().find(|(style, _)| *style == wp))
                {
                    windows.push((id, (*rows).max(1)));
                }
            }
            Event::Start(e) if e.name().as_ref() == "p" => {
                let number = |name: &str| -> u64 {
                    attribute(&e, name)
                        .and_then(|v| v.parse().ok())
                        .unwrap_or(0)
                };
                let start = number("t");
                open = Some(Paragraph {
                    window: attribute(&e, "w").unwrap_or_default(),
                    start,
                    end: start.saturating_add(number("d")),
                    text: String::new(),
                });
            }
            Event::Text(t) => {
                if let Some(p) = &mut open {
                    push_cue_text(&mut p.text, &t.xml10_content());
                }
            }
            Event::GeneralRef(r) => {
                if let Some(p) = &mut open {
                    if let Ok(Some(c)) = r.resolve_char_ref() {
                        push_cue_text(&mut p.text, c.encode_utf8(&mut [0; 4]));
                    } else if let Some(resolved) = resolve_predefined_entity(r.as_ref()) {
                        push_cue_text(&mut p.text, resolved);
                    }
                }
            }
            Event::End(e) if e.name().as_ref() == "p" => paragraphs.extend(open.take()),
            Event::Eof => return Some((paragraphs, windows)),
            _ => {}
        }
    }
}

fn attribute(element: &BytesStart<'_>, name: &str) -> Option<String> {
    let attr = element.try_get_attribute(name).ok()??;
    Some(attr.value.into_owned())
}

/// Adds text to a cue with the characters WebVTT gives a meaning escaped.
fn push_cue_text(out: &mut String, text: &str) {
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\u{200b}' => {}
            c => out.push(c),
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::innertube::player::{check_playability, finalize_formats, parse_player_response};
    use serde_json::json;

    const HOST: &str = "https://rr1---sn-x.googlevideo.com/videoplayback";

    fn mp4_box(name: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let mut out = (payload.len() as u32 + 8).to_be_bytes().to_vec();
        out.extend_from_slice(name);
        out.extend_from_slice(payload);
        out
    }

    /// A segment the way YouTube cuts them, without the parts nobody reads.
    fn fmp4(timescale: u32, start: u64, samples: u32, sample_ticks: u32, mdat: &[u8]) -> Vec<u8> {
        let mut mdhd = vec![0; 12];
        mdhd.extend(timescale.to_be_bytes());
        mdhd.extend([0; 8]);
        let moov = mp4_box(
            b"moov",
            &[
                mp4_box(b"mvhd", &[0; 100]),
                mp4_box(b"trak", &mp4_box(b"mdia", &mp4_box(b"mdhd", &mdhd))),
            ]
            .concat(),
        );
        // default-base-is-moof, default flags, sample description index, default duration.
        let mut tfhd = 0x0002_002Au32.to_be_bytes().to_vec();
        tfhd.extend([0, 0, 0, 1, 0, 0, 0, 1]);
        tfhd.extend(sample_ticks.to_be_bytes());
        tfhd.extend([0; 4]);
        let mut tfdt = 0x0100_0000u32.to_be_bytes().to_vec();
        tfdt.extend(start.to_be_bytes());
        let mut trun = 0x0000_0601u32.to_be_bytes().to_vec();
        trun.extend(samples.to_be_bytes());
        trun.extend([0; 40]);
        let traf = mp4_box(
            b"traf",
            &[
                mp4_box(b"tfhd", &tfhd),
                mp4_box(b"tfdt", &tfdt),
                mp4_box(b"trun", &trun),
            ]
            .concat(),
        );
        [
            mp4_box(b"ftyp", b"dash\0\0\0\0iso6mp41"),
            moov,
            mp4_box(b"emsg", &[7; 90]),
            mp4_box(b"moof", &[mp4_box(b"mfhd", &[0; 8]), traf].concat()),
            mp4_box(b"mdat", mdat),
        ]
        .concat()
    }

    fn live_format(itag: u32, mime: &str, extra: Value) -> Value {
        let mut format = json!({
            "itag": itag,
            "url": format!("{HOST}?expire=1900000000&id=abcdefghijk.2&itag={itag}"),
            "mimeType": mime,
            "bitrate": u64::from(itag) * 1000,
            "targetDurationSec": 5,
            "maxDvrDurationSec": 43200,
        });
        for (k, v) in extra.as_object().unwrap() {
            format[k] = v.clone();
        }
        format
    }

    fn broadcast(details: Value) -> Value {
        let mut video = json!({ "videoId": "abcdefghijk", "title": "On air", "isLive": true });
        for (k, v) in details.as_object().unwrap() {
            video[k] = v.clone();
        }
        json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": video,
            "streamingData": {
                "expiresInSeconds": "21540",
                "adaptiveFormats": [
                    live_format(137, "video/mp4; codecs=\"avc1.640028\"", json!({"width":1920,"height":1080,"fps":30})),
                    live_format(136, "video/mp4; codecs=\"avc1.4d401f\"", json!({"width":1280,"height":720,"fps":30})),
                    live_format(247, "video/webm; codecs=\"vp9\"", json!({"width":1280,"height":720,"fps":30})),
                    live_format(139, "audio/mp4; codecs=\"mp4a.40.5\"", json!({"audioSampleRate":"22050"})),
                    live_format(140, "audio/mp4; codecs=\"mp4a.40.2\"", json!({"audioSampleRate":"44100"})),
                    live_format(386, "text/mp4; codecs=\"unknown\"", json!({"captionTrack": {
                        "displayName": "English (auto-generated)", "vssId": "a.en.x", "languageCode": "en", "kind": "asr"
                    }})),
                    live_format(386, "text/mp4; codecs=\"unknown\"", json!({"captionTrack": {
                        "displayName": "Deutsch", "vssId": ".de.x", "languageCode": "de"
                    }})),
                ],
            },
        })
    }

    fn formats_of(json: &Value) -> Vec<MediaFormat> {
        check_playability(json).unwrap();
        let parsed = parse_player_response(json, "abcdefghijk").unwrap();
        finalize_formats(&parsed.formats, None, None, false)
    }

    #[test]
    fn facts_separate_captions_from_the_formats_a_player_can_play() {
        let json = broadcast(json!({ "isLiveDvrEnabled": true }));
        let parsed = parse_player_response(&json, "abcdefghijk").unwrap();
        assert!(
            parsed.formats.iter().all(|f| f.format.itag != 386),
            "caption segments are not a video format"
        );
        let live = parsed.live.unwrap();
        assert!(live.on_air && live.dvr && !live.low_latency);
        assert_eq!((live.segment_secs, live.max_dvr_secs), (5.0, 43_200));
        let captions: Vec<_> = live
            .captions
            .iter()
            .map(|c| (c.lang.as_str(), c.label.as_str(), c.is_auto))
            .collect();
        assert_eq!(
            captions,
            [
                ("en", "English (auto-generated)", true),
                ("de", "Deutsch", false)
            ]
        );
        assert_ne!(live.captions[0].id, live.captions[1].id);

        let no_rewind = broadcast(json!({ "isLiveDvrEnabled": false }));
        assert!(!parse_live_facts(&no_rewind, true, false).unwrap().dvr);
    }

    #[test]
    fn a_broadcast_that_just_ended_still_has_facts() {
        let json = broadcast(json!({ "isLive": false, "isPostLiveDvr": true }));
        let live = parse_player_response(&json, "abcdefghijk")
            .unwrap()
            .live
            .unwrap();
        assert!(!live.on_air && live.dvr);

        assert!(parse_live_facts(&json, false, true).is_none(), "upcoming");
        let plain = json!({ "streamingData": { "adaptiveFormats": [{ "itag": 140 }] } });
        assert!(parse_live_facts(&plain, false, false).is_none());
    }

    #[test]
    fn selection_ranks_live_formats_like_those_of_a_video() {
        let formats = formats_of(&broadcast(json!({})));
        let all = select_live_formats(&formats, 0);
        assert!(all.supports_dash() && !all.capped_by_max_height);
        let itags = |f: &[MediaFormat]| f.iter().map(|f| f.itag).collect::<Vec<_>>();
        assert_eq!(itags(&all.video), [137, 247, 136]);
        assert_eq!(itags(&all.audio), [140, 139]);
        let capped = select_live_formats(&formats, 720);
        assert!(capped.capped_by_max_height);
        assert_eq!(itags(&capped.video), [247, 136]);
        assert!(!crate::formats::select_formats(&formats, 0).supports_dash());
    }

    #[test]
    fn timing_comes_from_the_first_bytes_of_a_segment() {
        // 5.005 s of 29.97 fps video.
        let segment = fmp4(90_000, 25_213_338 * 90_000, 150, 3003, &[0; 4000]);
        let expected = SegmentTiming {
            start_ms: 25_213_338_000,
            duration_ms: Some(5005),
        };
        assert_eq!(segment_timing(&segment), Some(expected));
        let mdat_at = segment.len() - 4008;
        assert_eq!(segment_timing(&segment[..mdat_at + 20]), Some(expected));
        assert_eq!(segment_timing(&segment[..150]), None, "cut before the moof");

        let webm = [
            &[0x1A, 0x45, 0xDF, 0xA3, 0x84, 1, 2, 3, 4][..],
            &[
                0x18, 0x53, 0x80, 0x67, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ],
            &[0x15, 0x49, 0xA9, 0x66, 0x87],
            &[0x2A, 0xD7, 0xB1, 0x83, 0x0F, 0x42, 0x40],
            &[0x16, 0x54, 0xAE, 0x6B, 0x82, 9, 9],
            &[
                0x1F, 0x43, 0xB6, 0x75, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF,
            ],
            &[0xE7, 0x84, 0x00, 0x01, 0x86, 0xA0],
        ]
        .concat();
        assert_eq!(
            segment_timing(&webm),
            Some(SegmentTiming {
                start_ms: 100_000,
                duration_ms: None
            })
        );
        for junk in [
            &b""[..],
            b"\0\0\0\0",
            b"\x1A\x45\xDF\xA3",
            &[0xFF; 64],
            &[1; 64],
        ] {
            assert_eq!(segment_timing(junk), None);
        }
    }

    #[test]
    fn hls_playlists_give_exact_durations() {
        let playlist = "#EXTM3U\n#EXT-X-MEDIA-SEQUENCE:70\n#EXTINF:5.005,\nhttps://x/70\n\
                        #EXT-X-DISCONTINUITY\n#EXTINF:3.2,title\nhttps://x/71\n";
        assert_eq!(
            hls_segment_durations(playlist),
            Some((70, vec![5005, 3200]))
        );
        assert_eq!(hls_segment_durations("#EXTM3U\n#EXTINF:5,\nx"), None);
        assert_eq!(
            hls_segment_durations("#EXT-X-MEDIA-SEQUENCE:1\n#EXTINF:-1,\nx"),
            None
        );

        let base = Url::parse("https://manifest.googlevideo.com/api/manifest/a.m3u8").unwrap();
        let master = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"233\",URI=\"/audio.m3u8\"\n\
                      #EXT-X-STREAM-INF:BANDWIDTH=1\n/video.m3u8\n";
        assert_eq!(
            smallest_hls_rendition(master, &base).unwrap().path(),
            "/audio.m3u8"
        );
        let video_only = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1\n/video.m3u8\n";
        assert_eq!(
            smallest_hls_rendition(video_only, &base).unwrap().path(),
            "/video.m3u8"
        );
    }

    #[test]
    fn a_published_boundary_never_moves() {
        let mut t = LiveTimeline::new(100, 500_000, 5000);
        assert_eq!(t.append(101, 505_000, 5000), Appended::Listed);
        assert_eq!(t.append(101, 509_999, 5000), Appended::Known);
        assert_eq!((t.newest_seq(), t.end_ms()), (101, 510_000));

        // 2 s are missing: the next segment covers the hole, segment 101 stays as published.
        assert_eq!(t.append(102, 512_000, 5000), Appended::Listed);
        assert_eq!(t.start_of(102), Some(510_000));
        assert_eq!(t.end_ms(), 517_000);

        // The estimate for 102 was too long. 103 starts where it was said to.
        assert_eq!(t.append(103, 513_000, 3000), Appended::Listed);
        assert_eq!(t.start_of(103), Some(517_000));
        assert!(t.end_ms() > 517_000);

        assert_eq!(
            t.append(110, 560_000, 5000),
            Appended::Jumped,
            "segments 104 to 109 are unknown"
        );
        assert_eq!((t.first_seq(), t.start_ms()), (110, 560_000));
        assert_eq!(
            t.append(111, 700_000, 5000),
            Appended::Jumped,
            "a real hole"
        );
        assert_eq!(t.append(112, 0, 5000), Appended::Restarted);
        assert_eq!(t.newest_seq(), 111);
    }

    #[test]
    fn timelines_grow_backwards_and_forget() {
        let mut t = LiveTimeline::new(100, 500_000, 5000);
        assert!(!t.prepend(500_000));
        assert!(t.prepend(496_000));
        assert_eq!((t.first_seq(), t.start_ms()), (99, 496_000));
        assert_eq!((t.seq_at(0), t.seq_at(499_999)), (99, 99));
        assert_eq!((t.seq_at(500_000), t.seq_at(9_000_000)), (100, 100));
        for seq in 101..=200 {
            t.append(seq, 500_000 + (seq - 100) * 5000, 5000);
        }
        t.trim(60_000);
        assert_eq!((t.first_seq(), t.newest_seq()), (189, 200));
        t.trim(0);
        assert_eq!(t.first_seq(), 200, "the newest segment always stays");
    }

    #[test]
    fn windows_are_bounded_in_time_and_in_manifest_size() {
        let mut even = LiveTimeline::new(0, 0, 1000);
        let mut ragged = even.clone();
        for seq in 1..14_400 {
            even.append(seq, even.end_ms(), 1000);
            ragged.append(seq, ragged.end_ms(), 990 + seq % 2 * 20);
        }
        assert_eq!(even.window_start(60_000), 14_340);
        assert_eq!(even.window_start(u64::MAX), 0);
        assert_eq!(even.runs(0).len(), 1);
        let from = ragged.window_start(u64::MAX);
        assert_eq!(ragged.runs(from).len(), MAX_RUNS);
    }

    #[test]
    fn even_stretches_need_no_further_look() {
        let starts =
            |to_ms| even_stretch((10, 50_000), (14, to_ms), 5005).map(Iterator::collect::<Vec<_>>);
        assert_eq!(
            starts(70_020),
            Some(vec![50_000, 55_005, 60_010, 65_015]),
            "exact"
        );
        assert_eq!(starts(70_016), Some(vec![50_000, 55_004, 60_008, 65_012]));
        assert_eq!(starts(69_000), None, "one of them is a second short");
        assert!(even_stretch((10, 0), (10, 0), 5000).is_none());
        assert!(even_stretch((10, 9), (11, 0), 5000).is_none());
    }

    fn manifest(timeline: &LiveTimeline, window_ms: u64, clock: LiveClock) -> String {
        manifest_from(timeline, window_ms, None, clock)
    }

    fn manifest_from(
        timeline: &LiveTimeline,
        window_ms: u64,
        from_ms: Option<u64>,
        clock: LiveClock,
    ) -> String {
        let json = broadcast(json!({}));
        let formats = formats_of(&json);
        let selection = select_live_formats(&formats, 0);
        let facts = parse_live_facts(&json, true, false).unwrap();
        LiveManifest {
            timeline,
            window_ms,
            from_ms,
            video: &selection.video,
            audio: &selection.audio,
            captions: &facts.captions,
            clock,
        }
        .to_xml()
    }

    #[test]
    fn dynamic_manifests_are_small_and_leak_nothing() {
        let mut t = LiveTimeline::new(2_547_104, 12_735_475_600, 5000);
        for seq in 2_547_105..2_547_824 {
            t.append(seq, t.end_ms(), 5000);
        }
        t.append(2_547_824, t.end_ms(), 3200);
        let now = DateTime::from_timestamp(1_798_095_400, 0).unwrap();
        let clock = LiveClock::OnAir {
            epoch: DateTime::from_timestamp(1_785_356_325, 0).unwrap(),
            now,
            delay_ms: 15_000,
            refresh_ms: 5_250,
        };
        let xml = manifest(&t, 3_600_000, clock);
        assert!(xml.contains(r#"type="dynamic" availabilityStartTime="2026-"#));
        assert!(xml.contains(r#"minimumUpdatePeriod="PT5.250S""#));
        assert!(xml.contains(r#"suggestedPresentationDelay="PT15.000S""#));
        assert!(xml.contains(r#"startNumber="2547105" media="$RepresentationID$/$Number$""#));
        assert!(xml.contains(r#"<S t="12735480600" d="5000" r="718"/><S d="3200"/>"#));
        assert!(xml.contains(r#"timeShiftBufferDepth="PT3600.000S""#));
        assert!(xml.contains(r#"urn:mpeg:dash:utc:direct:2014"#));
        assert!(xml.len() < 5 * 1024, "{} bytes", xml.len());
        assert!(!xml.contains("googlevideo") && !xml.contains("unknown"));

        // Two video codecs, one audio track with two bitrates, two caption tracks.
        assert_eq!(xml.matches("<AdaptationSet ").count(), 5);
        assert_eq!(xml.matches(r#"value="main""#).count(), 1);
        assert_eq!(xml.matches(r#"mimeType="text/vtt""#).count(), 2);
        assert!(xml.contains("<Label>English (auto-generated)</Label>"));

        let short = manifest(&t, 27_500, clock);
        assert!(short.contains(r#"timeShiftBufferDepth="PT27.500S""#));
        assert!(short.contains(r#"startNumber="2547820""#));
    }

    #[test]
    fn a_player_that_asks_again_keeps_the_window_it_began_with() {
        // The first manifest listed two segments. Older ones became known since.
        let mut t = LiveTimeline::new(100, 500_000, 5000);
        t.append(101, 505_000, 5000);
        let at = DateTime::from_timestamp(1_798_095_400, 0).unwrap();
        let on_air = LiveClock::OnAir {
            epoch: at,
            now: at,
            delay_ms: 15_000,
            refresh_ms: 5_250,
        };
        let loaded = manifest(&t, 3_600_000, on_air);
        assert!(loaded.contains("<Location>?from=500000</Location><Period "));
        assert!(t.prepend(495_000) && t.prepend(490_000));
        t.append(102, 510_000, 5000);

        let again = manifest_from(&t, 3_600_000, Some(500_000), on_air);
        assert!(again.contains(r#"startNumber="100""#), "{again}");
        assert!(again.contains(r#"<S t="500000" d="5000" r="2"/>"#));
        assert!(again.contains("<Location>?from=500000</Location>"));
        let loaded = manifest(&t, 3_600_000, on_air);
        assert!(loaded.contains(r#"startNumber="98""#));
        assert!(loaded.contains("<Location>?from=490000</Location>"));

        // What it began with has been forgotten. It still sends the same start along.
        t.trim(9_000);
        let later = manifest_from(&t, 3_600_000, Some(500_000), on_air);
        assert!(later.contains(r#"<S t="505000" d="5000" r="1"/>"#));
        assert!(later.contains("<Location>?from=500000</Location>"));
    }

    #[test]
    fn a_broadcast_that_ends_while_it_plays_keeps_its_place() {
        let mut t = LiveTimeline::new(100, 500_000, 5000);
        t.append(101, 505_000, 5000);
        t.prepend(495_000);
        let ended = LiveClock::Ended { zero_ms: 500_000 };
        let xml = manifest_from(&t, u64::MAX, Some(500_000), ended);
        // Shaka adds 500 s to both: segment 100 stays where it was, the end is not overshot.
        assert!(xml.contains(r#"type="static" mediaPresentationDuration="PT9.999S""#));
        assert!(xml.contains(r#"presentationTimeOffset="500000" startNumber="100""#));
        assert!(xml.contains(r#"<S t="500000" d="5000" r="1"/>"#));
        assert!(!xml.contains("Location"));
    }

    #[test]
    fn a_finished_broadcast_plays_from_zero() {
        let mut t = LiveTimeline::new(0, 2000, 5000);
        t.append(1, 7000, 5000);
        let xml = manifest(&t, u64::MAX, LiveClock::Ended { zero_ms: 2000 });
        assert!(xml.contains(r#"type="static" mediaPresentationDuration="PT10.000S""#));
        assert!(xml.contains(r#"presentationTimeOffset="2000" startNumber="0""#));
        assert!(!xml.contains("minimumUpdatePeriod") && !xml.contains("UTCTiming"));
    }

    #[test]
    fn live_manifest_splits_and_labels_premium_video_sets() {
        let mut t = LiveTimeline::new(0, 0, 5000);
        t.append(1, 5000, 5000);
        let json = broadcast(json!({}));
        let mut formats = formats_of(&json);
        let mut prem = formats
            .iter()
            .find(|f| f.is_video() && f.codec_family == CodecFamily::Vp9)
            .expect("vp9 format")
            .clone();
        prem.itag = 356;
        prem.height = Some(1080);
        prem.width = Some(1920);
        prem.quality_label = Some("1080p Premium".into());
        prem.is_premium = true;
        prem.bitrate = 5_000_000;
        formats.push(prem);
        let selection = select_live_formats(&formats, 0);
        let xml = LiveManifest {
            timeline: &t,
            window_ms: 60_000,
            from_ms: None,
            video: &selection.video,
            audio: &selection.audio,
            captions: &[],
            clock: LiveClock::Ended { zero_ms: 0 },
        }
        .to_xml();
        assert_eq!(xml.matches("<Label>Premium</Label>").count(), 1, "{xml}");
        assert!(xml.contains(r#"id="356""#), "{xml}");
    }

    #[test]
    fn segment_urls_stay_on_googlevideo() {
        let url = live_segment_url(&format!("{HOST}?id=a.1&sq=5"), 77).unwrap();
        assert_eq!(url.query(), Some("id=a.1&sq=77"));
        assert!(live_segment_url("https://example.com/videoplayback", 1).is_err());
        assert_eq!(broadcast_id(url.as_str()).as_deref(), Some("a.1"));
        assert_eq!(broadcast_id(HOST), None);
    }

    fn vtt(body: &str) -> String {
        let segment = fmp4(90_000, 3_600 * 90_000, 1, 450_000, body.as_bytes());
        caption_segment_to_vtt(&segment).unwrap()
    }

    #[test]
    fn caption_segments_become_cues_at_media_time() {
        let out = vtt(
            r#"<?xml version="1.0" encoding="utf-8" ?><timedtext format="3"><body>
<p t="0" d="1000">first</p>
<p t="1000" d="9000">Q&amp;A &lt;live&gt; &#39;now&#39;
second line</p>
</body></timedtext>"#,
        );
        assert_eq!(
            out,
            "WEBVTT\n\n\
             01:00:00.000 --> 01:00:01.000\nfirst\n\n\
             01:00:01.000 --> 01:00:05.000\nQ&amp;A &lt;live&gt; 'now'\nsecond line\n\n",
            "text is escaped and nothing outlasts the segment"
        );
        assert_eq!(
            vtt("<timedtext><body></body></timedtext>"),
            "WEBVTT\n\n",
            "silence is a valid segment"
        );
        assert_eq!(caption_segment_to_vtt(b"<html>"), None);
    }

    #[test]
    fn rolling_captions_show_the_last_rows_of_their_window() {
        let out = vtt(
            r#"<timedtext format="3"><head><wp id="1" rc="2"/></head><body>
<w t="0" d="5000" id="1" wp="1"/>
<p t="0" d="1250" w="1">LINE ONE</p>
<p t="0" d="1250" w="1" a="1">
</p>
<p t="0" d="2350" w="1"><s>LINE</s><s t="200"> TWO</s></p>
<p t="1250" d="1100" w="1" a="1">
</p>
<p t="1317" d="3683" w="1"><s>LINE</s><s t="33"> THREE</s></p>
<p t="2350" d="2650" w="1" a="1">
</p>
</body></timedtext>"#,
        );
        assert_eq!(
            out,
            "WEBVTT\n\n\
             01:00:00.000 --> 01:00:01.317\nLINE ONE\nLINE TWO\n\n\
             01:00:01.317 --> 01:00:02.350\nLINE TWO\nLINE THREE\n\n\
             01:00:02.350 --> 01:00:05.000\nLINE THREE\n\n"
        );
    }
}
