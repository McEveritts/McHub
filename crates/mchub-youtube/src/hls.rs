//! HLS playlists: reading YouTube's, and writing them back small and without a single upstream
//! URL. A broadcast's media playlist arrives as ~880 KB of signed URLs that differ only in their
//! sequence number; what the browser needs from it fits in 3 KB.

use crate::egress::validate_hls_manifest_url;
use crate::error::YouTubeError;
use crate::formats::is_english_lang;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::time::Duration;
use url::Url;

/// Segments that left the playlist stay resolvable: a player may still hold the previous copy.
const KEEP_DROPPED: usize = 12;
/// A playlist this many segments behind the last one is a slow upstream replica; more than that is a restart.
const MAX_REPLICA_LAG: u64 = 3;
const DEFAULT_TARGET: Duration = Duration::from_secs(5);
/// Players start this many segments before the end of a live playlist (RFC 8216, 6.3.3).
const LIVE_START_SEGMENTS: usize = 3;

fn not_a_playlist() -> YouTubeError {
    YouTubeError::Parse("response is not an HLS playlist".into())
}

fn playlist_lines(body: &str) -> Result<impl Iterator<Item = &str>, YouTubeError> {
    let body = body.trim_start_matches('\u{feff}');
    if !body.starts_with("#EXTM3U") {
        return Err(not_a_playlist());
    }
    Ok(body.lines().map(str::trim).filter(|l| !l.is_empty()))
}

/// The value after `/key/` in a manifest URL (`…/itag/234/…`).
pub fn manifest_url_value<'a>(url: &'a Url, key: &str) -> Option<&'a str> {
    let mut parts = url.path_segments()?;
    parts.find(|p| *p == key)?;
    parts.next().filter(|v| !v.is_empty())
}

// =============================================================================================
// Master playlist
// =============================================================================================

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlsKind {
    /// Video, with or without sound.
    Video,
    Audio,
    Subtitles,
}

/// One media playlist a master playlist refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsRendition {
    /// Path-safe name built from what the rendition is (itag, language, name), so the same
    /// rendition has the same name after the stream was extracted again.
    pub id: String,
    pub kind: HlsKind,
    pub url: Url,
    pub bandwidth: u64,
    /// The audio rendition a player loads next to this video by default.
    pub audio: Option<String>,
}

/// A master playlist with `{rendition id}/index.m3u8` in place of every upstream URL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsMaster {
    pub text: String,
    pub renditions: Vec<HlsRendition>,
}

impl HlsMaster {
    /// URLs outside `*.googlevideo.com` are dropped together with the tag that introduces them.
    pub fn parse(body: &str, base: &Url) -> Result<Self, YouTubeError> {
        let mut renditions = Renditions::default();
        let mut lines: Vec<String> = Vec::new();
        let mut variant: Option<&str> = None;
        for line in playlist_lines(body)? {
            if line.starts_with("#EXT-X-STREAM-INF:") {
                variant = Some(line);
            } else if line.starts_with("#EXT-X-MEDIA:")
                || line.starts_with("#EXT-X-I-FRAME-STREAM-INF:")
            {
                let attrs = tag_attrs(line);
                let kind = match hls_attr(&attrs, "TYPE") {
                    Some("AUDIO") => HlsKind::Audio,
                    Some("SUBTITLES" | "CLOSED-CAPTIONS") => HlsKind::Subtitles,
                    _ => HlsKind::Video,
                };
                let rewritten = rewrite_uri_attributes(line, &mut |raw| {
                    renditions.add(base, raw, kind, &attrs)
                });
                lines.extend(rewritten);
            } else if line.starts_with('#') {
                // Anything else with a URL (session data, steering) has no route here.
                if !line.contains("URI=\"") {
                    lines.push(line.to_string());
                }
            } else if let Some(tag) = variant.take() {
                if let Some(uri) = renditions.add(base, line, HlsKind::Video, &tag_attrs(tag)) {
                    lines.push(tag.to_string());
                    lines.push(uri);
                }
            }
        }
        prefer_english_hls_audio_defaults(&mut lines);
        let mut renditions = renditions.list;
        pair_audio(&lines, &mut renditions);
        let mut text = lines.join("\n");
        text.push('\n');
        Ok(Self { text, renditions })
    }

    pub fn rendition(&self, id: &str) -> Option<&HlsRendition> {
        self.renditions.iter().find(|r| r.id == id)
    }
}

#[derive(Default)]
struct Renditions {
    list: Vec<HlsRendition>,
}

impl Renditions {
    /// The relative URI that stands for `raw`, or `None` when it points somewhere it must not.
    fn add(&mut self, base: &Url, raw: &str, kind: HlsKind, attrs: &[&str]) -> Option<String> {
        let url = validate_hls_manifest_url(base.join(raw).ok()?.as_str()).ok()?;
        let bandwidth = hls_attr(attrs, "BANDWIDTH")
            .and_then(|b| b.parse().ok())
            .unwrap_or(0);
        let id = match self.list.iter_mut().find(|r| r.url == url) {
            // The same video is listed once per audio group.
            Some(known) => {
                known.bandwidth = known.bandwidth.max(bandwidth);
                known.id.clone()
            }
            None => {
                let id = self.free_id(&url, attrs);
                self.list.push(HlsRendition {
                    id: id.clone(),
                    kind,
                    url,
                    bandwidth,
                    audio: None,
                });
                id
            }
        };
        Some(format!("{id}/index.m3u8"))
    }

    fn free_id(&self, url: &Url, attrs: &[&str]) -> String {
        let mut id = slug(manifest_url_value(url, "itag").unwrap_or("x"));
        for part in [hls_attr(attrs, "LANGUAGE"), hls_attr(attrs, "NAME")]
            .into_iter()
            .flatten()
            .filter(|p| *p != "Default")
        {
            id.push('-');
            id.push_str(&slug(part));
        }
        let taken = |id: &str| self.list.iter().any(|r| r.id == id);
        if !taken(&id) {
            return id;
        }
        let mut n = 2;
        while taken(&format!("{id}-{n}")) {
            n += 1;
        }
        format!("{id}-{n}")
    }
}

fn slug(raw: &str) -> String {
    raw.chars()
        .take(40)
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

/// Links every video to the default audio of the group its best `#EXT-X-STREAM-INF` names.
fn pair_audio(lines: &[String], renditions: &mut [HlsRendition]) {
    let id_of = |uri: &str| uri.strip_suffix("/index.m3u8").map(str::to_string);
    let mut defaults: BTreeMap<&str, String> = BTreeMap::new();
    for line in lines.iter().filter(|l| l.starts_with("#EXT-X-MEDIA:")) {
        let attrs = tag_attrs(line);
        if hls_attr(&attrs, "TYPE") != Some("AUDIO") {
            continue;
        }
        let (Some(group), Some(id)) = (
            hls_attr(&attrs, "GROUP-ID"),
            hls_attr(&attrs, "URI").and_then(id_of),
        ) else {
            continue;
        };
        if hls_attr(&attrs, "DEFAULT") == Some("YES") || !defaults.contains_key(group) {
            defaults.insert(group, id);
        }
    }
    for pair in lines.windows(2) {
        if !pair[0].starts_with("#EXT-X-STREAM-INF:") {
            continue;
        }
        let attrs = tag_attrs(&pair[0]);
        let bandwidth = hls_attr(&attrs, "BANDWIDTH").and_then(|b| b.parse::<u64>().ok());
        let Some(video) = id_of(&pair[1])
            .and_then(|id| renditions.iter_mut().find(|r| r.id == id))
            .filter(|r| r.audio.is_none() || Some(r.bandwidth) == bandwidth)
        else {
            continue;
        };
        video.audio = hls_attr(&attrs, "AUDIO").and_then(|g| defaults.get(g).cloned());
    }
}

// =============================================================================================
// Media playlist
// =============================================================================================

/// One segment: the tags in front of it, and where it is (`None`: not on an allowed host).
#[derive(Clone, Debug, PartialEq, Eq)]
struct Segment {
    tags: String,
    /// The part of the URL after [`HlsMedia::prefix`].
    url: Option<Box<str>>,
}

/// A media playlist whose segments are named by their media sequence number.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HlsMedia {
    /// Sequence number of the first segment.
    pub sequence: u64,
    pub target: Duration,
    /// `#EXT-X-ENDLIST`: nothing will be added.
    pub ended: bool,
    segments: Vec<Segment>,
    /// Tags after the last segment.
    tail: String,
    /// What all segment URLs start with (they are > 1 KB each and differ in the last 40 bytes).
    prefix: String,
    /// Things tags point at (initialisation sections, keys), by the name we gave them.
    files: Vec<(String, String)>,
    /// Segments that recently left the playlist.
    dropped: Vec<(u64, String)>,
}

impl HlsMedia {
    pub fn parse(body: &str, base: &Url) -> Result<Self, YouTubeError> {
        let mut sequence = 0;
        let mut target = DEFAULT_TARGET;
        let mut ended = false;
        let mut files: Vec<(String, String)> = Vec::new();
        let mut tags = String::new();
        let mut found: Vec<(String, Option<String>)> = Vec::new();
        let mut hosts = SegmentHosts::default();
        for line in playlist_lines(body)? {
            if !line.starts_with('#') {
                let url = hosts.resolve(base, line);
                if url.is_none() {
                    // Leaving it out would give every later segment the wrong number.
                    tags.push_str("#EXT-X-GAP\n");
                }
                found.push((std::mem::take(&mut tags), url));
                continue;
            }
            if let Some(value) = line.strip_prefix("#EXT-X-MEDIA-SEQUENCE:") {
                sequence = value.trim().parse().map_err(|_| not_a_playlist())?;
            } else if let Some(value) = line.strip_prefix("#EXT-X-TARGETDURATION:") {
                target = value
                    .trim()
                    .parse::<u64>()
                    .map(|s| Duration::from_secs(s.clamp(1, 60)))
                    .unwrap_or(DEFAULT_TARGET);
            } else if line == "#EXT-X-ENDLIST" {
                ended = true;
            }
            let rewritten = rewrite_uri_attributes(line, &mut |raw| {
                let url = validate_hls_manifest_url(base.join(raw).ok()?.as_str()).ok()?;
                let name = file_name(line, url.as_str());
                if !files.iter().any(|(n, _)| *n == name) {
                    files.push((name.clone(), url.into()));
                }
                Some(name)
            });
            if let Some(line) = rewritten {
                tags.push_str(&line);
                tags.push('\n');
            }
        }
        let prefix = common_prefix(found.iter().filter_map(|(_, url)| url.as_deref()));
        let segments = found
            .into_iter()
            .map(|(tags, url)| Segment {
                tags,
                url: url.map(|u| u[prefix.len()..].into()),
            })
            .collect();
        Ok(Self {
            sequence,
            target,
            ended,
            segments,
            tail: tags,
            prefix,
            files,
            dropped: Vec::new(),
        })
    }

    pub fn len(&self) -> usize {
        self.segments.len()
    }

    pub fn is_empty(&self) -> bool {
        self.segments.is_empty()
    }

    /// Number of the segment after the last one.
    pub fn next_sequence(&self) -> u64 {
        self.sequence + self.segments.len() as u64
    }

    /// The segment a player opening this playlist asks for first.
    pub fn start_sequence(&self) -> Option<u64> {
        let last = self.segments.len().checked_sub(1)? as u64;
        Some(if self.ended {
            self.sequence
        } else {
            self.sequence + last.saturating_sub(LIVE_START_SEGMENTS as u64 - 1)
        })
    }

    /// The playlist with segments called `{sequence}.{extension}`.
    pub fn render(&self, extension: &str) -> String {
        let tags: usize = self.segments.iter().map(|s| s.tags.len()).sum();
        let name = 12 + extension.len();
        let mut out = String::with_capacity(tags + self.segments.len() * name + self.tail.len());
        for (sequence, segment) in (self.sequence..).zip(&self.segments) {
            out.push_str(&segment.tags);
            out.push_str(&format!("{sequence}.{extension}\n"));
        }
        out.push_str(&self.tail);
        out
    }

    pub fn segment_url(&self, sequence: u64) -> Option<String> {
        if let Some(index) = sequence.checked_sub(self.sequence) {
            let segment = self.segments.get(usize::try_from(index).ok()?)?;
            return Some(format!("{}{}", self.prefix, segment.url.as_deref()?));
        }
        self.dropped
            .iter()
            .find(|(n, _)| *n == sequence)
            .map(|(_, url)| url.clone())
    }

    /// Upstream URL of something a tag points at.
    pub fn file_url(&self, name: &str) -> Option<&str> {
        self.files
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, url)| url.as_str())
    }

    /// Whether this copy is older than `previous`. Upstream has several replicas, and a player
    /// must never see its playlist go backwards.
    pub fn is_behind(&self, previous: &Self) -> bool {
        let (ours, theirs) = (self.next_sequence(), previous.next_sequence());
        ours < theirs && theirs - ours <= MAX_REPLICA_LAG
    }

    /// Keeps the segments that left the playlist since `previous` resolvable for a while.
    pub fn remember_dropped(&mut self, previous: &Self) {
        let left = self.sequence.min(previous.next_sequence());
        let recent = (previous.sequence..left)
            .rev()
            .take(KEEP_DROPPED)
            .filter_map(|n| Some((n, previous.segment_url(n)?)));
        let older = previous
            .dropped
            .iter()
            .rev()
            .filter(|(n, _)| *n < self.sequence)
            .cloned();
        self.dropped = recent.chain(older).take(KEEP_DROPPED).collect();
        self.dropped.reverse();
    }
}

/// Validates segment URLs. They come 720 at a time and all from one host, so the full check runs
/// once per host here (and again on the one URL that is fetched).
#[derive(Default)]
struct SegmentHosts {
    /// `https://host/` of the last URL that passed.
    origin: String,
}

impl SegmentHosts {
    fn resolve(&mut self, base: &Url, raw: &str) -> Option<String> {
        let plain = |b: u8| b.is_ascii_graphic() && b != b'#';
        if !self.origin.is_empty() && raw.starts_with(&self.origin) && raw.bytes().all(plain) {
            return Some(raw.to_string());
        }
        let url = validate_hls_manifest_url(base.join(raw).ok()?.as_str()).ok()?;
        self.origin = format!("https://{}/", url.host_str()?);
        Some(url.into())
    }
}

/// Stable, path-safe name for the target of a tag. Equal URLs get equal names on every refresh,
/// so a player does not fetch an initialisation section twice.
fn file_name(tag: &str, url: &str) -> String {
    let hash = hex::encode(&Sha256::digest(url.as_bytes())[..6]);
    if tag.starts_with("#EXT-X-MAP:") {
        format!("init-{hash}.mp4")
    } else {
        format!("file-{hash}.bin")
    }
}

fn common_prefix<'a>(mut urls: impl Iterator<Item = &'a str>) -> String {
    let Some(first) = urls.next() else {
        return String::new();
    };
    // Parsed URLs are ASCII, so every byte offset is a character boundary.
    let len = urls.fold(first.len(), |len, url| {
        first.as_bytes()[..len]
            .iter()
            .zip(url.as_bytes())
            .take_while(|(a, b)| a == b)
            .count()
    });
    first[..len].to_string()
}

// =============================================================================================
// Segment containers
// =============================================================================================

/// What a segment really is. YouTube calls everything `seg.ts` and labels it
/// `application/octet-stream`, packed AAC included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HlsContainer {
    MpegTs,
    /// ADTS frames, usually behind an ID3 tag with the timestamp.
    Aac,
    Mp3,
    Ac3,
    Eac3,
    WebVtt,
    Mp4,
}

impl HlsContainer {
    /// Recognises a segment by its first bytes; `None` when they fit nothing known.
    pub fn sniff(bytes: &[u8]) -> Option<Self> {
        const TS_PACKET: usize = 188;
        let text = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
        if text.starts_with(b"WEBVTT") {
            return Some(Self::WebVtt);
        }
        if bytes.len() >= TS_PACKET
            && bytes[0] == 0x47
            && bytes.get(TS_PACKET).is_none_or(|b| *b == 0x47)
        {
            return Some(Self::MpegTs);
        }
        if let Some(b"ftyp" | b"styp" | b"moov" | b"moof" | b"sidx" | b"emsg" | b"prft") =
            bytes.get(4..8).and_then(|b| b.first_chunk::<4>())
        {
            return Some(Self::Mp4);
        }
        match skip_id3(bytes)? {
            [0xff, b, ..] if b & 0xf6 == 0xf0 => Some(Self::Aac),
            [0xff, b, ..] if b & 0xe0 == 0xe0 && b & 0x06 != 0 => Some(Self::Mp3),
            [0x0b, 0x77, _, _, _, bsid, ..] => Some(if bsid >> 3 <= 10 {
                Self::Ac3
            } else {
                Self::Eac3
            }),
            _ => None,
        }
    }

    /// File extension players take the type from.
    pub fn extension(self) -> &'static str {
        match self {
            Self::MpegTs => "ts",
            Self::Aac => "aac",
            Self::Mp3 => "mp3",
            Self::Ac3 => "ac3",
            Self::Eac3 => "ec3",
            Self::WebVtt => "vtt",
            Self::Mp4 => "mp4",
        }
    }

    pub fn mime(self, kind: HlsKind) -> &'static str {
        match self {
            Self::MpegTs => "video/mp2t",
            Self::Aac => "audio/aac",
            Self::Mp3 => "audio/mpeg",
            Self::Ac3 => "audio/ac3",
            Self::Eac3 => "audio/ec3",
            Self::WebVtt => "text/vtt; charset=utf-8",
            Self::Mp4 => match kind {
                HlsKind::Video => "video/mp4",
                HlsKind::Audio => "audio/mp4",
                HlsKind::Subtitles => "application/mp4",
            },
        }
    }
}

/// What follows the ID3v2 tags at the start (`None`: a tag goes on beyond the bytes at hand).
fn skip_id3(mut bytes: &[u8]) -> Option<&[u8]> {
    while let [b'I', b'D', b'3', _, _, flags, a, b, c, d, ..] = *bytes {
        let size = [a, b, c, d]
            .iter()
            .fold(0usize, |size, b| size << 7 | usize::from(b & 0x7f));
        let footer = if flags & 0x10 != 0 { 10 } else { 0 };
        bytes = bytes.get(10 + size + footer..)?;
    }
    Some(bytes)
}

// =============================================================================================
// Tags and attribute lists
// =============================================================================================

fn tag_attrs(line: &str) -> Vec<&str> {
    line.split_once(':')
        .map(|(_, attrs)| split_hls_attrs(attrs))
        .unwrap_or_default()
}

/// Split an HLS attribute list (`KEY=VAL,KEY2="a,b"`) while respecting quoted values.
fn split_hls_attrs(attrs: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_quotes = false;
    for (i, ch) in attrs.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            ',' if !in_quotes => {
                parts.push(&attrs[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= attrs.len() {
        parts.push(&attrs[start..]);
    }
    parts
}

fn hls_attr<'a>(attrs: &[&'a str], key: &str) -> Option<&'a str> {
    attrs.iter().find_map(|part| {
        let (k, v) = part.split_once('=')?;
        if k.trim().eq_ignore_ascii_case(key) {
            Some(v.trim().trim_matches('"'))
        } else {
            None
        }
    })
}

/// Replaces every `URI="…"` of a tag, or drops the tag when `resolve` refuses one.
fn rewrite_uri_attributes(
    tag: &str,
    resolve: &mut dyn FnMut(&str) -> Option<String>,
) -> Option<String> {
    let mut result = String::with_capacity(tag.len());
    let mut rest = tag;
    while let Some(idx) = rest.find("URI=\"") {
        let (before, after) = rest.split_at(idx + 5);
        result.push_str(before);
        let end = after.find('"')?;
        result.push_str(&resolve(&after[..end])?);
        result.push('"');
        rest = &after[end + 1..];
    }
    result.push_str(rest);
    Some(result)
}

fn set_hls_media_default(line: &str, is_default: bool) -> String {
    let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") else {
        return line.to_string();
    };
    let mut parts: Vec<String> = split_hls_attrs(rest)
        .into_iter()
        .map(str::to_string)
        .collect();
    let default_val = if is_default {
        "DEFAULT=YES"
    } else {
        "DEFAULT=NO"
    };
    let mut saw_default = false;
    let mut saw_autoselect = false;
    for part in &mut parts {
        if let Some((k, _)) = part.split_once('=') {
            if k.trim().eq_ignore_ascii_case("DEFAULT") {
                *part = default_val.to_string();
                saw_default = true;
            } else if k.trim().eq_ignore_ascii_case("AUTOSELECT") {
                if is_default {
                    *part = "AUTOSELECT=YES".to_string();
                }
                saw_autoselect = true;
            }
        }
    }
    if !saw_default {
        parts.push(default_val.to_string());
    }
    if is_default && !saw_autoselect {
        parts.push("AUTOSELECT=YES".to_string());
    }
    format!("#EXT-X-MEDIA:{}", parts.join(","))
}

struct HlsAudioEntry {
    line_idx: usize,
    lang: String,
    name: String,
    is_desc: bool,
    is_default: bool,
}

/// For multi-audio HLS master playlists that declare `LANGUAGE="..."`, promote
/// the best non-descriptive English audio rendition in each `GROUP-ID` to
/// `DEFAULT=YES` (and demote other renditions in that group to `DEFAULT=NO`).
fn prefer_english_hls_audio_defaults(lines: &mut [String]) {
    let mut groups: BTreeMap<String, Vec<HlsAudioEntry>> = BTreeMap::new();
    for (idx, line) in lines.iter().enumerate() {
        let Some(rest) = line.strip_prefix("#EXT-X-MEDIA:") else {
            continue;
        };
        let attrs = split_hls_attrs(rest);
        if !hls_attr(&attrs, "TYPE").is_some_and(|t| t.eq_ignore_ascii_case("AUDIO")) {
            continue;
        }
        let Some(group_id) = hls_attr(&attrs, "GROUP-ID").filter(|g| !g.is_empty()) else {
            continue;
        };
        let Some(lang) = hls_attr(&attrs, "LANGUAGE").filter(|l| !l.is_empty()) else {
            continue;
        };
        let name = hls_attr(&attrs, "NAME").unwrap_or_default().to_string();
        let characteristics = hls_attr(&attrs, "CHARACTERISTICS").unwrap_or_default();
        let is_desc = characteristics.contains("describes-video")
            || name.to_ascii_lowercase().contains("descriptive");
        let is_default = hls_attr(&attrs, "DEFAULT").is_some_and(|v| v.eq_ignore_ascii_case("YES"));
        groups
            .entry(group_id.to_string())
            .or_default()
            .push(HlsAudioEntry {
                line_idx: idx,
                lang: lang.to_string(),
                name,
                is_desc,
                is_default,
            });
    }

    for (_group_id, entries) in groups {
        if entries.len() < 2 {
            continue;
        }
        let winner = entries
            .iter()
            .filter(|e| is_english_lang(&e.lang) && !e.is_desc)
            .max_by_key(|e| {
                let lower = e.name.to_ascii_lowercase();
                let is_drc = lower.contains("stable volume") || lower.contains("drc");
                let is_orig = lower.contains("original");
                let is_auto = lower.contains("auto-dubbed");
                (
                    !is_drc,
                    is_orig,
                    !is_auto,
                    e.is_default,
                    std::cmp::Reverse(e.line_idx),
                )
            })
            .map(|e| e.line_idx);
        let Some(winner_idx) = winner else {
            continue;
        };
        for entry in entries {
            lines[entry.line_idx] =
                set_hls_media_default(&lines[entry.line_idx], entry.line_idx == winner_idx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const VARIANT: &str =
        "https://manifest.googlevideo.com/api/manifest/hls_variant/id/x/file/index.m3u8";
    const LIST: &str = "https://manifest.googlevideo.com/api/manifest/hls_playlist";
    const SEGMENT: &str = "https://rr1---sn-x.googlevideo.com/videoplayback/id/x/itag/270";

    fn url(raw: &str) -> Url {
        Url::parse(raw).unwrap()
    }

    fn media(sequence: u64, count: u64) -> HlsMedia {
        let mut body = format!("#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:5\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n");
        for n in sequence..sequence + count {
            body.push_str(&format!(
                "#EXTINF:5.0,\n{SEGMENT}/playlist/index.m3u8/sq/{n}/dur/5.000/file/seg.ts\n"
            ));
        }
        HlsMedia::parse(&body, &url(LIST)).unwrap()
    }

    #[test]
    fn master_refers_to_renditions_by_name_only() {
        let body = format!(
            "#EXTM3U\r\n#EXT-X-INDEPENDENT-SEGMENTS\n\
             #EXT-X-MEDIA:URI=\"{LIST}/itag/233/a.m3u8\",TYPE=AUDIO,GROUP-ID=\"233\",NAME=\"Default\",DEFAULT=YES\n\
             #EXT-X-MEDIA:URI=\"{LIST}/itag/234/a.m3u8\",TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"Default\",DEFAULT=YES\n\
             #EXT-X-MEDIA:URI=\"{LIST}/itag/387/v.m3u8\",TYPE=SUBTITLES,GROUP-ID=\"vtt\",LANGUAGE=\"en\",NAME=\"en\"\n\
             #EXT-X-STREAM-INF:BANDWIDTH=500,CODECS=\"avc1.4D4015,mp4a.40.5\",AUDIO=\"233\",SUBTITLES=\"vtt\"\n{LIST}/itag/229/v.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=600,CODECS=\"avc1.4D4015,mp4a.40.2\",AUDIO=\"234\",SUBTITLES=\"vtt\"\n{LIST}/itag/229/v.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=900,AUDIO=\"234\"\nrelative/itag/230/v.m3u8\n\
             #EXT-X-STREAM-INF:BANDWIDTH=9000\nhttps://evil.example/x.m3u8\n"
        );
        let master = HlsMaster::parse(&body, &url(VARIANT)).unwrap();
        assert!(!master.text.contains("googlevideo") && !master.text.contains("evil"));
        assert!(!master.text.contains('\r'));
        assert!(
            !master.text.contains("BANDWIDTH=9000"),
            "a refused variant takes its tag with it"
        );
        assert!(master.text.contains("#EXT-X-MEDIA:URI=\"233/index.m3u8\",TYPE=AUDIO,GROUP-ID=\"233\",NAME=\"Default\",DEFAULT=YES\n"));
        assert!(master
            .text
            .contains("SUBTITLES=\"vtt\"\n229/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=600"));
        let seen: Vec<_> = master
            .renditions
            .iter()
            .map(|r| (r.id.as_str(), r.kind, r.bandwidth, r.audio.as_deref()))
            .collect();
        assert_eq!(
            seen,
            [
                ("233", HlsKind::Audio, 0, None),
                ("234", HlsKind::Audio, 0, None),
                ("387-en-en", HlsKind::Subtitles, 0, None),
                ("229", HlsKind::Video, 600, Some("234")),
                ("230", HlsKind::Video, 900, Some("234")),
            ]
        );
        assert_eq!(
            master.rendition("230").unwrap().url.as_str(),
            "https://manifest.googlevideo.com/api/manifest/hls_variant/id/x/file/relative/itag/230/v.m3u8"
        );
        assert!(HlsMaster::parse("<html>", &url(VARIANT)).is_err());
    }

    #[test]
    fn multi_audio_promotes_english_and_keeps_every_track_apart() {
        let audio = |lang: &str, name: &str, dir: &str, extra: &str| {
            format!("#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"234\",NAME=\"{name}\",LANGUAGE=\"{lang}\",{extra}URI=\"{LIST}/itag/234/{dir}/index.m3u8\"\n")
        };
        let desc = "CHARACTERISTICS=\"public.accessibility.describes-video\",DEFAULT=NO,";
        let body = format!(
            "#EXTM3U\n{}{}{}{}#EXT-X-STREAM-INF:BANDWIDTH=1000,AUDIO=\"234\"\n{LIST}/itag/95/index.m3u8\n",
            audio("ar", "Arabic", "ar", "DEFAULT=YES,AUTOSELECT=YES,"),
            audio("en-US", "English, Original", "en", "DEFAULT=NO,AUTOSELECT=NO,"),
            audio("en-US", "English (descriptive)", "ed", desc),
            audio("en-US", "English (descriptive)", "e2", desc),
        );
        let master = HlsMaster::parse(&body, &url(VARIANT)).unwrap();
        let ids: Vec<_> = master.renditions.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(
            ids,
            [
                "234-ar-Arabic",
                "234-en_US-English__Original",
                "234-en_US-English__descriptive_",
                "234-en_US-English__descriptive_-2",
                "95",
            ]
        );
        let lines: Vec<_> = master
            .text
            .lines()
            .filter(|l| l.starts_with("#EXT-X-MEDIA:"))
            .collect();
        assert!(lines[0].contains("LANGUAGE=\"ar\"") && lines[0].contains("DEFAULT=NO"));
        assert!(lines[1].contains("DEFAULT=YES") && lines[1].contains("AUTOSELECT=YES"));
        assert!(lines[2].contains("DEFAULT=NO") && lines[3].contains("DEFAULT=NO"));
        assert_eq!(
            master.rendition("95").unwrap().audio.as_deref(),
            Some("234-en_US-English__Original"),
            "the promoted default, not the upstream one"
        );
    }

    #[test]
    fn media_playlist_keeps_every_tag_and_names_segments_by_number() {
        let body = format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-PROGRAM-DATE-TIME:2026-12-24T05:56:39.307+00:00\n\
             #EXTINF:5.0,\n{SEGMENT}/sq/100/file/seg.ts\n\
             #EXT-X-DATERANGE:ID=\"ad\",START-DATE=\"2026-12-24T05:57:39Z\",DURATION=60.0\n\
             #EXT-X-DISCONTINUITY\n#EXTINF:3.2,\n{SEGMENT}/sq/101/file/seg.ts\n\
             #EXTINF:5.0,\nhttps://rr1---sn-x.googlevideo.com.evil.example/seg.ts\n\
             #EXTINF:5.0,\n{SEGMENT}/sq/103/file/seg.ts\n#EXT-X-ENDLIST\n"
        );
        let list = HlsMedia::parse(&body, &url(LIST)).unwrap();
        assert_eq!(
            list.render("aac"),
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:6\n#EXT-X-MEDIA-SEQUENCE:100\n\
             #EXT-X-DISCONTINUITY-SEQUENCE:7\n#EXT-X-PROGRAM-DATE-TIME:2026-12-24T05:56:39.307+00:00\n\
             #EXTINF:5.0,\n100.aac\n\
             #EXT-X-DATERANGE:ID=\"ad\",START-DATE=\"2026-12-24T05:57:39Z\",DURATION=60.0\n\
             #EXT-X-DISCONTINUITY\n#EXTINF:3.2,\n101.aac\n\
             #EXTINF:5.0,\n#EXT-X-GAP\n102.aac\n\
             #EXTINF:5.0,\n103.aac\n#EXT-X-ENDLIST\n"
        );
        assert!(list.ended);
        assert_eq!(list.target, Duration::from_secs(6));
        assert_eq!(list.start_sequence(), Some(100), "a recording starts at 0");
        let at = |n| list.segment_url(n);
        assert_eq!(at(101), Some(format!("{SEGMENT}/sq/101/file/seg.ts")));
        assert_eq!(at(102), None, "a refused segment is a gap, not a shift");
        assert_eq!(at(103), Some(format!("{SEGMENT}/sq/103/file/seg.ts")));
        assert_eq!((at(99), at(104)), (None, None));
    }

    #[test]
    fn a_full_live_window_is_small_and_resolvable() {
        let list = media(5_042_023, 720);
        let text = list.render("ts");
        assert!(text.len() < 20_000, "{} bytes", text.len());
        assert!(list
            .segments
            .iter()
            .all(|s| s.url.as_ref().unwrap().len() < 40));
        assert_eq!(list.start_sequence(), Some(5_042_740));
        assert_eq!(list.next_sequence(), 5_042_743);
        assert!(list
            .segment_url(5_042_742)
            .unwrap()
            .contains("/sq/5042742/"));
        assert_eq!(media(3, 1).start_sequence(), Some(3));
        assert_eq!(media(3, 0).start_sequence(), None);
    }

    #[test]
    fn initialisation_sections_and_keys_get_stable_names() {
        let body = format!(
            "#EXTM3U\n#EXT-X-MAP:URI=\"{SEGMENT}/init\",BYTERANGE=\"700@0\"\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"{SEGMENT}/key\"\n\
             #EXT-X-KEY:METHOD=AES-128,URI=\"https://evil.example/key\"\n\
             #EXTINF:5.0,\n{SEGMENT}/sq/0\n#EXTINF:5.0,\n{SEGMENT}/sq/1\n"
        );
        let list = HlsMedia::parse(&body, &url(LIST)).unwrap();
        let text = list.render("mp4");
        assert!(!text.contains("http"), "{text}");
        let name = text.split('"').nth(1).unwrap();
        assert!(name.starts_with("init-") && name.ends_with(".mp4"));
        assert!(text.contains("BYTERANGE=\"700@0\""));
        assert_eq!(
            list.file_url(name),
            Some(format!("{SEGMENT}/init").as_str())
        );
        assert_eq!(list.file_url("init-0.mp4"), None);
        assert_eq!(text.matches("#EXT-X-KEY").count(), 1);
        assert_eq!(
            HlsMedia::parse(&body, &url(LIST)).unwrap().render("mp4"),
            text
        );
    }

    #[test]
    fn refreshes_keep_recently_dropped_segments_and_never_go_back() {
        let first = media(10, 20);
        let mut second = media(12, 20);
        second.remember_dropped(&first);
        assert_eq!(second.segment_url(11), first.segment_url(11));
        assert_eq!(second.segment_url(9), None);
        let mut third = media(25, 20);
        third.remember_dropped(&second);
        assert!((13..25).all(|n| third.segment_url(n) == second.segment_url(n)));
        assert_eq!(third.segment_url(12), None, "bounded");
        let mut same = media(25, 21);
        same.remember_dropped(&third);
        assert_eq!(same.dropped, third.dropped);

        assert!(first.is_behind(&second), "a slow replica");
        assert!(!second.is_behind(&first) && !first.is_behind(&first));
        assert!(!media(0, 3).is_behind(&second), "a restarted encoder");
    }

    #[test]
    fn segments_are_recognised_by_their_bytes() {
        let id3 = |size: u8, body: &[u8]| {
            let mut out = b"ID3\x04\0\0\0\0\0".to_vec();
            out.push(size);
            out.extend(vec![0u8; usize::from(size)]);
            out.extend_from_slice(body);
            out
        };
        let mut ts = vec![0u8; 400];
        ts[0] = 0x47;
        ts[188] = 0x47;
        ts[376] = 0x47;
        let sniff = HlsContainer::sniff;
        assert_eq!(sniff(&ts), Some(HlsContainer::MpegTs));
        ts[188] = 0;
        assert_eq!(sniff(&ts), None, "one 0x47 proves nothing");
        assert_eq!(
            sniff(&id3(63, &[0xff, 0xf1, 0x50, 0x80])),
            Some(HlsContainer::Aac)
        );
        assert_eq!(sniff(&[0xff, 0xf9, 0x50, 0x80]), Some(HlsContainer::Aac));
        assert_eq!(sniff(&id3(4, &[0xff, 0xfb, 0x90])), Some(HlsContainer::Mp3));
        assert_eq!(
            sniff(&[0x0b, 0x77, 0, 0, 0, 8 << 3]),
            Some(HlsContainer::Ac3)
        );
        assert_eq!(
            sniff(&[0x0b, 0x77, 0, 0, 0, 16 << 3]),
            Some(HlsContainer::Eac3)
        );
        assert_eq!(sniff(&id3(63, &[])[..40]), None, "still inside the tag");
        assert_eq!(
            sniff(b"WEBVTT\nX-TIMESTAMP-MAP=LOCAL:00:00.000,MPEGTS:1"),
            Some(HlsContainer::WebVtt)
        );
        assert_eq!(sniff(b"\0\0\0\x18ftypdash"), Some(HlsContainer::Mp4));
        assert_eq!(sniff(b"\0\0\0\x18moof\0\0"), Some(HlsContainer::Mp4));
        assert_eq!(sniff(b"<html>nope</html>"), None);
        assert_eq!(sniff(b""), None);
        assert_eq!(HlsContainer::Mp4.mime(HlsKind::Audio), "audio/mp4");
        assert_eq!(HlsContainer::Aac.mime(HlsKind::Audio), "audio/aac");
    }

    #[test]
    fn manifest_urls_carry_their_facts_in_the_path() {
        let u = url(&format!("{LIST}/expire/1798114787/id/abc.1/itag/234/x"));
        assert_eq!(manifest_url_value(&u, "itag"), Some("234"));
        assert_eq!(manifest_url_value(&u, "expire"), Some("1798114787"));
        assert_eq!(manifest_url_value(&u, "nope"), None);
    }
}
