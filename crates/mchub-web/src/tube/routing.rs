//! URL routing for the native YouTube frontend.
//!
//! McHub serves its canonical Tube pages under `/youtube/*` and also accepts YouTube-shaped
//! paths (`/watch?v=`, `/shorts/{id}`, `/@handle`, `/channel/{id}`, `/playlist?list=`,
//! `/results?search_query=`, `/feed/*`) so pasted or redirected youtube.com links "just work".
//!
//! CRITICAL: Jellyfin's native player lives at `/watch/{item_id}`. [`is_youtube_path`] only
//! claims `/watch` when the path is exactly `/watch` AND the query has a `v=` parameter, so
//! `/watch/{item_id}` (with any query) always stays `Route::Watch`.

use mchub_models::text::strip_prefix_ci;
use mchub_models::{
    is_safe_tube_party_code, is_valid_yt_channel_id, is_valid_yt_handle, is_valid_yt_playlist_id,
    is_valid_yt_video_id,
};

use crate::api::encode_uri_component;

pub const TUBE_BASE_PATH: &str = "/youtube";
pub const DEFAULT_CHANNEL_TAB: &str = "videos";
pub const CHANNEL_TABS: [&str; 5] = ["videos", "shorts", "streams", "playlists", "about"];
const MAX_QUERY_CHARS: usize = 500;
const MAX_FILTER_CHARS: usize = 32;
const MAX_GROUP_ID_CHARS: usize = 64;

#[derive(PartialEq, Eq, Clone, Debug)]
pub enum TubeView {
    /// `/youtube`, `/youtube/feed`, `/feed/subscriptions` (`?group=` selects a channel group).
    Feed { group_id: Option<String> },
    /// `/youtube/for-you`, `/feed/recommended`.
    ForYou,
    /// `/youtube/channels`, `/youtube/subscriptions`, `/feed/channels`.
    Subscriptions,
    /// `/youtube/watch?v=`, `/watch?v=`, `/shorts/{id}` (`t`/`start`, `list`, `party`).
    Watch {
        video_id: String,
        start_secs: Option<u64>,
        playlist_id: Option<String>,
        party_code: Option<String>,
        is_short: bool,
    },
    /// `/youtube/search?q=&filter=`, `/results?search_query=`.
    Search { query: String, filter: String },
    /// `/youtube/channel/{id|@handle}[/{tab}]`, `/channel/{id}[/{tab}]`, `/@{handle}[/{tab}]`.
    Channel { id_or_handle: String, tab: String },
    /// `/youtube/playlist?list=`, `/playlist?list=`.
    Playlist { playlist_id: String },
    /// `/youtube/history`, `/feed/history`.
    History,
    /// `/youtube/playlists`, `/feed/playlists`, `/feed/library`.
    Playlists,
    /// `/youtube/settings`.
    Settings,
    /// `/youtube/import`: review of a pending subscription import.
    ImportReview,
    /// `/youtube/party/{code}`.
    Party { code: String },
    /// `/youtube?share_url=` / `?share_text=` (Android share target): resolve server-side.
    ShareResolve { raw_url: String },
}

impl TubeView {
    /// Canonical McHub `/youtube/*` href for this view (round-trips through
    /// [`parse_tube_view`]).
    pub fn to_href(&self) -> String {
        match self {
            Self::Feed { group_id: None } => TUBE_BASE_PATH.to_string(),
            Self::Feed {
                group_id: Some(group),
            } => format!("{TUBE_BASE_PATH}?group={}", encode_uri_component(group)),
            Self::ForYou => format!("{TUBE_BASE_PATH}/for-you"),
            Self::Subscriptions => format!("{TUBE_BASE_PATH}/channels"),
            Self::Watch {
                video_id,
                start_secs,
                playlist_id,
                party_code,
                is_short,
            } => {
                let mut href = if *is_short {
                    let mut href =
                        format!("{TUBE_BASE_PATH}/shorts/{}", encode_uri_component(video_id));
                    if let Some(t) = start_secs.filter(|t| *t > 0) {
                        href.push_str(&format!("?t={t}"));
                    }
                    href
                } else {
                    tube_watch_href(video_id, *start_secs, playlist_id.as_deref())
                };
                if let Some(code) = party_code {
                    href.push(if href.contains('?') { '&' } else { '?' });
                    href.push_str("party=");
                    href.push_str(&encode_uri_component(code));
                }
                href
            }
            Self::Search { query, filter } => tube_search_href(query, filter),
            Self::Channel { id_or_handle, tab } => {
                let base = tube_channel_href(id_or_handle);
                if tab.is_empty() || tab == DEFAULT_CHANNEL_TAB {
                    base
                } else {
                    format!("{base}/{}", encode_uri_component(tab))
                }
            }
            Self::Playlist { playlist_id } => tube_playlist_href(playlist_id),
            Self::History => format!("{TUBE_BASE_PATH}/history"),
            Self::Playlists => format!("{TUBE_BASE_PATH}/playlists"),
            Self::Settings => format!("{TUBE_BASE_PATH}/settings"),
            Self::ImportReview => format!("{TUBE_BASE_PATH}/import"),
            Self::Party { code } => {
                format!("{TUBE_BASE_PATH}/party/{}", encode_uri_component(code))
            }
            Self::ShareResolve { raw_url } => {
                format!(
                    "{TUBE_BASE_PATH}?share_url={}",
                    encode_uri_component(raw_url)
                )
            }
        }
    }

    /// Short document-title fragment.
    pub fn title(&self) -> &'static str {
        match self {
            Self::Feed { .. } => "Subscriptions",
            Self::ForYou => "For you",
            Self::Subscriptions => "Channels",
            Self::Watch { is_short: true, .. } => "Shorts",
            Self::Watch { .. } => "Watch",
            Self::Search { .. } => "Search",
            Self::Channel { .. } => "Channel",
            Self::Playlist { .. } => "Playlist",
            Self::History => "History",
            Self::Playlists => "Playlists",
            Self::Settings => "YouTube settings",
            Self::ImportReview => "Import subscriptions",
            Self::Party { .. } => "Watch party",
            Self::ShareResolve { .. } => "Opening link",
        }
    }
}

// ---------------------------------------------------------------------------
// URL plumbing
// ---------------------------------------------------------------------------

/// Decodes `%XX` escapes (and `+` as space in query components). Invalid escapes are kept
/// verbatim; invalid UTF-8 is replaced.
pub fn percent_decode(raw: &str, plus_as_space: bool) -> String {
    fn hex(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => match (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                (Some(h), Some(l)) => {
                    out.push((h << 4) | l);
                    i += 3;
                    continue;
                }
                _ => out.push(b'%'),
            },
            b'+' if plus_as_space => out.push(b' '),
            b => out.push(b),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Splits `path?query#fragment` into `(path, query, fragment)`.
fn split_url(raw: &str) -> (&str, &str, &str) {
    let (rest, fragment) = raw.split_once('#').unwrap_or((raw, ""));
    let (path, query) = rest.split_once('?').unwrap_or((rest, ""));
    (path, query, fragment)
}

/// `""` -> `/`, trailing slashes trimmed (`/youtube/` -> `/youtube`).
fn normalize_path(path: &str) -> &str {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        "/"
    } else {
        trimmed
    }
}

struct Query {
    pairs: Vec<(String, String)>,
}

impl Query {
    fn parse(raw: &str) -> Self {
        let pairs = raw
            .split('&')
            .filter(|p| !p.is_empty())
            .map(|p| {
                let (k, v) = p.split_once('=').unwrap_or((p, ""));
                (percent_decode(k, true), percent_decode(v, true))
            })
            .collect();
        Self { pairs }
    }

    /// First non-blank value for `key`, trimmed.
    fn get(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .filter(|(k, _)| k == key)
            .map(|(_, v)| v.trim())
            .find(|v| !v.is_empty())
    }
}

fn query_has_v_param(query: &str) -> bool {
    query.split('&').any(|p| p.starts_with("v="))
}

fn truncate_chars(raw: &str, max: usize) -> String {
    raw.chars().take(max).collect()
}

/// Parses YouTube start offsets: `90`, `90s`, `90.5`, `1m30s`, `1h2m3s`, `1:30`, `1:02:03`.
/// Zero or unparsable values yield `None`.
pub fn parse_start_secs(raw: &str) -> Option<u64> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    let secs = if s.contains(':') {
        let mut total: u64 = 0;
        let parts: Vec<&str> = s.split(':').collect();
        if parts.len() > 3 {
            return None;
        }
        for part in parts {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            total = total.checked_mul(60)?.checked_add(part.parse().ok()?)?;
        }
        total
    } else if s.bytes().any(|b| matches!(b, b'h' | b'm' | b's')) {
        let mut total: u64 = 0;
        let mut digits = String::new();
        for c in s.chars() {
            match c {
                '0'..='9' => digits.push(c),
                'h' | 'm' | 's' => {
                    if digits.is_empty() {
                        return None;
                    }
                    let n: u64 = digits.parse().ok()?;
                    let unit = match c {
                        'h' => 3600,
                        'm' => 60,
                        _ => 1,
                    };
                    total = total.checked_add(n.checked_mul(unit)?)?;
                    digits.clear();
                }
                _ => return None,
            }
        }
        if !digits.is_empty() {
            total = total.checked_add(digits.parse().ok()?)?;
        }
        total
    } else {
        let value: f64 = s.parse().ok()?;
        if !value.is_finite() || value < 0.0 {
            return None;
        }
        value.floor().min(u64::MAX as f64) as u64
    };
    (secs > 0).then_some(secs)
}

fn sanitize_group_id(raw: Option<&str>) -> Option<String> {
    raw.filter(|g| {
        g.len() <= MAX_GROUP_ID_CHARS
            && g.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    })
    .map(str::to_string)
}

fn sanitize_filter(raw: Option<&str>) -> String {
    raw.unwrap_or("")
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .take(MAX_FILTER_CHARS)
        .collect()
}

/// Maps a YouTube channel tab onto McHub's supported tabs (unknown -> `videos`).
pub fn normalize_channel_tab(raw: &str) -> String {
    let tab = raw.trim().to_ascii_lowercase();
    let tab = match tab.as_str() {
        "live" => "streams",
        other => other,
    };
    if CHANNEL_TABS.contains(&tab) {
        tab.to_string()
    } else {
        DEFAULT_CHANNEL_TAB.to_string()
    }
}

fn watch_view(video_id: &str, q: &Query, fragment: &str, is_short: bool) -> Option<TubeView> {
    if !is_valid_yt_video_id(video_id) {
        return None;
    }
    let fragment_t = fragment.strip_prefix("t=");
    let start_secs = q
        .get("t")
        .or_else(|| q.get("start"))
        .or(fragment_t)
        .and_then(parse_start_secs);
    let playlist_id = q
        .get("list")
        .filter(|l| is_valid_yt_playlist_id(l))
        .map(str::to_string);
    let party_code = q
        .get("party")
        .map(str::to_ascii_uppercase)
        .filter(|c| is_safe_tube_party_code(c));
    Some(TubeView::Watch {
        video_id: video_id.to_string(),
        start_secs,
        playlist_id,
        party_code,
        is_short,
    })
}

fn channel_view(id_or_handle: &str, tab: Option<&str>, q: &Query) -> Option<TubeView> {
    let valid = if id_or_handle.starts_with('@') {
        is_valid_yt_handle(id_or_handle)
    } else {
        is_valid_yt_channel_id(id_or_handle)
    };
    if !valid {
        return None;
    }
    let tab = tab.or_else(|| q.get("tab")).unwrap_or(DEFAULT_CHANNEL_TAB);
    Some(TubeView::Channel {
        id_or_handle: id_or_handle.to_string(),
        tab: normalize_channel_tab(tab),
    })
}

fn search_view(q: &Query) -> TubeView {
    let query = q
        .get("q")
        .or_else(|| q.get("search_query"))
        .map(|s| truncate_chars(s, MAX_QUERY_CHARS))
        .unwrap_or_default();
    TubeView::Search {
        query,
        filter: sanitize_filter(q.get("filter")),
    }
}

fn feed_view(q: &Query) -> TubeView {
    TubeView::Feed {
        group_id: sanitize_group_id(q.get("group")),
    }
}

/// `/youtube?share_url=..&share_text=..` (Android Web Share Target).
fn share_view(q: &Query) -> Option<TubeView> {
    let url = q.get("share_url");
    let text = q.get("share_text");
    if url.is_none() && text.is_none() {
        return None;
    }
    let found = [url, text]
        .into_iter()
        .flatten()
        .find_map(extract_youtube_url_from_text);
    Some(match found {
        Some(raw_url) => TubeView::ShareResolve { raw_url },
        // Nothing YouTube-shaped was shared: search for the shared text instead.
        None => TubeView::Search {
            query: truncate_chars(text.or(url).unwrap_or(""), MAX_QUERY_CHARS),
            filter: String::new(),
        },
    })
}

/// Shared matcher for YouTube-shaped segments. `prefixed` = path started with `/youtube`.
fn match_segments(segs: &[&str], prefixed: bool, q: &Query, fragment: &str) -> Option<TubeView> {
    match segs {
        [] if prefixed => Some(share_view(q).unwrap_or_else(|| feed_view(q))),
        [] => None,
        ["feed"] if prefixed => Some(feed_view(q)),
        ["feed", "channels"] => Some(TubeView::Subscriptions),
        ["feed", "recommended"] => Some(TubeView::ForYou),
        ["feed", "history"] => Some(TubeView::History),
        ["feed", "playlists"] | ["feed", "library"] => Some(TubeView::Playlists),
        ["feed", ..] => Some(feed_view(q)),
        ["watch"] => q.get("v").and_then(|v| watch_view(v, q, fragment, false)),
        ["shorts", id, ..] => watch_view(id, q, fragment, true),
        ["embed", id] | ["live", id] | ["v", id] => watch_view(id, q, fragment, false),
        ["search"] if prefixed => Some(search_view(q)),
        ["results"] => Some(search_view(q)),
        ["channel", id] => channel_view(id, None, q),
        ["channel", id, tab, ..] => channel_view(id, Some(tab), q),
        [handle] if handle.starts_with('@') => channel_view(handle, None, q),
        [handle, tab, ..] if handle.starts_with('@') => channel_view(handle, Some(tab), q),
        ["playlist"] => q
            .get("list")
            .filter(|l| is_valid_yt_playlist_id(l))
            .map(|l| TubeView::Playlist {
                playlist_id: l.to_string(),
            }),
        ["playlist", id] if prefixed && is_valid_yt_playlist_id(id) => Some(TubeView::Playlist {
            playlist_id: id.to_string(),
        }),
        ["channels"] | ["subscriptions"] if prefixed => Some(TubeView::Subscriptions),
        ["for-you"] if prefixed => Some(TubeView::ForYou),
        ["history"] if prefixed => Some(TubeView::History),
        ["playlists"] if prefixed => Some(TubeView::Playlists),
        ["settings"] if prefixed => Some(TubeView::Settings),
        ["import"] if prefixed => Some(TubeView::ImportReview),
        ["party", code] if prefixed => {
            let code = code.to_ascii_uppercase();
            is_safe_tube_party_code(&code).then_some(TubeView::Party { code })
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// `true` when `raw` (path + optional query) belongs to the YouTube frontend:
/// `/youtube`, `/youtube/*`, `/feed/*`, `/shorts/*`, `/@*`, `/channel/*`, `/playlist`,
/// `/results`, and `/watch` ONLY when the query has `v=`. Jellyfin's `/watch/{item_id}` is
/// never claimed.
pub fn is_youtube_path(raw: &str) -> bool {
    let (path, query, _) = split_url(raw);
    match normalize_path(path) {
        "/youtube" | "/playlist" | "/results" => true,
        "/watch" => query_has_v_param(query),
        p => {
            p.starts_with("/youtube/")
                || p.starts_with("/feed/")
                || p.starts_with("/shorts/")
                || p.starts_with("/channel/")
                || (p.starts_with("/@") && p.len() > 2)
        }
    }
}

/// Parses a path + query into a [`TubeView`]. Invalid ids fall back to the subscriptions feed.
pub fn parse_tube_view(raw_path_and_query: &str) -> TubeView {
    let (path, query, fragment) = split_url(raw_path_and_query.trim());
    let q = Query::parse(query);
    let decoded: Vec<String> = normalize_path(path)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s, false))
        .collect();
    let segs: Vec<&str> = decoded.iter().map(String::as_str).collect();
    let (prefixed, rest) = match segs.split_first() {
        Some((&"youtube", rest)) => (true, rest),
        _ => (false, segs.as_slice()),
    };
    match_segments(rest, prefixed, &q, fragment).unwrap_or(TubeView::Feed { group_id: None })
}

fn is_youtube_host(host: &str) -> bool {
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || host == "youtu.be"
        || host == "youtube-nocookie.com"
        || host.ends_with(".youtube-nocookie.com")
}

fn strip_scheme(raw: &str) -> &str {
    ["https://", "http://"]
        .into_iter()
        .find_map(|scheme| strip_prefix_ci(raw, scheme))
        .unwrap_or(raw)
}

fn youtube_url_in_token(token: &str) -> Option<String> {
    let lower = token.to_ascii_lowercase();
    let start = match lower.find("https://").or_else(|| lower.find("http://")) {
        Some(i) => i,
        None => {
            let marker = ["youtube.com/", "youtu.be/", "youtube-nocookie.com/"]
                .iter()
                .filter_map(|m| lower.find(m))
                .min()?;
            lower[..marker]
                .char_indices()
                .rev()
                .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '.' || *c == '-'))
                .map_or(0, |(i, c)| i + c.len_utf8())
        }
    };
    let without_scheme = strip_scheme(&token[start..]);
    let host_end = without_scheme
        .find(['/', '?', '#'])
        .unwrap_or(without_scheme.len());
    let host = without_scheme[..host_end].to_ascii_lowercase();
    let rest = &without_scheme[host_end..];
    if !is_youtube_host(&host) || rest.trim_start_matches('/').is_empty() {
        return None;
    }
    Some(format!("https://{host}{rest}"))
}

/// Finds the first youtube.com / youtu.be URL in free text (Android share sheets send e.g.
/// `"Check this out https://youtu.be/dQw4w9WgXcQ?si=x"`). Returns it with an `https://` scheme.
pub fn extract_youtube_url_from_text(text: &str) -> Option<String> {
    text.split(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '<' | '>' | '"' | '\'' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '\\' | '`'
            )
    })
    .map(|t| t.trim_end_matches(['.', ',', ';', ':', '!', '?']))
    .find_map(youtube_url_in_token)
}

/// Resolves a youtube.com / youtu.be URL to a [`TubeView`] locally, without a server round
/// trip. Returns `None` for URLs that need server resolution (`/c/name`, `/user/name`, ...).
pub fn youtube_url_to_view(url: &str) -> Option<TubeView> {
    let normalized = extract_youtube_url_from_text(url)?;
    let without_scheme = &normalized["https://".len()..];
    let host_end = without_scheme
        .find(['/', '?', '#'])
        .unwrap_or(without_scheme.len());
    let host = &without_scheme[..host_end];
    let (path, query, fragment) = split_url(&without_scheme[host_end..]);
    let q = Query::parse(query);
    let decoded: Vec<String> = normalize_path(path)
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s, false))
        .collect();
    let segs: Vec<&str> = decoded.iter().map(String::as_str).collect();
    if host == "youtu.be" {
        return segs
            .first()
            .and_then(|id| watch_view(id, &q, fragment, false));
    }
    if segs.first() == Some(&"youtube") {
        return None;
    }
    match_segments(&segs, false, &q, fragment)
}

/// `/youtube/watch?v={id}[&list={playlist}][&t={secs}]`.
pub fn tube_watch_href(
    video_id: &str,
    start_secs: Option<u64>,
    playlist_id: Option<&str>,
) -> String {
    let mut href = format!(
        "{TUBE_BASE_PATH}/watch?v={}",
        encode_uri_component(video_id)
    );
    if let Some(list) = playlist_id.filter(|l| !l.is_empty()) {
        href.push_str("&list=");
        href.push_str(&encode_uri_component(list));
    }
    if let Some(t) = start_secs.filter(|t| *t > 0) {
        href.push_str(&format!("&t={t}"));
    }
    href
}

/// `/youtube/channel/{UC…|@handle}` (valid ids/handles are left unescaped).
pub fn tube_channel_href(id_or_handle: &str) -> String {
    let seg = if is_valid_yt_channel_id(id_or_handle) || is_valid_yt_handle(id_or_handle) {
        id_or_handle.to_string()
    } else {
        encode_uri_component(id_or_handle)
    };
    format!("{TUBE_BASE_PATH}/channel/{seg}")
}

/// `/youtube/search?q={q}[&filter={filter}]`.
pub fn tube_search_href(q: &str, filter: &str) -> String {
    let mut href = format!("{TUBE_BASE_PATH}/search?q={}", encode_uri_component(q));
    if !filter.is_empty() {
        href.push_str("&filter=");
        href.push_str(&encode_uri_component(filter));
    }
    href
}

/// `/youtube/playlist?list={id}`.
pub fn tube_playlist_href(id: &str) -> String {
    format!(
        "{TUBE_BASE_PATH}/playlist?list={}",
        encode_uri_component(id)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const VID: &str = "dQw4w9WgXcQ";
    const CH: &str = "UC_x5XG1OV2P6uZZ5FSM9Ttw";
    const PL: &str = "PL590L5WQmH8dsxxjXuVgJ6";

    fn watch(id: &str) -> TubeView {
        TubeView::Watch {
            video_id: id.to_string(),
            start_secs: None,
            playlist_id: None,
            party_code: None,
            is_short: false,
        }
    }

    fn feed() -> TubeView {
        TubeView::Feed { group_id: None }
    }

    #[test]
    fn jellyfin_watch_paths_are_never_claimed() {
        for path in [
            "/watch/abc123",
            "/watch/abc123?t=754",
            "/watch/abc123?start=resume",
            "/watch/abc123?v=dQw4w9WgXcQ",
            "/watch/dQw4w9WgXcQ",
            "/watch/demo-movie-1",
            "/watch/",
            "/watch",
            "/watch?t=10",
            "/watch?xv=1",
            "/watch?vv=1",
            "/watching",
            "/watch-later",
        ] {
            assert!(
                !is_youtube_path(path),
                "{path} must stay a Jellyfin/McHub route"
            );
        }
    }

    #[test]
    fn youtube_watch_query_is_claimed() {
        assert!(is_youtube_path("/watch?v=dQw4w9WgXcQ"));
        assert!(is_youtube_path("/watch?feature=share&v=dQw4w9WgXcQ"));
        assert!(is_youtube_path("/watch/?v=dQw4w9WgXcQ"));
        assert!(is_youtube_path("/youtube/watch?v=dQw4w9WgXcQ"));
    }

    #[test]
    fn claims_all_youtube_shaped_paths() {
        for path in [
            "/youtube",
            "/youtube/",
            "/youtube/channels",
            "/youtube/channels/",
            "/youtube/subscriptions",
            "/youtube/subscriptions/",
            "/youtube/settings",
            "/youtube?share_url=https%3A%2F%2Fyoutu.be%2FdQw4w9WgXcQ",
            "/feed/subscriptions",
            "/feed/channels",
            "/feed/channels/",
            "/feed/history",
            "/shorts/dQw4w9WgXcQ",
            "/@mkbhd",
            "/@mkbhd/videos",
            "/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw",
            "/playlist?list=PL590L5WQmH8dsxxjXuVgJ6",
            "/results?search_query=rust",
        ] {
            assert!(is_youtube_path(path), "{path} should be a Tube path");
        }
        for path in [
            "/",
            "/youtubefoo",
            "/library",
            "/discuss",
            "/requests",
            "/feed",
            "/shorts",
            "/@",
            "/channels",
            "/playlists",
        ] {
            assert!(!is_youtube_path(path), "{path} should not be a Tube path");
        }
    }

    #[test]
    fn parses_watch_variants() {
        assert_eq!(parse_tube_view(&format!("/watch?v={VID}")), watch(VID));
        assert_eq!(
            parse_tube_view(&format!("/youtube/watch?v={VID}")),
            watch(VID)
        );
        assert_eq!(
            parse_tube_view(&format!(
                "/youtube/watch?v={VID}&t=1m30s&list={PL}&party=ab12cd"
            )),
            TubeView::Watch {
                video_id: VID.into(),
                start_secs: Some(90),
                playlist_id: Some(PL.into()),
                party_code: Some("AB12CD".into()),
                is_short: false,
            }
        );
        assert_eq!(
            parse_tube_view(&format!("/shorts/{VID}")),
            TubeView::Watch {
                video_id: VID.into(),
                start_secs: None,
                playlist_id: None,
                party_code: None,
                is_short: true,
            }
        );
        assert_eq!(
            parse_tube_view(&format!("/watch?v={VID}#t=42")),
            TubeView::Watch {
                video_id: VID.into(),
                start_secs: Some(42),
                playlist_id: None,
                party_code: None,
                is_short: false,
            }
        );
        // Invalid ids / list / party are dropped or fall back to the feed.
        assert_eq!(parse_tube_view("/watch?v=nope"), feed());
        assert_eq!(
            parse_tube_view(&format!("/watch?v={VID}&list=x&party=bad!")),
            watch(VID)
        );
    }

    #[test]
    fn parses_search_channel_playlist_and_pages() {
        assert_eq!(
            parse_tube_view("/results?search_query=rust+lang%21"),
            TubeView::Search {
                query: "rust lang!".into(),
                filter: String::new()
            }
        );
        assert_eq!(
            parse_tube_view("/youtube/search?q=caf%C3%A9&filter=Channel"),
            TubeView::Search {
                query: "café".into(),
                filter: "channel".into()
            }
        );
        assert_eq!(
            parse_tube_view(&format!("/channel/{CH}")),
            TubeView::Channel {
                id_or_handle: CH.into(),
                tab: "videos".into()
            }
        );
        assert_eq!(
            parse_tube_view("/@mkbhd/live"),
            TubeView::Channel {
                id_or_handle: "@mkbhd".into(),
                tab: "streams".into()
            }
        );
        assert_eq!(
            parse_tube_view("/youtube/channel/@mkbhd?tab=shorts"),
            TubeView::Channel {
                id_or_handle: "@mkbhd".into(),
                tab: "shorts".into()
            }
        );
        assert_eq!(
            parse_tube_view(&format!("/youtube/channel/{CH}/community")),
            TubeView::Channel {
                id_or_handle: CH.into(),
                tab: "videos".into()
            }
        );
        assert_eq!(parse_tube_view("/channel/not-an-id"), feed());
        assert_eq!(
            parse_tube_view(&format!("/playlist?list={PL}")),
            TubeView::Playlist {
                playlist_id: PL.into()
            }
        );
        assert_eq!(
            parse_tube_view(&format!("/youtube/playlist/{PL}")),
            TubeView::Playlist {
                playlist_id: PL.into()
            }
        );
        assert_eq!(parse_tube_view("/playlist?list=bad"), feed());
        assert_eq!(parse_tube_view("/feed/history"), TubeView::History);
        assert_eq!(parse_tube_view("/youtube/history"), TubeView::History);
        assert_eq!(parse_tube_view("/feed/playlists"), TubeView::Playlists);
        assert_eq!(parse_tube_view("/youtube/playlists/"), TubeView::Playlists);
        assert_eq!(parse_tube_view("/youtube/settings"), TubeView::Settings);
        assert_eq!(
            parse_tube_view("/youtube/party/xy12z9"),
            TubeView::Party {
                code: "XY12Z9".into()
            }
        );
        assert_eq!(parse_tube_view("/youtube/party/toolong1"), feed());
        assert_eq!(parse_tube_view("/youtube/unknown/page"), feed());
    }

    #[test]
    fn parses_feed_and_groups() {
        assert_eq!(parse_tube_view("/youtube"), feed());
        assert_eq!(parse_tube_view("/youtube/"), feed());
        assert_eq!(parse_tube_view("/feed/subscriptions"), feed());
        assert_eq!(
            parse_tube_view("/feed/subscriptions?group=g_123"),
            TubeView::Feed {
                group_id: Some("g_123".into())
            }
        );
        assert_eq!(
            parse_tube_view("/youtube?group=g1"),
            TubeView::Feed {
                group_id: Some("g1".into())
            }
        );
        assert_eq!(parse_tube_view("/youtube?group=%3Cscript%3E"), feed());
    }

    #[test]
    fn parses_share_target() {
        assert_eq!(
            parse_tube_view(
                "/youtube?share_text=Check%20this%20https%3A%2F%2Fyoutu.be%2FdQw4w9WgXcQ%3Fsi%3Dx"
            ),
            TubeView::ShareResolve {
                raw_url: "https://youtu.be/dQw4w9WgXcQ?si=x".into()
            }
        );
        assert_eq!(
            parse_tube_view(
                "/youtube?share_url=https%3A%2F%2Fwww.youtube.com%2Fwatch%3Fv%3DdQw4w9WgXcQ"
            ),
            TubeView::ShareResolve {
                raw_url: "https://www.youtube.com/watch?v=dQw4w9WgXcQ".into()
            }
        );
        assert_eq!(
            parse_tube_view("/youtube?share_text=lofi+beats"),
            TubeView::Search {
                query: "lofi beats".into(),
                filter: String::new()
            }
        );
    }

    #[test]
    fn searches_with_non_ascii_addresses_are_not_youtube_urls() {
        for query in [
            "http://été.fr",
            "https://пример.рф/видео",
            "été",
            "http://é",
        ] {
            assert_eq!(extract_youtube_url_from_text(query), None, "{query}");
        }
    }

    #[test]
    fn extracts_youtube_urls_from_share_text() {
        assert_eq!(
            extract_youtube_url_from_text("Watch this! https://youtu.be/dQw4w9WgXcQ?si=abc."),
            Some("https://youtu.be/dQw4w9WgXcQ?si=abc".into())
        );
        assert_eq!(
            extract_youtube_url_from_text("see m.youtube.com/watch?v=dQw4w9WgXcQ&t=10"),
            Some("https://m.youtube.com/watch?v=dQw4w9WgXcQ&t=10".into())
        );
        assert_eq!(
            extract_youtube_url_from_text("Song:HTTPS://Music.YouTube.com/watch?v=dQw4w9WgXcQ"),
            Some("https://music.youtube.com/watch?v=dQw4w9WgXcQ".into())
        );
        assert_eq!(
            extract_youtube_url_from_text("(https://www.youtube.com/@mkbhd)"),
            Some("https://www.youtube.com/@mkbhd".into())
        );
        assert_eq!(
            extract_youtube_url_from_text("https://notyoutube.com/watch?v=x"),
            None
        );
        assert_eq!(
            extract_youtube_url_from_text("https://evil.com/youtube.com/watch"),
            None
        );
        assert_eq!(extract_youtube_url_from_text("https://youtube.com/"), None);
        assert_eq!(extract_youtube_url_from_text("no links here"), None);
        assert_eq!(
            extract_youtube_url_from_text("ünïcode youtu.be/dQw4w9WgXcQ"),
            Some("https://youtu.be/dQw4w9WgXcQ".into())
        );
    }

    #[test]
    fn resolves_youtube_urls_locally() {
        assert_eq!(
            youtube_url_to_view(&format!("https://youtu.be/{VID}")),
            Some(watch(VID))
        );
        assert_eq!(
            youtube_url_to_view(&format!("https://www.youtube.com/watch?v={VID}&t=90s")),
            Some(TubeView::Watch {
                video_id: VID.into(),
                start_secs: Some(90),
                playlist_id: None,
                party_code: None,
                is_short: false,
            })
        );
        assert_eq!(
            youtube_url_to_view(&format!("https://www.youtube-nocookie.com/embed/{VID}")),
            Some(watch(VID))
        );
        assert_eq!(
            youtube_url_to_view("https://www.youtube.com/@mkbhd/shorts"),
            Some(TubeView::Channel {
                id_or_handle: "@mkbhd".into(),
                tab: "shorts".into()
            })
        );
        assert_eq!(
            youtube_url_to_view("https://www.youtube.com/c/SomeName"),
            None
        );
        assert_eq!(youtube_url_to_view("https://www.youtube.com/youtube"), None);
        assert_eq!(
            youtube_url_to_view("https://example.com/watch?v=dQw4w9WgXcQ"),
            None
        );
    }

    #[test]
    fn parses_start_offsets() {
        assert_eq!(parse_start_secs("90"), Some(90));
        assert_eq!(parse_start_secs("90s"), Some(90));
        assert_eq!(parse_start_secs("90.7"), Some(90));
        assert_eq!(parse_start_secs("1m30s"), Some(90));
        assert_eq!(parse_start_secs("1h2m3s"), Some(3723));
        assert_eq!(parse_start_secs("1h"), Some(3600));
        assert_eq!(parse_start_secs("1:30"), Some(90));
        assert_eq!(parse_start_secs("1:02:03"), Some(3723));
        assert_eq!(parse_start_secs("0"), None);
        assert_eq!(parse_start_secs("-5"), None);
        assert_eq!(parse_start_secs("abc"), None);
        assert_eq!(parse_start_secs("1x"), None);
        assert_eq!(parse_start_secs("1:2:3:4"), None);
        assert_eq!(parse_start_secs(""), None);
    }

    #[test]
    fn hrefs_are_canonical_and_round_trip() {
        assert_eq!(
            tube_watch_href(VID, None, None),
            format!("/youtube/watch?v={VID}")
        );
        assert_eq!(
            tube_watch_href(VID, Some(754), Some(PL)),
            format!("/youtube/watch?v={VID}&list={PL}&t=754")
        );
        assert_eq!(
            tube_watch_href(VID, Some(0), Some("")),
            format!("/youtube/watch?v={VID}")
        );
        assert_eq!(tube_channel_href("@mkbhd"), "/youtube/channel/@mkbhd");
        assert_eq!(tube_channel_href(CH), format!("/youtube/channel/{CH}"));
        assert_eq!(tube_channel_href("a b/c"), "/youtube/channel/a%20b%2Fc");
        assert_eq!(
            tube_search_href("rust & wasm", ""),
            "/youtube/search?q=rust%20%26%20wasm"
        );
        assert_eq!(
            tube_search_href("x", "video"),
            "/youtube/search?q=x&filter=video"
        );
        assert_eq!(
            tube_playlist_href(PL),
            format!("/youtube/playlist?list={PL}")
        );

        let views = vec![
            feed(),
            TubeView::Feed {
                group_id: Some("g-1".into()),
            },
            TubeView::ForYou,
            TubeView::Subscriptions,
            watch(VID),
            TubeView::Watch {
                video_id: VID.into(),
                start_secs: Some(42),
                playlist_id: Some(PL.into()),
                party_code: Some("AB12CD".into()),
                is_short: false,
            },
            TubeView::Watch {
                video_id: VID.into(),
                start_secs: Some(5),
                playlist_id: None,
                party_code: None,
                is_short: true,
            },
            TubeView::Search {
                query: "naïve query & more/stuff".into(),
                filter: "playlist".into(),
            },
            TubeView::Channel {
                id_or_handle: CH.into(),
                tab: "videos".into(),
            },
            TubeView::Channel {
                id_or_handle: "@mkbhd".into(),
                tab: "playlists".into(),
            },
            TubeView::Playlist {
                playlist_id: PL.into(),
            },
            TubeView::History,
            TubeView::Playlists,
            TubeView::Settings,
            TubeView::ImportReview,
            TubeView::Party {
                code: "XY12Z9".into(),
            },
            TubeView::ShareResolve {
                raw_url: "https://youtu.be/dQw4w9WgXcQ?si=x".into(),
            },
        ];
        for view in views {
            let href = view.to_href();
            assert!(is_youtube_path(&href), "{href} must route to Tube");
            assert_eq!(parse_tube_view(&href), view, "round trip via {href}");
            assert!(!view.title().is_empty());
        }
    }

    #[test]
    fn parses_import_review_route() {
        for path in ["/youtube/import", "/youtube/import/"] {
            assert!(is_youtube_path(path), "{path}");
            assert_eq!(parse_tube_view(path), TubeView::ImportReview, "{path}");
        }
        assert_eq!(TubeView::ImportReview.to_href(), "/youtube/import");
        assert_eq!(TubeView::ImportReview.title(), "Import subscriptions");
        assert!(!is_youtube_path("/import"));
    }

    #[test]
    fn parses_for_you_routes() {
        for path in ["/youtube/for-you", "/youtube/for-you/", "/feed/recommended"] {
            assert!(is_youtube_path(path), "{path}");
            assert_eq!(parse_tube_view(path), TubeView::ForYou, "{path}");
        }
        assert_eq!(TubeView::ForYou.to_href(), "/youtube/for-you");
    }

    #[test]
    fn parses_subscriptions_manager_routes() {
        for path in [
            "/youtube/channels",
            "/youtube/channels/",
            "/youtube/subscriptions",
            "/youtube/subscriptions/",
            "/feed/channels",
            "/feed/channels/",
        ] {
            assert!(is_youtube_path(path), "{path} should be a Tube path");
            assert_eq!(
                parse_tube_view(path),
                TubeView::Subscriptions,
                "{path} should route to Subscriptions"
            );
        }
        assert_eq!(TubeView::Subscriptions.to_href(), "/youtube/channels");
        assert_eq!(TubeView::Subscriptions.title(), "Channels");
        assert_eq!(
            parse_tube_view(&TubeView::Subscriptions.to_href()),
            TubeView::Subscriptions
        );
        // Preserves existing feed and channel handle routes.
        assert_eq!(
            parse_tube_view("/feed/subscriptions"),
            TubeView::Feed { group_id: None }
        );
        assert_eq!(
            parse_tube_view("/youtube/channel/@channels"),
            TubeView::Channel {
                id_or_handle: "@channels".into(),
                tab: "videos".into(),
            }
        );
    }

    #[test]
    fn percent_decoding_is_lenient() {
        assert_eq!(percent_decode("a%20b+c", true), "a b c");
        assert_eq!(percent_decode("a%20b+c", false), "a b+c");
        assert_eq!(percent_decode("100%", true), "100%");
        assert_eq!(percent_decode("%zz%4", true), "%zz%4");
        assert_eq!(percent_decode("%E2%9C%93", false), "✓");
        assert_eq!(percent_decode("%FF", false), "\u{fffd}");
    }
}
