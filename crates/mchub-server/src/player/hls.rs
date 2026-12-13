//! URL/path safety helpers, auth-parameter scrubbing, HLS `{*path}` allowlist matching,
//! and strict HLS playlist rewriting (`docs/NATIVE_PLAYER.md` §3 and §4.6).

pub const MAX_HLS_QUERY_BYTES: usize = 4 * 1024;

/// Sorted multiset of `(lowercased_percent_decoded_key, percent_decoded_value)` query entries,
/// excluding Jellyfin credential keys and server-pinned stream identifiers.
pub type CanonicalQuery = Vec<(String, String)>;

/// Variant playlist entry emitted by Jellyfin in `master.m3u8` and permitted for subsequent
/// media-playlist and VOD segment requests on the same handle.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AllowedHlsVariant {
    /// Playlist filename (`"main.m3u8"` or `"live.m3u8"`).
    pub playlist: String,
    /// Rewritten (auth-stripped) query string verbatim from `master.m3u8`.
    pub raw_query: String,
    /// Query string from `master.m3u8` with auth and pinned identifiers stripped verbatim.
    pub raw_stripped_query: String,
    /// True if the variant's own query already includes `runtimeTicks` or
    /// `actualSegmentLengthTicks`, disabling the prefix fast-path so duplicate timing params are
    /// always caught by the canonical path.
    pub has_timing_keys: bool,
    /// Canonicalized non-auth, non-pinned query parameters.
    pub query: CanonicalQuery,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsQueryError {
    BadRequest(&'static str),
    NotFound(&'static str),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HlsPathKind {
    Master,
    MediaPlaylist,
    Segment(&'static str),
    LiveSegment(&'static str),
}

impl HlsPathKind {
    pub fn is_playlist(self) -> bool {
        matches!(self, Self::Master | Self::MediaPlaylist)
    }

    pub fn forced_segment_mime(self) -> Option<&'static str> {
        match self {
            Self::Segment(mime) | Self::LiveSegment(mime) => Some(mime),
            Self::Master | Self::MediaPlaylist => None,
        }
    }
}

fn is_auth_query_key_ci(key: &str) -> bool {
    let k = key.trim();
    k.eq_ignore_ascii_case("apikey")
        || k.eq_ignore_ascii_case("api_key")
        || (k.len() >= 7 && k.as_bytes()[..7].eq_ignore_ascii_case(b"x-emby-"))
        || (k.len() >= 15 && k.as_bytes()[..15].eq_ignore_ascii_case(b"x-mediabrowser-"))
}

fn is_pinned_hls_query_key_ci(key: &str) -> bool {
    let k = key.trim();
    k.eq_ignore_ascii_case("deviceid")
        || k.eq_ignore_ascii_case("playsessionid")
        || k.eq_ignore_ascii_case("mediasourceid")
        || k.eq_ignore_ascii_case("livestreamid")
}

/// Returns true for query parameter names that may carry Jellyfin credentials.
pub fn is_auth_query_key(raw_key: &str) -> bool {
    if !raw_key.as_bytes().contains(&b'%') {
        return is_auth_query_key_ci(raw_key);
    }
    let decoded = urlencoding::decode(raw_key);
    is_auth_query_key_ci(decoded.as_deref().unwrap_or(raw_key))
}

fn is_auth_or_pinned_query_key(raw_key: &str) -> bool {
    if !raw_key.as_bytes().contains(&b'%') {
        return is_auth_query_key_ci(raw_key) || is_pinned_hls_query_key_ci(raw_key);
    }
    let decoded = urlencoding::decode(raw_key);
    let key = decoded.as_deref().unwrap_or(raw_key);
    is_auth_query_key_ci(key) || is_pinned_hls_query_key_ci(key)
}

/// Appends `raw_query` to `out` with Jellyfin authentication query parameters removed,
/// preserving the percent-encoding of all remaining parameters. Avoids allocations when no `%`
/// appears in keys and performs a single `push_str` when no auth keys or empty pairs are present.
pub fn strip_auth_query_into(raw_query: &str, out: &mut String) {
    if raw_query.is_empty() {
        return;
    }
    let mut needs_filter = false;
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            needs_filter = true;
            break;
        }
        let key = pair.split_once('=').map_or(pair, |(k, _)| k);
        if is_auth_query_key(key) {
            needs_filter = true;
            break;
        }
    }
    if !needs_filter {
        out.push_str(raw_query);
        return;
    }
    let mut first = true;
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let key = pair.split_once('=').map_or(pair, |(k, _)| k);
        if is_auth_query_key(key) {
            continue;
        }
        if !first {
            out.push('&');
        }
        out.push_str(pair);
        first = false;
    }
}

/// Removes Jellyfin authentication query parameters from a raw query string (without leading `?`),
/// preserving the percent-encoding of all remaining parameters.
pub fn strip_auth_query(raw_query: &str) -> String {
    let mut out = String::with_capacity(raw_query.len());
    strip_auth_query_into(raw_query, &mut out);
    out
}

fn strip_auth_and_pinned_query(raw_query: &str) -> String {
    let mut out = String::with_capacity(raw_query.len());
    let mut first = true;
    for pair in raw_query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let key = pair.split_once('=').map_or(pair, |(k, _)| k);
        if is_auth_or_pinned_query_key(key) {
            continue;
        }
        if !first {
            out.push('&');
        }
        out.push_str(pair);
        first = false;
    }
    out
}

/// Precomputes the authoritative pinned-identifier query suffix appended to upstream HLS requests
/// (`DeviceId=...&PlaySessionId=...&MediaSourceId=...[&LiveStreamId=...]`).
pub fn build_pinned_hls_query_suffix(
    device_id: &str,
    play_session_id: &str,
    media_source_id: &str,
    live_stream_id: Option<&str>,
) -> String {
    let mut out = String::with_capacity(
        64 + device_id.len()
            + play_session_id.len()
            + media_source_id.len()
            + live_stream_id.map_or(0, |s| 14 + s.len()),
    );
    out.push_str("DeviceId=");
    out.push_str(&urlencoding::encode(device_id));
    out.push_str("&PlaySessionId=");
    out.push_str(&urlencoding::encode(play_session_id));
    out.push_str("&MediaSourceId=");
    out.push_str(&urlencoding::encode(media_source_id));
    if let Some(lsid) = live_stream_id {
        out.push_str("&LiveStreamId=");
        out.push_str(&urlencoding::encode(lsid));
    }
    out
}

fn is_allowed_jf_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'/' | b'%' | b'-')
}

/// Validates a Jellyfin `MediaSourceId` path/query segment.
pub fn is_safe_msid_segment(msid: &str) -> bool {
    !msid.is_empty()
        && msid.len() <= 128
        && !msid.contains("..")
        && msid
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

fn is_jf_video_id_segment(s: &str) -> bool {
    (1..=64).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

fn ids_match_jf(segment: &str, expected: &str) -> bool {
    let mut a = segment
        .bytes()
        .filter(|&b| b != b'-')
        .map(|b| b.to_ascii_lowercase());
    let mut b = expected
        .bytes()
        .filter(|&b| b != b'-')
        .map(|b| b.to_ascii_lowercase());
    let (Some(first_a), Some(first_b)) = (a.next(), b.next()) else {
        return false;
    };
    first_a == first_b && a.eq(b)
}

fn contains_traversal_or_control(raw_path: &str, allow_leading_slash: bool) -> bool {
    let bytes = raw_path.as_bytes();
    if bytes.is_empty() || (!allow_leading_slash && bytes[0] == b'/') {
        return true;
    }
    let mut has_percent = false;
    let mut prev: u8 = 0;
    for (i, &b) in bytes.iter().enumerate() {
        if b == b':' || b == b'\\' || b == b' ' || b.is_ascii_control() {
            return true;
        }
        if (b == b'/' && prev == b'/') || (b == b'.' && prev == b'.') {
            return true;
        }
        if b == b'%' {
            has_percent = true;
            if bytes.get(i + 1) == Some(&b'2') && bytes.get(i + 2) == Some(&b'5') {
                return true;
            }
        }
        prev = b;
    }
    if !has_percent {
        return false;
    }
    if let Ok(decoded) = urlencoding::decode(raw_path) {
        let d = decoded.as_ref();
        if (!allow_leading_slash && d.starts_with('/'))
            || d.contains('\\')
            || d.contains('\0')
            || d.contains("..")
            || d.contains("//")
        {
            return true;
        }
    } else {
        return true;
    }
    false
}

/// Validates a Jellyfin-returned root-relative URL (`/path[?query]`) per §3.3 and returns
/// `(path, auth_stripped_query)`.
pub fn validate_jf_relative_path(raw: &str) -> Option<(String, String)> {
    if raw.contains('#') || raw.bytes().any(|b| b.is_ascii_control()) {
        return None;
    }
    let (path, raw_query) = match raw.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw, None),
    };
    if !path.starts_with('/') {
        return None;
    }
    if !path.bytes().all(is_allowed_jf_path_byte) {
        return None;
    }
    if contains_traversal_or_control(path, true) {
        return None;
    }
    let clean_query = raw_query.map(strip_auth_query).unwrap_or_default();
    Some((path.to_string(), clean_query))
}

/// Joins `(path, query)` back into a relative URL string.
pub fn join_path_and_query(path: &str, query: &str) -> String {
    if query.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{query}")
    }
}

/// Splits a validated Jellyfin `TranscodingUrl` into `(base_dir_with_slashes, master_path, query)`.
/// Accepts strictly `/videos/<id>/(master|main|live).m3u8` (3 segments, `videos` ASCII
/// case-insensitive, `<id>` matching `[A-Za-z0-9-]{1,64}`).
pub fn split_hls_transcoding_url(raw: &str) -> Option<(String, String, String)> {
    let (path, query) = validate_jf_relative_path(raw)?;
    let rest = path.strip_prefix('/')?;
    let mut segs = rest.split('/');
    let first = segs.next()?;
    let id = segs.next()?;
    let file = segs.next()?;
    if segs.next().is_some() {
        return None;
    }
    if !first.eq_ignore_ascii_case("videos") || !is_jf_video_id_segment(id) {
        return None;
    }
    if !matches!(file, "master.m3u8" | "main.m3u8" | "live.m3u8") {
        return None;
    }
    let base_path = format!("/{first}/{id}/");
    Some((base_path, path, query))
}

/// Validates a Jellyfin subtitle `DeliveryUrl`, allowing only
/// `/videos/<id>/<msid>/subtitles/<index>/...` (literals matched ASCII case-insensitively)
/// matching the handle's item id, media source id, and track index. Returns the auth-stripped
/// path and query on success.
pub fn validate_subtitle_delivery_url(
    raw: &str,
    item_id: &str,
    media_source_id: &str,
    index: i32,
) -> Option<String> {
    let (path, query) = validate_jf_relative_path(raw)?;
    let rest = path.strip_prefix('/')?;
    let mut segs = rest.split('/');
    let videos = segs.next()?;
    let id = segs.next()?;
    let msid = segs.next()?;
    let kind = segs.next()?;
    let idx = segs.next()?;
    if !videos.eq_ignore_ascii_case("videos")
        || !is_jf_video_id_segment(id)
        || !ids_match_jf(id, item_id)
        || !is_safe_msid_segment(msid)
        || !ids_match_jf(msid, media_source_id)
        || !kind.eq_ignore_ascii_case("subtitles")
        || idx != index.to_string()
    {
        return None;
    }
    let tail: Vec<&str> = segs.collect();
    if tail.is_empty() || tail.iter().any(|s| s.is_empty()) {
        return None;
    }
    Some(join_path_and_query(&path, &query))
}

/// Validates a Jellyfin attachment `DeliveryUrl`, allowing strictly
/// `/videos/<id>/<msid>/attachments/<index>` (literals matched ASCII case-insensitively)
/// matching the handle's item id, media source id, and attachment index. Returns the auth-stripped
/// path and query on success.
pub fn validate_attachment_delivery_url(
    raw: &str,
    item_id: &str,
    media_source_id: &str,
    index: i32,
) -> Option<String> {
    let (path, query) = validate_jf_relative_path(raw)?;
    let rest = path.strip_prefix('/')?;
    let mut segs = rest.split('/');
    let videos = segs.next()?;
    let id = segs.next()?;
    let msid = segs.next()?;
    let kind = segs.next()?;
    let idx = segs.next()?;
    if segs.next().is_some() {
        return None;
    }
    if !videos.eq_ignore_ascii_case("videos")
        || !is_jf_video_id_segment(id)
        || !ids_match_jf(id, item_id)
        || !is_safe_msid_segment(msid)
        || !ids_match_jf(msid, media_source_id)
        || !kind.eq_ignore_ascii_case("attachments")
        || idx != index.to_string()
    {
        return None;
    }
    Some(join_path_and_query(&path, &query))
}

/// Extracts `TranscodeReasons` entries from a raw `TranscodingUrl` query string.
pub fn extract_transcode_reasons(raw_query: &str) -> Vec<String> {
    let mut reasons = Vec::new();
    for pair in raw_query.split('&') {
        let Some((k, v)) = pair.split_once('=') else {
            continue;
        };
        if !k.eq_ignore_ascii_case("TranscodeReasons") {
            continue;
        }
        let decoded = urlencoding::decode(v);
        let text = decoded.as_deref().unwrap_or(v);
        for part in text.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() && !reasons.iter().any(|r| r == trimmed) {
                reasons.push(trimmed.to_string());
            }
        }
    }
    reasons
}

fn is_ident_segment(s: &str, max_len: usize) -> bool {
    !s.is_empty()
        && s.len() <= max_len
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

fn is_vod_segment_number(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    (1..=7).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Validates the wildcard `{*path}` of `GET /api/hub/media/{item_id}/stream/{handle}/hls/{*path}`.
pub fn validate_hls_subpath(path: &str) -> Option<HlsPathKind> {
    match path {
        "master.m3u8" => return Some(HlsPathKind::Master),
        "main.m3u8" | "live.m3u8" => return Some(HlsPathKind::MediaPlaylist),
        _ => {}
    }

    let mut parts = path.split('/');
    let first = parts.next()?;
    let second = parts.next()?;
    let third = parts.next()?;
    if parts.next().is_some() {
        return None;
    }

    let (stem, ext) = third.rsplit_once('.')?;
    match first {
        "hls1" => {
            if !is_ident_segment(second, 64) || !is_vod_segment_number(stem) {
                return None;
            }
            let mime = match ext {
                "mp4" | "m4s" => "video/mp4",
                "ts" => "video/mp2t",
                "aac" => "audio/aac",
                "mp3" => "audio/mpeg",
                "vtt" => "text/vtt",
                _ => return None,
            };
            Some(HlsPathKind::Segment(mime))
        }
        "hls" => {
            if !is_ident_segment(second, 64) || !is_ident_segment(stem, 128) {
                return None;
            }
            let mime = match ext {
                "mp4" | "m4s" => "video/mp4",
                "ts" => "video/mp2t",
                "aac" => "audio/aac",
                _ => return None,
            };
            Some(HlsPathKind::LiveSegment(mime))
        }
        _ => None,
    }
}

fn is_allowed_hls_query_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'.' | b'_' | b'~' | b'%' | b'&' | b'=' | b',' | b'+' | b'-'
        )
}

fn is_valid_ticks_param(val: &str) -> bool {
    let digits = val.strip_prefix('-').unwrap_or(val);
    (1..=19).contains(&digits.len()) && digits.bytes().all(|b| b.is_ascii_digit())
}

fn decode_query_part(raw: &str) -> Result<std::borrow::Cow<'_, str>, ()> {
    if !raw.as_bytes().contains(&b'%') {
        Ok(std::borrow::Cow::Borrowed(raw))
    } else {
        urlencoding::decode(raw).map_err(|_| ())
    }
}

/// Canonicalizes an HLS query string into a sorted multiset of `(lowercased_key, value)` pairs
/// after percent-decoding, dropping auth keys and server-pinned identifiers (`DeviceId`,
/// `PlaySessionId`, `MediaSourceId`, `LiveStreamId`).
pub fn canonicalize_variant_query(raw_query: &str) -> Result<CanonicalQuery, &'static str> {
    let mut canonical = Vec::new();
    for pair in raw_query.split('&').filter(|p| !p.is_empty()) {
        let (raw_k, raw_v) = pair.split_once('=').unwrap_or((pair, ""));
        let decoded_k =
            decode_query_part(raw_k).map_err(|_| "Invalid percent-encoding in HLS query key")?;
        let trimmed_k = decoded_k.trim();
        if is_auth_query_key_ci(trimmed_k) || is_pinned_hls_query_key_ci(trimmed_k) {
            continue;
        }
        let decoded_v =
            decode_query_part(raw_v).map_err(|_| "Invalid percent-encoding in HLS query value")?;
        canonical.push((trimmed_k.to_ascii_lowercase(), decoded_v.into_owned()));
    }
    canonical.sort();
    Ok(canonical)
}

/// Extracts canonicalized `main.m3u8` and `live.m3u8` variant lines from a rewritten master
/// playlist so subsequent non-master requests can be matched against Jellyfin-issued parameters.
pub fn extract_hls_variants(rewritten_master: &str) -> Vec<AllowedHlsVariant> {
    let mut variants: Vec<AllowedHlsVariant> = Vec::new();
    for raw_line in rewritten_master.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (path, raw_query) = line.split_once('?').unwrap_or((line, ""));
        if !matches!(path, "main.m3u8" | "live.m3u8") {
            continue;
        }
        let Ok(query) = canonicalize_variant_query(raw_query) else {
            continue;
        };
        if variants
            .iter()
            .any(|v| v.playlist == path && v.query == query)
        {
            continue;
        }
        let has_timing_keys = query
            .iter()
            .any(|(k, _)| k == "runtimeticks" || k == "actualsegmentlengthticks");
        let raw_stripped_query = strip_auth_and_pinned_query(raw_query);
        variants.push(AllowedHlsVariant {
            playlist: path.to_string(),
            raw_query: raw_query.to_string(),
            raw_stripped_query,
            has_timing_keys,
            query,
        });
    }
    variants
}

enum TimingTailStatus {
    Valid,
    InvalidTiming,
    Fallback,
}

fn validate_segment_timing_tail(tail: &str) -> TimingTailStatus {
    let mut seen_runtime_ticks = false;
    let mut seen_segment_len_ticks = false;
    for pair in tail.split('&') {
        if pair.is_empty() {
            return TimingTailStatus::Fallback;
        }
        let Some((k, val)) = pair.split_once('=') else {
            return TimingTailStatus::Fallback;
        };
        if k.as_bytes().contains(&b'%') || val.as_bytes().contains(&b'%') {
            return TimingTailStatus::Fallback;
        }
        if k.eq_ignore_ascii_case("runtimeticks") {
            if seen_runtime_ticks || !is_valid_ticks_param(val) {
                return TimingTailStatus::InvalidTiming;
            }
            seen_runtime_ticks = true;
        } else if k.eq_ignore_ascii_case("actualsegmentlengthticks") {
            if seen_segment_len_ticks || !is_valid_ticks_param(val) {
                return TimingTailStatus::InvalidTiming;
            }
            seen_segment_len_ticks = true;
        } else {
            return TimingTailStatus::Fallback;
        }
    }
    TimingTailStatus::Valid
}

fn join_stripped_and_pinned(
    stripped: &str,
    timing_tail: Option<&str>,
    pinned_suffix: &str,
) -> String {
    let extra_tail = timing_tail.filter(|t| !t.is_empty());
    let cap = stripped.len() + extra_tail.map_or(0, |t| t.len() + 1) + pinned_suffix.len() + 2;
    let mut out = String::with_capacity(cap);
    if !stripped.is_empty() {
        out.push_str(stripped);
    }
    if let Some(tail) = extra_tail {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(tail);
    }
    if !pinned_suffix.is_empty() {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(pinned_suffix);
    }
    out
}

#[derive(Eq)]
enum StackLowerKey {
    Stack([u8; 64], u8),
    Heap(String),
}

impl StackLowerKey {
    fn from_str(s: &str) -> Self {
        if s.len() <= 64 {
            let mut buf = [0u8; 64];
            for (dst, &src) in buf.iter_mut().zip(s.as_bytes()) {
                *dst = src.to_ascii_lowercase();
            }
            Self::Stack(buf, s.len() as u8)
        } else {
            Self::Heap(s.to_ascii_lowercase())
        }
    }

    fn as_str(&self) -> &str {
        match self {
            Self::Stack(buf, len) => std::str::from_utf8(&buf[..usize::from(*len)]).unwrap_or(""),
            Self::Heap(s) => s.as_str(),
        }
    }
}

impl PartialEq for StackLowerKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

impl PartialOrd for StackLowerKey {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for StackLowerKey {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

fn canonical_matches(
    variant_query: &[(String, String)],
    candidate: &[(StackLowerKey, std::borrow::Cow<'_, str>)],
) -> bool {
    variant_query.len() == candidate.len()
        && variant_query
            .iter()
            .zip(candidate.iter())
            .all(|((vk, vv), (ck, cv))| vk == ck.as_str() && vv == cv.as_ref())
}

/// Fast-path variant of [`sanitize_hls_client_query`] reusing a handle's precomputed
/// `pinned_suffix`.
pub fn sanitize_hls_client_query_with_suffix(
    kind: HlsPathKind,
    subpath: &str,
    raw_query: Option<&str>,
    allowed_variants: Option<&[AllowedHlsVariant]>,
    pinned_suffix: &str,
) -> Result<String, HlsQueryError> {
    let raw = raw_query.unwrap_or("");
    if raw.len() > MAX_HLS_QUERY_BYTES {
        return Err(HlsQueryError::BadRequest(
            "HLS query string exceeds 4 KiB limit",
        ));
    }
    if !raw.bytes().all(is_allowed_hls_query_byte) {
        return Err(HlsQueryError::BadRequest(
            "HLS query string contains disallowed characters",
        ));
    }
    if matches!(kind, HlsPathKind::LiveSegment(_)) {
        return Ok(String::new());
    }
    let variants = allowed_variants
        .filter(|v| !v.is_empty())
        .ok_or(HlsQueryError::NotFound("HLS variant not found"))?;

    // Zero-sort fast path: matches Jellyfin's verbatim master variant query (or stripped query),
    // plus optional validated `runtimeTicks`/`actualSegmentLengthTicks` tail on VOD segments.
    match kind {
        HlsPathKind::MediaPlaylist => {
            if let Some(v) = variants.iter().find(|v| {
                v.playlist == subpath && (raw == v.raw_query || raw == v.raw_stripped_query)
            }) {
                return Ok(join_stripped_and_pinned(
                    &v.raw_stripped_query,
                    None,
                    pinned_suffix,
                ));
            }
        }
        HlsPathKind::Segment(_) => {
            for v in variants {
                if v.has_timing_keys {
                    continue;
                }
                for prefix in [v.raw_query.as_str(), v.raw_stripped_query.as_str()] {
                    if raw == prefix {
                        return Ok(join_stripped_and_pinned(
                            &v.raw_stripped_query,
                            None,
                            pinned_suffix,
                        ));
                    }
                    if !prefix.is_empty()
                        && raw.starts_with(prefix)
                        && raw.as_bytes().get(prefix.len()) == Some(&b'&')
                    {
                        let tail = &raw[prefix.len() + 1..];
                        match validate_segment_timing_tail(tail) {
                            TimingTailStatus::Valid => {
                                return Ok(join_stripped_and_pinned(
                                    &v.raw_stripped_query,
                                    Some(tail),
                                    pinned_suffix,
                                ));
                            }
                            TimingTailStatus::InvalidTiming => {
                                return Err(HlsQueryError::NotFound(
                                    "Invalid HLS segment timing query",
                                ));
                            }
                            TimingTailStatus::Fallback => {}
                        }
                    }
                }
            }
        }
        HlsPathKind::Master | HlsPathKind::LiveSegment(_) => {}
    }

    // Canonical fallback for reordered parameters, percent-encoded keys, or stripped spoofed keys.
    let is_vod_segment = matches!(kind, HlsPathKind::Segment(_));
    let mut seen_runtime_ticks = false;
    let mut seen_segment_len_ticks = false;
    let mut canonical: Vec<(StackLowerKey, std::borrow::Cow<'_, str>)> = Vec::with_capacity(24);
    let mut forwarded: Vec<&str> = Vec::with_capacity(24);
    let mut forwarded_bytes: usize = 0;

    for pair in raw.split('&').filter(|p| !p.is_empty()) {
        let (raw_k, opt_v) = match pair.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (pair, None),
        };
        let decoded_k = decode_query_part(raw_k).map_err(|_| {
            HlsQueryError::BadRequest("HLS query string contains invalid percent-encoding")
        })?;
        let trimmed_k = decoded_k.trim();
        if is_auth_query_key_ci(trimmed_k) || is_pinned_hls_query_key_ci(trimmed_k) {
            continue;
        }
        let decoded_v = decode_query_part(opt_v.unwrap_or("")).map_err(|_| {
            HlsQueryError::BadRequest("HLS query string contains invalid percent-encoding")
        })?;
        if is_vod_segment && trimmed_k.eq_ignore_ascii_case("runtimeticks") {
            if seen_runtime_ticks || opt_v.is_none() || !is_valid_ticks_param(&decoded_v) {
                return Err(HlsQueryError::NotFound("Invalid HLS segment timing query"));
            }
            seen_runtime_ticks = true;
            forwarded.push(pair);
            forwarded_bytes += pair.len() + 1;
            continue;
        }
        if is_vod_segment && trimmed_k.eq_ignore_ascii_case("actualsegmentlengthticks") {
            if seen_segment_len_ticks || opt_v.is_none() || !is_valid_ticks_param(&decoded_v) {
                return Err(HlsQueryError::NotFound("Invalid HLS segment timing query"));
            }
            seen_segment_len_ticks = true;
            forwarded.push(pair);
            forwarded_bytes += pair.len() + 1;
            continue;
        }
        canonical.push((StackLowerKey::from_str(trimmed_k), decoded_v));
        forwarded.push(pair);
        forwarded_bytes += pair.len() + 1;
    }

    canonical.sort();
    let matched = match kind {
        HlsPathKind::MediaPlaylist => variants
            .iter()
            .any(|v| v.playlist == subpath && canonical_matches(&v.query, &canonical)),
        HlsPathKind::Segment(_) => variants
            .iter()
            .any(|v| canonical_matches(&v.query, &canonical)),
        HlsPathKind::Master | HlsPathKind::LiveSegment(_) => false,
    };
    if !matched {
        return Err(HlsQueryError::NotFound("HLS variant not found"));
    }

    let mut out = String::with_capacity(forwarded_bytes + pinned_suffix.len());
    for pair in forwarded {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(pair);
    }
    if !pinned_suffix.is_empty() {
        if !out.is_empty() {
            out.push('&');
        }
        out.push_str(pinned_suffix);
    }
    Ok(out)
}

/// Validates and sanitizes a client-supplied HLS query string for non-master paths:
/// - rejects queries exceeding 4 KiB or containing bytes outside `[A-Za-z0-9._~%&=,+-]`;
/// - ignores any client query for live segments (`HlsPathKind::LiveSegment`), forwarding none;
/// - strips auth query keys and server-pinned keys (`DeviceId`, `PlaySessionId`, `MediaSourceId`,
///   `LiveStreamId`);
/// - requires `main.m3u8`/`live.m3u8` canonical parameters to match a variant recorded from the
///   handle's `master.m3u8` for that exact playlist name;
/// - for `hls1/...` VOD segments, allows `runtimeTicks` and `actualSegmentLengthTicks` at most
///   once each (matching `-?[0-9]{1,19}`) and requires the canonical remainder to match a recorded
///   variant;
/// - appends authoritative pinned values for `DeviceId`, `PlaySessionId`, `MediaSourceId`, and
///   (only when set on the handle) `LiveStreamId`.
#[allow(clippy::too_many_arguments)]
pub fn sanitize_hls_client_query(
    kind: HlsPathKind,
    subpath: &str,
    raw_query: Option<&str>,
    allowed_variants: Option<&[AllowedHlsVariant]>,
    device_id: &str,
    play_session_id: &str,
    media_source_id: &str,
    live_stream_id: Option<&str>,
) -> Result<String, HlsQueryError> {
    let pinned_suffix =
        build_pinned_hls_query_suffix(device_id, play_session_id, media_source_id, live_stream_id);
    sanitize_hls_client_query_with_suffix(
        kind,
        subpath,
        raw_query,
        allowed_variants,
        &pinned_suffix,
    )
}

fn sanitize_playlist_uri_into(raw_uri: &str, out: &mut String) -> Result<(), &'static str> {
    if raw_uri.is_empty() || raw_uri.as_bytes().contains(&b'#') {
        return Err("Invalid playlist URI");
    }
    let (path, raw_query) = match raw_uri.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_uri, None),
    };
    if contains_traversal_or_control(path, false) {
        return Err("Playlist URI must be a safe relative path");
    }
    out.push_str(path);
    if let Some(q) = raw_query {
        if q.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err("Playlist URI query contains invalid characters");
        }
        let len_before = out.len();
        out.push('?');
        strip_auth_query_into(q, out);
        if out.len() == len_before + 1 {
            out.truncate(len_before);
        }
    }
    Ok(())
}

fn check_key_tag_method(attrs: &str) -> Result<(), &'static str> {
    let mut method: Option<&str> = None;
    let mut rest = attrs;
    while !rest.is_empty() {
        rest = rest.trim_start_matches(|c: char| c == ',' || c.is_ascii_whitespace());
        if rest.is_empty() {
            break;
        }
        let Some((name, after_eq)) = rest.split_once('=') else {
            return Err("Malformed EXT-X-KEY attribute list");
        };
        let (val, next) = if let Some(quoted) = after_eq.strip_prefix('"') {
            let Some(end) = quoted.find('"') else {
                return Err("Unterminated quoted attribute in EXT-X-KEY");
            };
            (&quoted[..end], &quoted[end + 1..])
        } else {
            match after_eq.find(',') {
                Some(idx) => (&after_eq[..idx], &after_eq[idx + 1..]),
                None => (after_eq, ""),
            }
        };
        if name.trim().eq_ignore_ascii_case("METHOD") {
            method = Some(val.trim());
        }
        rest = next;
    }
    match method {
        Some(m) if m.eq_ignore_ascii_case("NONE") => Ok(()),
        _ => Err("Encrypted HLS playlists are not supported"),
    }
}

fn is_uri_attribute_name(name: &[u8]) -> bool {
    (name.len() >= 3 && name[name.len() - 3..].eq_ignore_ascii_case(b"URI"))
        || name.eq_ignore_ascii_case(b"X-ASSET-LIST")
}

/// Rewrites every quoted URI-bearing attribute (any attribute whose ASCII name ends with `URI`,
/// plus `X-ASSET-LIST`) inside an `#EXT-...` tag line directly into `out` using byte-safe
/// boundary scanning (UTF-8 multi-byte sequences have high bit set so ASCII scans never split them).
fn rewrite_tag_uri_attributes_into(line: &str, out: &mut String) -> Result<(), &'static str> {
    let Some(colon_idx) = line.find(':') else {
        out.push_str(line);
        return Ok(());
    };
    let bytes = line.as_bytes();
    let mut copy_start = 0usize;
    let mut pos = colon_idx + 1;
    let mut in_quotes = false;

    while pos < bytes.len() {
        let b = bytes[pos];
        if in_quotes {
            if b == b'"' {
                in_quotes = false;
            }
            pos += 1;
            continue;
        }
        if b == b'"' {
            in_quotes = true;
            pos += 1;
            continue;
        }
        let at_attr_boundary =
            pos == colon_idx + 1 || matches!(bytes[pos - 1], b',' | b' ' | b'\t');
        if at_attr_boundary && (b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_')) {
            let mut name_end = pos + 1;
            while name_end < bytes.len()
                && (bytes[name_end].is_ascii_alphanumeric()
                    || matches!(bytes[name_end], b'-' | b'_'))
            {
                name_end += 1;
            }
            if is_uri_attribute_name(&bytes[pos..name_end]) {
                let mut eq = name_end;
                while matches!(bytes.get(eq), Some(b' ' | b'\t')) {
                    eq += 1;
                }
                if bytes.get(eq) == Some(&b'=') {
                    let mut quote = eq + 1;
                    while matches!(bytes.get(quote), Some(b' ' | b'\t')) {
                        quote += 1;
                    }
                    if bytes.get(quote) == Some(&b'"') {
                        let uri_start = quote + 1;
                        let Some(rel_end) = line[uri_start..].find('"') else {
                            return Err("Unterminated URI attribute in HLS playlist");
                        };
                        let raw_uri = &line[uri_start..uri_start + rel_end];
                        out.push_str(&line[copy_start..uri_start]);
                        sanitize_playlist_uri_into(raw_uri, out)?;
                        out.push('"');
                        pos = uri_start + rel_end + 1;
                        copy_start = pos;
                        continue;
                    }
                }
            }
            pos = name_end;
            continue;
        }
        pos += 1;
    }

    if in_quotes {
        return Err("Unterminated quoted attribute in HLS playlist");
    }
    out.push_str(&line[copy_start..]);
    Ok(())
}

fn matches_hls_tag_ci(line: &str, tag: &[u8]) -> bool {
    let b = line.as_bytes();
    b.len() >= tag.len()
        && b[..tag.len()].eq_ignore_ascii_case(tag)
        && (b.len() == tag.len() || b[tag.len()] == b':')
}

fn is_dropped_hls_tag(line: &str) -> bool {
    const DROPPED: [&[u8]; 4] = [
        b"#EXT-X-IMAGE-STREAM-INF",
        b"#EXT-X-I-FRAME-STREAM-INF",
        b"#EXT-X-CONTENT-STEERING",
        b"#EXT-X-DATERANGE",
    ];
    DROPPED.iter().any(|tag| matches_hls_tag_ci(line, tag))
}

/// Validates and rewrites an HLS playlist according to `docs/NATIVE_PLAYER.md` §4.6:
/// - Drops `#EXT-X-IMAGE-STREAM-INF` (Jellyfin 12.4 embeds `ApiKey` here even with header auth),
///   `#EXT-X-I-FRAME-STREAM-INF`, `#EXT-X-CONTENT-STEERING`, and `#EXT-X-DATERANGE`.
/// - Rejects `#EXT-X-KEY` and `#EXT-X-SESSION-KEY` unless `METHOD=NONE`.
/// - Ensures every URI line and quoted URI-bearing attribute (`*URI="..."`, `X-ASSET-LIST="..."`)
///   is strictly relative (no leading `/`, no scheme, no `..`, no `\`, no `%25`) and strips auth
///   query keys.
pub fn rewrite_hls_playlist(raw: &str) -> Result<String, &'static str> {
    let mut out = String::with_capacity(raw.len() + 1);
    let mut line_count = 0usize;
    for raw_line in raw.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.as_bytes()[0] == b'#' {
            if is_dropped_hls_tag(trimmed) {
                continue;
            }
            if matches_hls_tag_ci(trimmed, b"#EXT-X-KEY")
                || matches_hls_tag_ci(trimmed, b"#EXT-X-SESSION-KEY")
            {
                let Some(idx) = trimmed.find(':') else {
                    return Err("Encrypted HLS playlists are not supported");
                };
                check_key_tag_method(&trimmed[idx + 1..])?;
            }
            if !trimmed.as_bytes().contains(&b'"') {
                out.push_str(trimmed);
            } else {
                rewrite_tag_uri_attributes_into(trimmed, &mut out)?;
            }
            out.push('\n');
            line_count += 1;
        } else {
            sanitize_playlist_uri_into(trimmed, &mut out)?;
            out.push('\n');
            line_count += 1;
        }
    }
    if line_count == 0 {
        return Err("Empty HLS playlist");
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_auth_keys_case_insensitively() {
        let q = "DeviceId=dev&ApiKey=secret1&api_key=secret2&X-Emby-Token=secret3&X-MediaBrowser-Token=secret4&VideoCodec=h264";
        assert_eq!(strip_auth_query(q), "DeviceId=dev&VideoCodec=h264");
    }

    #[test]
    fn rewrites_master_dropping_image_stream_inf_and_stripping_tokens() {
        let input = concat!(
            "#EXTM3U\n",
            "#EXT-X-STREAM-INF:BANDWIDTH=1000\n",
            "main.m3u8?DeviceId=d1&ApiKey=leak123&X-Emby-Authorization=bad&PlaySessionId=ps1\n",
            "#EXT-X-IMAGE-STREAM-INF:BANDWIDTH=100,URI=\"Trickplay/320/tiles.m3u8?ApiKey=leak123\"\n",
            "#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=200,URI=\"iframe.m3u8?ApiKey=leak123\"\n",
            "#EXT-X-MAP:URI=\"hls1/main/-1.mp4?api_key=leak456&runtimeTicks=0\"\n",
        );
        let rewritten = rewrite_hls_playlist(input).unwrap();
        assert!(!rewritten.contains("leak"));
        assert!(!rewritten.contains("ApiKey"));
        assert!(!rewritten.contains("api_key"));
        assert!(!rewritten.contains("X-Emby-"));
        assert!(!rewritten.contains("EXT-X-IMAGE-STREAM-INF"));
        assert!(!rewritten.contains("EXT-X-I-FRAME-STREAM-INF"));
        assert!(rewritten.contains("main.m3u8?DeviceId=d1&PlaySessionId=ps1\n"));
        assert!(rewritten.contains("#EXT-X-MAP:URI=\"hls1/main/-1.mp4?runtimeTicks=0\"\n"));
    }

    #[test]
    fn rewrites_live_playlist_with_bare_segment_paths() {
        let input = concat!(
            "#EXTM3U\n",
            "#EXT-X-VERSION:7\n",
            "#EXT-X-PLAYLIST-TYPE:EVENT\n",
            "#EXT-X-MAP:URI=\"hls/d7c9977d/d7c9977d-1.mp4\"\n",
            "#EXTINF:4.0,\n",
            "hls/d7c9977d/d7c9977d0.mp4\n",
        );
        let rewritten = rewrite_hls_playlist(input).unwrap();
        assert_eq!(rewritten, input);
    }

    #[test]
    fn rejects_absolute_root_relative_traversal_and_encrypted_playlists() {
        assert!(rewrite_hls_playlist("#EXTM3U\nhttps://evil.example/a.ts\n").is_err());
        assert!(rewrite_hls_playlist("#EXTM3U\n/absolute/a.ts\n").is_err());
        assert!(rewrite_hls_playlist("#EXTM3U\n../escape/a.ts\n").is_err());
        assert!(rewrite_hls_playlist("#EXTM3U\nhls1/%2e%2e/a.ts\n").is_err());
        assert!(
            rewrite_hls_playlist("#EXTM3U\n#EXT-X-MAP:URI=\"http://evil/init.mp4\"\n").is_err()
        );
        assert!(
            rewrite_hls_playlist("#EXTM3U\n#EXT-X-KEY:METHOD=AES-128,URI=\"k.key\"\n").is_err()
        );
        assert!(rewrite_hls_playlist("#EXTM3U\n#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES\n").is_err());
        assert!(rewrite_hls_playlist("#EXTM3U\n#EXT-X-KEY:METHOD=NONE\nhls1/main/0.mp4\n").is_ok());
    }

    #[test]
    fn hls_subpath_allowlist_matches_spec() {
        assert_eq!(
            validate_hls_subpath("master.m3u8"),
            Some(HlsPathKind::Master)
        );
        assert_eq!(
            validate_hls_subpath("main.m3u8"),
            Some(HlsPathKind::MediaPlaylist)
        );
        assert_eq!(
            validate_hls_subpath("live.m3u8"),
            Some(HlsPathKind::MediaPlaylist)
        );
        assert_eq!(
            validate_hls_subpath("hls1/main/-1.mp4"),
            Some(HlsPathKind::Segment("video/mp4"))
        );
        assert_eq!(
            validate_hls_subpath("hls1/main/1234567.m4s"),
            Some(HlsPathKind::Segment("video/mp4"))
        );
        assert_eq!(
            validate_hls_subpath("hls1/audio_0/0.aac"),
            Some(HlsPathKind::Segment("audio/aac"))
        );
        assert_eq!(
            validate_hls_subpath("hls/d7c9977dab5ad5d7/d7c9977dab5ad5d7-1.mp4"),
            Some(HlsPathKind::LiveSegment("video/mp4"))
        );
        // Rejections
        assert_eq!(validate_hls_subpath("tiles.m3u8"), None);
        assert_eq!(validate_hls_subpath("Trickplay/320/tiles.m3u8"), None);
        assert_eq!(validate_hls_subpath("hls1/main/12345678.mp4"), None);
        assert_eq!(validate_hls_subpath("hls1/main/abc.mp4"), None);
        assert_eq!(validate_hls_subpath("hls1/main/0.mkv"), None);
        assert_eq!(validate_hls_subpath("hls/dir/file.vtt"), None);
        assert_eq!(validate_hls_subpath("../master.m3u8"), None);
        assert_eq!(validate_hls_subpath("/master.m3u8"), None);
        assert_eq!(validate_hls_subpath("hls1/main/sub/0.mp4"), None);
    }

    #[test]
    fn client_query_sanitizer_enforces_variants_and_pins_identifiers() {
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nmain.m3u8?DeviceId=d0&PlaySessionId=p0&MediaSourceId=m0&VideoCodec=h264&VideoBitrate=5000000\n";
        let variants = extract_hls_variants(master);
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].playlist, "main.m3u8");

        let out = sanitize_hls_client_query(
            HlsPathKind::MediaPlaylist,
            "main.m3u8",
            Some("DeviceId=spoof&playSessionId=spoof&MediaSourceId=spoof&LiveStreamId=foreign&ApiKey=secret&VideoCodec=h264&VideoBitrate=5000000"),
            Some(&variants),
            "real-dev",
            "real-ps",
            "real-ms",
            Some("real-live"),
        )
        .unwrap();
        assert_eq!(
            out,
            "VideoCodec=h264&VideoBitrate=5000000&DeviceId=real-dev&PlaySessionId=real-ps&MediaSourceId=real-ms&LiveStreamId=real-live"
        );

        // VOD handle drops foreign LiveStreamId without appending one.
        let vod_out = sanitize_hls_client_query(
            HlsPathKind::MediaPlaylist,
            "main.m3u8",
            Some("VideoCodec=h264&VideoBitrate=5000000&LiveStreamId=foreign"),
            Some(&variants),
            "real-dev",
            "real-ps",
            "real-ms",
            None,
        )
        .unwrap();
        assert!(!vod_out.contains("LiveStreamId"));
        assert!(vod_out.contains("MediaSourceId=real-ms"));

        // Wrong playlist name, missing variants, or tampered bitrate return NotFound.
        assert_eq!(
            sanitize_hls_client_query(
                HlsPathKind::MediaPlaylist,
                "live.m3u8",
                Some("VideoCodec=h264&VideoBitrate=5000000"),
                Some(&variants),
                "d",
                "p",
                "m",
                None,
            ),
            Err(HlsQueryError::NotFound("HLS variant not found"))
        );
        assert!(matches!(
            sanitize_hls_client_query(
                HlsPathKind::MediaPlaylist,
                "main.m3u8",
                Some("VideoCodec=h264&VideoBitrate=5000000"),
                None,
                "d",
                "p",
                "m",
                None,
            ),
            Err(HlsQueryError::NotFound(_))
        ));
        assert!(matches!(
            sanitize_hls_client_query(
                HlsPathKind::MediaPlaylist,
                "main.m3u8",
                Some("VideoCodec=h264&VideoBitrate=999999999"),
                Some(&variants),
                "d",
                "p",
                "m",
                None,
            ),
            Err(HlsQueryError::NotFound(_))
        ));

        // VOD segments allow runtimeTicks and actualSegmentLengthTicks at most once each.
        let seg_ok = sanitize_hls_client_query(
            HlsPathKind::Segment("video/mp4"),
            "hls1/main/0.mp4",
            Some("VideoCodec=h264&VideoBitrate=5000000&runtimeTicks=-10&actualSegmentLengthTicks=60000000"),
            Some(&variants),
            "d",
            "p",
            "m",
            None,
        )
        .unwrap();
        assert!(seg_ok.contains("runtimeTicks=-10"));
        assert!(seg_ok.contains("actualSegmentLengthTicks=60000000"));
        assert!(matches!(
            sanitize_hls_client_query(
                HlsPathKind::Segment("video/mp4"),
                "hls1/main/0.mp4",
                Some("VideoCodec=h264&VideoBitrate=5000000&runtimeTicks=0&runtimeTicks=1"),
                Some(&variants),
                "d",
                "p",
                "m",
                None,
            ),
            Err(HlsQueryError::NotFound(_))
        ));
        assert!(matches!(
            sanitize_hls_client_query(
                HlsPathKind::Segment("video/mp4"),
                "hls1/main/0.mp4",
                Some("VideoCodec=h264&VideoBitrate=5000000&runtimeTicks=abc"),
                Some(&variants),
                "d",
                "p",
                "m",
                None,
            ),
            Err(HlsQueryError::NotFound(_))
        ));
        assert!(matches!(
            sanitize_hls_client_query(
                HlsPathKind::Segment("video/mp4"),
                "hls1/main/0.mp4",
                Some("VideoCodec=h264&VideoBitrate=5000000&runtimeTicks=12345678901234567890"),
                Some(&variants),
                "d",
                "p",
                "m",
                None,
            ),
            Err(HlsQueryError::NotFound(_))
        ));

        // Live segments ignore any client query and emit empty upstream query.
        assert_eq!(
            sanitize_hls_client_query(
                HlsPathKind::LiveSegment("video/mp4"),
                "hls/dir/seg0.mp4",
                Some("VideoBitrate=999&LiveStreamId=foreign"),
                None,
                "real-dev",
                "real-ps",
                "real-ms",
                Some("real-live"),
            )
            .unwrap(),
            ""
        );

        assert!(matches!(
            sanitize_hls_client_query(
                HlsPathKind::MediaPlaylist,
                "main.m3u8",
                Some("a=b;c=d"),
                Some(&variants),
                "d",
                "p",
                "m",
                None,
            ),
            Err(HlsQueryError::BadRequest(_))
        ));
        let oversized = "a=".to_string() + &"x".repeat(MAX_HLS_QUERY_BYTES);
        assert!(matches!(
            sanitize_hls_client_query(
                HlsPathKind::MediaPlaylist,
                "main.m3u8",
                Some(&oversized),
                Some(&variants),
                "d",
                "p",
                "m",
                None,
            ),
            Err(HlsQueryError::BadRequest(_))
        ));
    }

    #[test]
    fn rewrite_tag_uri_handles_multibyte_utf8_without_panicking() {
        for line in [
            "#EXTINF:6.0,ab😀",
            "#EXT-X-STREAM-INF:BANDWIDTH=1,X=ééé",
            "#EXT-X-MEDIA:TYPE=AUDIO,bcdeé=\"1\"",
        ] {
            let input = format!("#EXTM3U\n{line}\nhls1/main/0.mp4\n");
            let rewritten = rewrite_hls_playlist(&input).unwrap();
            assert!(rewritten.contains(line), "line missing: {rewritten}");
        }
    }

    #[test]
    fn rewrite_drops_steering_and_daterange_and_sanitizes_extra_uri_attrs() {
        let input = concat!(
            "#EXTM3U\n",
            "#EXT-X-CONTENT-STEERING:SERVER-URI=\"https://evil.example/steer.json\"\n",
            "#EXT-X-DATERANGE:ID=\"ad\",X-ASSET-URI=\"https://evil.example/ad.m3u8\",X-ASSET-LIST=\"https://evil.example/list.json\"\n",
            "#EXT-X-CUSTOM:SERVER-URI=\"rel/steer.json?ApiKey=secret\",X-ASSET-URI=\"rel/a.m3u8?api_key=s2\",X-ASSET-LIST=\"rel/list.json?X-Emby-Token=s3\"\n",
            "hls1/main/0.mp4\n",
        );
        let rewritten = rewrite_hls_playlist(input).unwrap();
        assert!(!rewritten.contains("EXT-X-CONTENT-STEERING"));
        assert!(!rewritten.contains("EXT-X-DATERANGE"));
        assert!(!rewritten.contains("secret"));
        assert!(!rewritten.contains("api_key"));
        assert!(!rewritten.contains("X-Emby-Token"));
        assert!(rewritten.contains("SERVER-URI=\"rel/steer.json\""));
        assert!(rewritten.contains("X-ASSET-URI=\"rel/a.m3u8\""));
        assert!(rewritten.contains("X-ASSET-LIST=\"rel/list.json\""));

        assert!(rewrite_hls_playlist(
            "#EXTM3U\n#EXT-X-CUSTOM:X-ASSET-URI=\"https://evil.example/ad.m3u8\"\n"
        )
        .is_err());
        assert!(rewrite_hls_playlist(
            "#EXTM3U\n#EXT-X-CUSTOM:X-ASSET-LIST=\"https://evil.example/list.json\"\n"
        )
        .is_err());
        assert!(
            rewrite_hls_playlist("#EXTM3U\n#EXT-X-CUSTOM:SERVER-URI=\"/abs/steer.json\"\n")
                .is_err()
        );
    }

    #[test]
    fn constrains_upstream_jellyfin_urls_and_blocks_double_encoding() {
        assert_eq!(
            split_hls_transcoding_url(
                "/videos/6e453994-0daa-81ec-54ab-aabedf1762e3/master.m3u8?ApiKey=x&a=1"
            ),
            Some((
                "/videos/6e453994-0daa-81ec-54ab-aabedf1762e3/".into(),
                "/videos/6e453994-0daa-81ec-54ab-aabedf1762e3/master.m3u8".into(),
                "a=1".into(),
            ))
        );
        assert!(split_hls_transcoding_url("/Videos/abc123/live.m3u8").is_some());
        assert!(split_hls_transcoding_url("/master.m3u8").is_none());
        assert!(split_hls_transcoding_url("/System/Configuration/master.m3u8").is_none());
        assert!(split_hls_transcoding_url("/videos/abc/extra/master.m3u8").is_none());
        assert!(split_hls_transcoding_url("/videos/abc_underscore/master.m3u8").is_none());
        assert!(split_hls_transcoding_url("/videos/abc/other.m3u8").is_none());
        assert!(
            split_hls_transcoding_url(&format!("/videos/{}/master.m3u8", "a".repeat(65))).is_none()
        );

        let item = "6e4539940daa81ec54abaabedf1762e3";
        let msid = "6e4539940daa81ec54abaabedf1762e3";
        assert_eq!(
            validate_subtitle_delivery_url(
                "/Videos/6e453994-0daa-81ec-54ab-aabedf1762e3/6e4539940daa81ec54abaabedf1762e3/Subtitles/2/0/Stream.sup?ApiKey=tok",
                item,
                msid,
                2,
            ),
            Some("/Videos/6e453994-0daa-81ec-54ab-aabedf1762e3/6e4539940daa81ec54abaabedf1762e3/Subtitles/2/0/Stream.sup".into())
        );
        assert!(validate_subtitle_delivery_url("/System/Configuration", item, msid, 2).is_none());
        assert!(validate_subtitle_delivery_url(
            "/Videos/6e4539940daa81ec54abaabedf1762e3/6e4539940daa81ec54abaabedf1762e3/Subtitles/3/0/Stream.sup",
            item,
            msid,
            2,
        )
        .is_none());
        assert!(validate_subtitle_delivery_url(
            "/Videos/6e4539940daa81ec54abaabedf1762e3/other/Subtitles/2/0/Stream.sup",
            item,
            msid,
            2,
        )
        .is_none());
        assert!(validate_subtitle_delivery_url(
            "/Videos/6e4539940daa81ec54abaabedf1762e3/6e4539940daa81ec54abaabedf1762e3/Subtitles/2",
            item,
            msid,
            2,
        )
        .is_none());

        assert_eq!(
            validate_attachment_delivery_url(
                "/Videos/6e453994-0daa-81ec-54ab-aabedf1762e3/6e4539940daa81ec54abaabedf1762e3/Attachments/6",
                item,
                msid,
                6,
            ),
            Some("/Videos/6e453994-0daa-81ec-54ab-aabedf1762e3/6e4539940daa81ec54abaabedf1762e3/Attachments/6".into())
        );
        assert!(validate_attachment_delivery_url("/System/Configuration", item, msid, 6).is_none());
        assert!(validate_attachment_delivery_url(
            "/Videos/6e4539940daa81ec54abaabedf1762e3/6e4539940daa81ec54abaabedf1762e3/Attachments/6/extra",
            item,
            msid,
            6,
        )
        .is_none());
        assert!(validate_attachment_delivery_url(
            "/Videos/6e4539940daa81ec54abaabedf1762e3/6e4539940daa81ec54abaabedf1762e3/Attachments/7",
            item,
            msid,
            6,
        )
        .is_none());

        // Double encoding blocked via %25 rejection.
        assert!(validate_jf_relative_path("/Videos/a/%252e%252e/System/Configuration").is_none());
        assert!(rewrite_hls_playlist("#EXTM3U\nhls1/%252e%252e/0.mp4\n").is_err());
    }

    #[test]
    fn hls_fast_path_matches_real_jellyfin_vod_queries_and_rejects_tampering() {
        let raw_variant_q = "DeviceId=fixture-device&MediaSourceId=ms1&VideoCodec=h264&AudioCodec=aac&PlaySessionId=ps1&TranscodeReasons=ContainerNotSupported%2CAudioCodecNotSupported";
        let master =
            format!("#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nmain.m3u8?{raw_variant_q}\n");
        let variants = extract_hls_variants(&master);
        assert_eq!(variants.len(), 1);
        assert_eq!(variants[0].raw_query, raw_variant_q);
        assert_eq!(
            variants[0].raw_stripped_query,
            "VideoCodec=h264&AudioCodec=aac&TranscodeReasons=ContainerNotSupported%2CAudioCodecNotSupported"
        );
        let suffix = build_pinned_hls_query_suffix("real-dev", "real-ps", "real-ms", None);

        // Media playlist fast path (verbatim raw_query) replaces pinned identifiers.
        let pl_out = sanitize_hls_client_query_with_suffix(
            HlsPathKind::MediaPlaylist,
            "main.m3u8",
            Some(raw_variant_q),
            Some(&variants),
            &suffix,
        )
        .unwrap();
        assert_eq!(
            pl_out,
            "VideoCodec=h264&AudioCodec=aac&TranscodeReasons=ContainerNotSupported%2CAudioCodecNotSupported&DeviceId=real-dev&PlaySessionId=real-ps&MediaSourceId=real-ms"
        );

        // VOD segment fast path (verbatim prefix + timing params).
        let seg_q =
            format!("{raw_variant_q}&runtimeTicks=60000000&actualSegmentLengthTicks=60000000");
        let seg_out = sanitize_hls_client_query_with_suffix(
            HlsPathKind::Segment("video/mp4"),
            "hls1/main/1.mp4",
            Some(&seg_q),
            Some(&variants),
            &suffix,
        )
        .unwrap();
        assert_eq!(
            seg_out,
            "VideoCodec=h264&AudioCodec=aac&TranscodeReasons=ContainerNotSupported%2CAudioCodecNotSupported&runtimeTicks=60000000&actualSegmentLengthTicks=60000000&DeviceId=real-dev&PlaySessionId=real-ps&MediaSourceId=real-ms"
        );

        // Duplicate or invalid timing params on fast path still rejected as NotFound.
        let dup_q = format!("{raw_variant_q}&runtimeTicks=0&runtimeTicks=1");
        assert!(matches!(
            sanitize_hls_client_query_with_suffix(
                HlsPathKind::Segment("video/mp4"),
                "hls1/main/1.mp4",
                Some(&dup_q),
                Some(&variants),
                &suffix,
            ),
            Err(HlsQueryError::NotFound(_))
        ));
        let bad_q = format!("{raw_variant_q}&runtimeTicks=bad");
        assert!(matches!(
            sanitize_hls_client_query_with_suffix(
                HlsPathKind::Segment("video/mp4"),
                "hls1/main/1.mp4",
                Some(&bad_q),
                Some(&variants),
                &suffix,
            ),
            Err(HlsQueryError::NotFound(_))
        ));

        // Reordered parameters still succeed via canonical fallback and enforce pinning.
        let reordered = "AudioCodec=aac&VideoCodec=h264&DeviceId=spoof&TranscodeReasons=ContainerNotSupported,AudioCodecNotSupported&runtimeTicks=0";
        let fallback_out = sanitize_hls_client_query_with_suffix(
            HlsPathKind::Segment("video/mp4"),
            "hls1/main/0.mp4",
            Some(reordered),
            Some(&variants),
            &suffix,
        )
        .unwrap();
        assert!(!fallback_out.contains("spoof"));
        assert!(fallback_out.ends_with(&suffix));
    }
}
