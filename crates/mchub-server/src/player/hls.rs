//! URL/path safety helpers, auth-parameter scrubbing, HLS `{*path}` allowlist matching,
//! and strict HLS playlist rewriting (`docs/NATIVE_PLAYER.md` §3 and §4.6).

pub const MAX_HLS_QUERY_BYTES: usize = 4 * 1024;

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

/// Returns true for query parameter names that may carry Jellyfin credentials.
pub fn is_auth_query_key(raw_key: &str) -> bool {
    let decoded = urlencoding::decode(raw_key);
    let key = decoded.as_deref().unwrap_or(raw_key);
    let lower = key.trim().to_ascii_lowercase();
    lower == "apikey"
        || lower == "api_key"
        || lower.starts_with("x-emby-")
        || lower.starts_with("x-mediabrowser-")
}

/// Removes Jellyfin authentication query parameters from a raw query string (without leading `?`),
/// preserving the percent-encoding of all remaining parameters.
pub fn strip_auth_query(raw_query: &str) -> String {
    raw_query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair.split_once('=').map_or(*pair, |(k, _)| k);
            !is_auth_query_key(key)
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn is_allowed_jf_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'~' | b'/' | b'%' | b'-')
}

fn contains_traversal_or_control(raw_path: &str, allow_leading_slash: bool) -> bool {
    if raw_path.is_empty()
        || (!allow_leading_slash && raw_path.starts_with('/'))
        || raw_path.contains(':')
        || raw_path.contains("//")
        || raw_path.contains('\\')
        || raw_path.contains("..")
        || raw_path.bytes().any(|b| b.is_ascii_control() || b == b' ')
    {
        return true;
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
pub fn split_hls_transcoding_url(raw: &str) -> Option<(String, String, String)> {
    let (path, query) = validate_jf_relative_path(raw)?;
    let (dir_no_slash, file) = path.rsplit_once('/')?;
    if !matches!(file, "master.m3u8" | "main.m3u8" | "live.m3u8") {
        return None;
    }
    let base_path = if dir_no_slash.is_empty() {
        "/".to_string()
    } else {
        format!("{dir_no_slash}/")
    };
    Some((base_path, path, query))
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

/// Validates and sanitizes a client-supplied HLS query string for non-master paths:
/// - rejects queries exceeding 4 KiB or containing bytes outside `[A-Za-z0-9._~%&=,+-]`;
/// - leaves bare live segments (`HlsPathKind::LiveSegment` with empty query) query-free;
/// - strips auth query parameters;
/// - pins `DeviceId`, `PlaySessionId`, and (when present on the handle) `LiveStreamId`.
pub fn sanitize_hls_client_query(
    kind: HlsPathKind,
    raw_query: Option<&str>,
    device_id: &str,
    play_session_id: &str,
    live_stream_id: Option<&str>,
) -> Result<String, &'static str> {
    let raw = raw_query.unwrap_or("");
    if raw.len() > MAX_HLS_QUERY_BYTES {
        return Err("HLS query string exceeds 4 KiB limit");
    }
    if !raw.bytes().all(is_allowed_hls_query_byte) {
        return Err("HLS query string contains disallowed characters");
    }
    if matches!(kind, HlsPathKind::LiveSegment(_)) && raw.is_empty() {
        return Ok(String::new());
    }

    let mut pairs: Vec<String> = raw
        .split('&')
        .filter(|pair| !pair.is_empty())
        .filter(|pair| {
            let key = pair.split_once('=').map_or(*pair, |(k, _)| k);
            if is_auth_query_key(key) {
                return false;
            }
            let decoded = urlencoding::decode(key);
            let k = decoded.as_deref().unwrap_or(key).trim();
            !(k.eq_ignore_ascii_case("deviceId")
                || k.eq_ignore_ascii_case("playSessionId")
                || (live_stream_id.is_some() && k.eq_ignore_ascii_case("liveStreamId")))
        })
        .map(str::to_string)
        .collect();

    pairs.push(format!("DeviceId={}", urlencoding::encode(device_id)));
    pairs.push(format!(
        "PlaySessionId={}",
        urlencoding::encode(play_session_id)
    ));
    if let Some(lsid) = live_stream_id {
        pairs.push(format!("LiveStreamId={}", urlencoding::encode(lsid)));
    }
    Ok(pairs.join("&"))
}

fn sanitize_playlist_uri(raw_uri: &str) -> Result<String, &'static str> {
    if raw_uri.is_empty() || raw_uri.contains('#') {
        return Err("Invalid playlist URI");
    }
    let (path, raw_query) = match raw_uri.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (raw_uri, None),
    };
    if contains_traversal_or_control(path, false) {
        return Err("Playlist URI must be a safe relative path");
    }
    if let Some(q) = raw_query {
        if q.bytes().any(|b| b.is_ascii_control() || b == b' ') {
            return Err("Playlist URI query contains invalid characters");
        }
        let cleaned = strip_auth_query(q);
        Ok(join_path_and_query(path, &cleaned))
    } else {
        Ok(path.to_string())
    }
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

/// Rewrites every `URI="..."` quoted attribute inside an `#EXT-...` attribute tag line.
fn rewrite_tag_uri_attributes(line: &str) -> Result<String, &'static str> {
    let Some(colon_idx) = line.find(':') else {
        return Ok(line.to_string());
    };
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut pos = colon_idx + 1;
    out.push_str(&line[..pos]);

    let mut in_quotes = false;
    while pos < bytes.len() {
        let b = bytes[pos];
        if in_quotes {
            let ch = line[pos..].chars().next().ok_or("Invalid UTF-8")?;
            if ch == '"' {
                in_quotes = false;
            }
            out.push(ch);
            pos += ch.len_utf8();
            continue;
        }
        if b == b'"' {
            in_quotes = true;
            out.push('"');
            pos += 1;
            continue;
        }
        let at_attr_boundary =
            pos == colon_idx + 1 || matches!(bytes[pos - 1], b',' | b' ' | b'\t');
        if at_attr_boundary
            && line[pos..].len() >= 5
            && line[pos..pos + 5].eq_ignore_ascii_case("URI=\"")
        {
            let uri_start = pos + 5;
            let Some(rel_end) = line[uri_start..].find('"') else {
                return Err("Unterminated URI attribute in HLS playlist");
            };
            let raw_uri = &line[uri_start..uri_start + rel_end];
            let clean_uri = sanitize_playlist_uri(raw_uri)?;
            out.push_str(&line[pos..uri_start]);
            out.push_str(&clean_uri);
            out.push('"');
            pos = uri_start + rel_end + 1;
            continue;
        }
        // Preserve multi-byte UTF-8 characters safely.
        let ch = line[pos..].chars().next().ok_or("Invalid UTF-8")?;
        out.push(ch);
        pos += ch.len_utf8();
    }

    if in_quotes {
        return Err("Unterminated quoted attribute in HLS playlist");
    }
    Ok(out)
}

/// Validates and rewrites an HLS playlist according to `docs/NATIVE_PLAYER.md` §4.6:
/// - Drops `#EXT-X-IMAGE-STREAM-INF` (Jellyfin 12.4 embeds `ApiKey` here even with header auth)
///   and `#EXT-X-I-FRAME-STREAM-INF`.
/// - Rejects `#EXT-X-KEY` and `#EXT-X-SESSION-KEY` unless `METHOD=NONE`.
/// - Ensures every URI line and `URI="..."` attribute is strictly relative (no leading `/`,
///   no scheme, no `..`, no `\`) and strips auth query keys.
pub fn rewrite_hls_playlist(raw: &str) -> Result<String, &'static str> {
    let mut lines = Vec::new();
    for raw_line in raw.split('\n') {
        let line = raw_line.trim_end_matches('\r');
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('#') {
            let upper = trimmed.to_ascii_uppercase();
            if upper == "#EXT-X-IMAGE-STREAM-INF"
                || upper.starts_with("#EXT-X-IMAGE-STREAM-INF:")
                || upper == "#EXT-X-I-FRAME-STREAM-INF"
                || upper.starts_with("#EXT-X-I-FRAME-STREAM-INF:")
            {
                continue;
            }
            if upper == "#EXT-X-KEY" || upper == "#EXT-X-SESSION-KEY" {
                return Err("Encrypted HLS playlists are not supported");
            }
            if let Some(idx) = trimmed.find(':') {
                let tag = &upper[..idx];
                if tag == "#EXT-X-KEY" || tag == "#EXT-X-SESSION-KEY" {
                    check_key_tag_method(&trimmed[idx + 1..])?;
                }
            }
            lines.push(rewrite_tag_uri_attributes(trimmed)?);
        } else {
            lines.push(sanitize_playlist_uri(trimmed)?);
        }
    }
    if lines.is_empty() {
        return Err("Empty HLS playlist");
    }
    let mut out = lines.join("\n");
    out.push('\n');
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
    fn client_query_sanitizer_pins_device_and_session() {
        let out = sanitize_hls_client_query(
            HlsPathKind::MediaPlaylist,
            Some("DeviceId=spoof&playSessionId=spoof&ApiKey=secret&VideoCodec=h264"),
            "real-dev",
            "real-ps",
            Some("real-live"),
        )
        .unwrap();
        assert_eq!(
            out,
            "VideoCodec=h264&DeviceId=real-dev&PlaySessionId=real-ps&LiveStreamId=real-live"
        );
        assert_eq!(
            sanitize_hls_client_query(
                HlsPathKind::LiveSegment("video/mp4"),
                None,
                "real-dev",
                "real-ps",
                Some("real-live"),
            )
            .unwrap(),
            ""
        );
        assert!(sanitize_hls_client_query(
            HlsPathKind::MediaPlaylist,
            Some("a=b;c=d"),
            "d",
            "p",
            None
        )
        .is_err());
        let oversized = "a=".to_string() + &"x".repeat(MAX_HLS_QUERY_BYTES);
        assert!(sanitize_hls_client_query(
            HlsPathKind::MediaPlaylist,
            Some(&oversized),
            "d",
            "p",
            None
        )
        .is_err());
    }
}
