//! Channel / playlist `browse` parsing and URL resolution.

use super::parse::{
    badge_styles, best_thumbnail, browse_id_of, collect_items, find_all, find_continuation_token,
    find_key, handle_of, is_artist_badged, parse_count, text, text_at,
};
use crate::error::YouTubeError;
use mchub_models::{
    is_valid_yt_channel_id, is_valid_yt_handle, is_valid_yt_playlist_id, is_valid_yt_video_id,
    TubeChannelDetail, TubeChannelSummary, TubeRemotePlaylistDetail, TubeRemotePlaylistSummary,
    TubeResolveResponse, TubeSearchItem, TubeVideoKind, TubeVideoSummary,
};
use serde_json::{json, Value};
use url::Url;

/// McHub web route prefix used in [`TubeResolveResponse::target_path`].
pub const TUBE_ROUTE_PREFIX: &str = "/tube";

/// Normalised channel tab names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelTab {
    Videos,
    Shorts,
    Streams,
    Playlists,
    About,
}

impl ChannelTab {
    /// Parse a tab name (empty = videos).
    pub fn parse(raw: &str) -> Result<Self, YouTubeError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "" | "videos" | "home" => Ok(Self::Videos),
            "shorts" => Ok(Self::Shorts),
            "streams" | "live" => Ok(Self::Streams),
            "playlists" => Ok(Self::Playlists),
            "about" => Ok(Self::About),
            other => Err(YouTubeError::InvalidInput(format!(
                "unknown channel tab {other:?}"
            ))),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Videos => "videos",
            Self::Shorts => "shorts",
            Self::Streams => "streams",
            Self::Playlists => "playlists",
            Self::About => "about",
        }
    }

    /// `params` protobuf for the browse request.
    pub fn params(self) -> &'static str {
        match self {
            Self::Videos => "EgZ2aWRlb3PyBgQKAjoA",
            Self::Shorts => "EgZzaG9ydHPyBgUKA5oBAA%3D%3D",
            Self::Streams => "EgdzdHJlYW1z8gYECgJ6AA%3D%3D",
            Self::Playlists => "EglwbGF5bGlzdHPyBgQKAkIA",
            Self::About => "EgVhYm91dPIGBAoCEgA%3D",
        }
    }
}

/// Body for a channel tab browse.
pub fn build_channel_browse_body(channel_id: &str, tab: ChannelTab) -> Value {
    json!({ "browseId": channel_id, "params": urlencoding::decode(tab.params()).map(|c| c.into_owned()).unwrap_or_default() })
}

/// Body for a continuation browse.
pub fn build_continuation_body(token: &str) -> Value {
    json!({ "continuation": token })
}

/// Body for a playlist browse.
pub fn build_playlist_browse_body(playlist_id: &str) -> Value {
    json!({ "browseId": format!("VL{playlist_id}") })
}

/// Channel header metadata from either the legacy `c4TabbedHeaderRenderer`,
/// the 2024+ `pageHeaderRenderer`, or `channelMetadataRenderer`.
pub fn parse_channel_header(json: &Value) -> (TubeChannelSummary, Option<String>, String) {
    let meta = json.pointer("/metadata/channelMetadataRenderer");
    let mut channel = TubeChannelSummary {
        channel_id: meta
            .and_then(|m| m.get("externalId"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        name: meta
            .and_then(|m| m.get("title"))
            .and_then(text)
            .unwrap_or_default(),
        avatar_url: meta.and_then(|m| m.get("avatar")).and_then(best_thumbnail),
        ..Default::default()
    };
    if let Some(vanity) = meta
        .and_then(|m| m.get("vanityChannelUrl"))
        .and_then(Value::as_str)
    {
        if let Some(idx) = vanity.find("/@") {
            channel.handle = Some(vanity[idx + 1..].to_string());
        }
    }
    let description = meta
        .and_then(|m| m.get("description"))
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let mut banner = None;

    if let Some(c4) = json.pointer("/header/c4TabbedHeaderRenderer") {
        if channel.channel_id.is_empty() {
            channel.channel_id = c4
                .get("channelId")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
        }
        if channel.name.is_empty() {
            channel.name = c4.get("title").and_then(text).unwrap_or_default();
        }
        channel.avatar_url = channel
            .avatar_url
            .or_else(|| c4.get("avatar").and_then(best_thumbnail));
        banner = c4.get("banner").and_then(best_thumbnail);
        channel.subscriber_count_text = c4.get("subscriberCountText").and_then(text);
        channel.handle = channel
            .handle
            .or_else(|| c4.get("channelHandleText").and_then(text));
        channel.verified = badge_styles(c4, "badges")
            .iter()
            .any(|b| b.contains("VERIFIED"));
        channel.is_artist = is_artist_badged(c4, "badges");
    }
    if let Some(page) = json.pointer("/header/pageHeaderRenderer") {
        let vm = page.pointer("/content/pageHeaderViewModel");
        if channel.name.is_empty() {
            channel.name = page
                .get("pageTitle")
                .and_then(text)
                .or_else(|| vm.and_then(|v| text_at(v, "/title/dynamicTextViewModel/text")))
                .unwrap_or_default();
        }
        if let Some(vm) = vm {
            channel.avatar_url = channel.avatar_url.or_else(|| {
                vm.pointer("/image/decoratedAvatarViewModel/avatar/avatarViewModel/image")
                    .and_then(best_thumbnail)
            });
            banner = banner.or_else(|| {
                vm.pointer("/banner/imageBannerViewModel/image")
                    .and_then(best_thumbnail)
            });
            let parts: Vec<String> =
                find_all(vm.get("metadata").unwrap_or(&Value::Null), "metadataParts")
                    .into_iter()
                    .filter_map(Value::as_array)
                    .flatten()
                    .filter_map(|p| p.get("text").and_then(text))
                    .collect();
            for p in parts {
                if p.starts_with('@') && channel.handle.is_none() {
                    channel.handle = Some(p);
                } else if p.to_ascii_lowercase().contains("subscriber") {
                    channel.subscriber_count_text = Some(p);
                }
            }
            let title_attachments = vm
                .pointer("/title/dynamicTextViewModel/text/attachmentRuns")
                .map(|a| a.to_string().to_ascii_lowercase())
                .unwrap_or_default();
            if title_attachments.contains("check_circle") || title_attachments.contains("verified")
            {
                channel.verified = true;
            }
            // Official artists carry a music note where other verified channels have a tick.
            if title_attachments.contains("audio_badge") {
                channel.is_artist = true;
            }
        }
    }
    if channel.handle.is_none() {
        channel.handle = handle_of(json.pointer("/header").unwrap_or(&Value::Null));
    }
    (channel, banner, description)
}

fn selected_tab_content(json: &Value) -> Option<&Value> {
    json.pointer("/contents/twoColumnBrowseResultsRenderer/tabs")
        .and_then(Value::as_array)?
        .iter()
        .filter_map(|t| {
            t.get("tabRenderer")
                .or_else(|| t.get("expandableTabRenderer"))
        })
        .find(|t| t.get("selected").and_then(Value::as_bool).unwrap_or(false))
        .and_then(|t| t.get("content"))
}

fn continuation_items(json: &Value) -> Option<&Value> {
    json.get("onResponseReceivedActions")
        .or_else(|| json.get("onResponseReceivedEndpoints"))
        .or_else(|| json.get("onResponseReceivedCommands"))
}

/// Parse a channel tab browse (initial page or continuation).
pub fn parse_channel_page(
    json: &Value,
    tab: ChannelTab,
    fallback_channel_id: &str,
) -> TubeChannelDetail {
    let (mut channel, banner_url, description) = parse_channel_header(json);
    if channel.channel_id.is_empty() {
        channel.channel_id = fallback_channel_id.to_string();
    }
    let scope = continuation_items(json)
        .or_else(|| selected_tab_content(json))
        .unwrap_or(&Value::Null);
    let mut videos = Vec::new();
    let mut playlists = Vec::new();
    if tab != ChannelTab::About {
        for item in collect_items(scope) {
            match item {
                TubeSearchItem::Video(mut v) => {
                    if v.channel_id.is_empty() {
                        v.channel_id = channel.channel_id.clone();
                    }
                    if v.channel_name.is_empty() {
                        v.channel_name = channel.name.clone();
                    }
                    if v.channel_avatar_url.is_none() {
                        v.channel_avatar_url = channel.avatar_url.clone();
                    }
                    if tab == ChannelTab::Shorts {
                        v.kind = TubeVideoKind::Short;
                    }
                    videos.push(v);
                }
                TubeSearchItem::Playlist(mut p) => {
                    if p.channel_id.is_none() {
                        p.channel_id = Some(channel.channel_id.clone());
                    }
                    if p.channel_name.is_none() && !channel.name.is_empty() {
                        p.channel_name = Some(channel.name.clone());
                    }
                    playlists.push(p);
                }
                TubeSearchItem::Channel(_) => {}
            }
        }
    }
    TubeChannelDetail {
        channel,
        banner_url,
        description,
        tab: tab.as_str().to_string(),
        videos,
        playlists,
        next_cursor: if tab == ChannelTab::About {
            None
        } else {
            find_continuation_token(scope)
        },
    }
}

/// Parse a playlist browse (initial page or continuation).
pub fn parse_playlist_page(
    json: &Value,
    playlist_id: &str,
) -> Result<TubeRemotePlaylistDetail, YouTubeError> {
    if let Some(alerts) = json.get("alerts").and_then(Value::as_array) {
        for alert in alerts {
            let a = alert
                .get("alertRenderer")
                .or_else(|| alert.get("alertWithButtonRenderer"));
            let kind = a
                .and_then(|a| a.get("type"))
                .and_then(Value::as_str)
                .unwrap_or_default();
            let msg = a
                .and_then(|a| a.get("text"))
                .and_then(text)
                .unwrap_or_default();
            if kind == "ERROR" {
                return Err(YouTubeError::NotFound(if msg.is_empty() {
                    format!("playlist {playlist_id} is unavailable")
                } else {
                    msg
                }));
            }
        }
    }
    let mut summary = TubeRemotePlaylistSummary {
        playlist_id: playlist_id.to_string(),
        ..Default::default()
    };
    if let Some(h) = json.pointer("/header/playlistHeaderRenderer") {
        summary.title = h.get("title").and_then(text).unwrap_or_default();
        summary.video_count = h
            .get("numVideosText")
            .and_then(text)
            .or_else(|| h.get("stats").and_then(|s| s.get(0)).and_then(text))
            .as_deref()
            .and_then(parse_count);
        if let Some(owner) = h.get("ownerText") {
            summary.channel_name = text(owner);
            summary.channel_id = browse_id_of(owner).filter(|c| is_valid_yt_channel_id(c));
        }
        summary.thumbnail_url = h
            .pointer("/playlistHeaderBanner/heroPlaylistThumbnailRenderer/thumbnail")
            .and_then(best_thumbnail);
    }
    if let Some(page) = json.pointer("/header/pageHeaderRenderer") {
        if summary.title.is_empty() {
            summary.title = page.get("pageTitle").and_then(text).unwrap_or_default();
        }
    }
    if let Some(primary) = find_key(json, "playlistSidebarPrimaryInfoRenderer") {
        if summary.title.is_empty() {
            summary.title = primary.get("title").and_then(text).unwrap_or_default();
        }
        if summary.video_count.is_none() {
            summary.video_count = primary
                .get("stats")
                .and_then(|s| s.get(0))
                .and_then(text)
                .as_deref()
                .and_then(parse_count);
        }
        if summary.thumbnail_url.is_none() {
            summary.thumbnail_url = primary
                .pointer("/thumbnailRenderer/playlistVideoThumbnailRenderer/thumbnail")
                .or_else(|| {
                    primary.pointer("/thumbnailRenderer/playlistCustomThumbnailRenderer/thumbnail")
                })
                .and_then(best_thumbnail);
        }
    }
    if let Some(owner) = find_key(json, "playlistSidebarSecondaryInfoRenderer")
        .and_then(|s| s.pointer("/videoOwner/videoOwnerRenderer"))
    {
        if summary.channel_name.is_none() {
            summary.channel_name = owner.get("title").and_then(text);
        }
        if summary.channel_id.is_none() {
            summary.channel_id = owner
                .get("title")
                .and_then(browse_id_of)
                .filter(|c| is_valid_yt_channel_id(c));
        }
    }
    if summary.title.is_empty() {
        summary.title = json
            .pointer("/metadata/playlistMetadataRenderer/title")
            .and_then(text)
            .unwrap_or_default();
    }
    if summary.thumbnail_url.is_none() {
        summary.thumbnail_url = json
            .pointer("/microformat/microformatDataRenderer/thumbnail")
            .and_then(best_thumbnail);
    }
    let scope = continuation_items(json)
        .or_else(|| selected_tab_content(json))
        .unwrap_or(json);
    let items: Vec<TubeVideoSummary> = collect_items(scope)
        .into_iter()
        .filter_map(|i| match i {
            TubeSearchItem::Video(v) => Some(v),
            _ => None,
        })
        .collect();
    if summary.thumbnail_url.is_none() {
        summary.thumbnail_url = items.first().map(|v| v.thumbnail_url.clone());
    }
    Ok(TubeRemotePlaylistDetail {
        playlist: summary,
        next_cursor: find_continuation_token(scope),
        items,
    })
}

/// Outcome of local (network-free) URL resolution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocalResolve {
    /// Fully resolved without InnerTube.
    Done(TubeResolveResponse),
    /// Needs `navigation/resolve_url` for this canonical URL (handles, /c/, /user/).
    NeedsNetwork(String),
}

fn watch_response(video_id: &str, kind: &str, start: Option<u64>) -> TubeResolveResponse {
    let mut target_path = format!("{TUBE_ROUTE_PREFIX}/watch/{video_id}");
    if let Some(t) = start.filter(|t| *t > 0) {
        target_path.push_str(&format!("?t={t}"));
    }
    TubeResolveResponse {
        target_path,
        kind: kind.to_string(),
        id: video_id.to_string(),
    }
}

fn channel_response(channel_id: &str) -> TubeResolveResponse {
    TubeResolveResponse {
        target_path: format!("{TUBE_ROUTE_PREFIX}/channel/{channel_id}"),
        kind: "channel".to_string(),
        id: channel_id.to_string(),
    }
}

fn playlist_response(playlist_id: &str) -> TubeResolveResponse {
    TubeResolveResponse {
        target_path: format!("{TUBE_ROUTE_PREFIX}/playlist/{playlist_id}"),
        kind: "playlist".to_string(),
        id: playlist_id.to_string(),
    }
}

fn parse_start_time(raw: &str) -> Option<u64> {
    let raw = raw.trim().trim_end_matches('s');
    if let Ok(n) = raw.parse::<u64>() {
        return Some(n);
    }
    // 1h2m3s form.
    let mut total = 0u64;
    let mut num = String::new();
    for c in raw.chars() {
        if c.is_ascii_digit() {
            num.push(c);
        } else {
            let n: u64 = num.parse().ok()?;
            num.clear();
            total += match c {
                'h' => n * 3600,
                'm' => n * 60,
                's' => n,
                _ => return None,
            };
        }
    }
    if !num.is_empty() {
        total += num.parse::<u64>().ok()?;
    }
    Some(total)
}

const YT_HOSTS: [&str; 7] = [
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "music.youtube.com",
    "youtube-nocookie.com",
    "www.youtube-nocookie.com",
    "youtu.be",
];

/// Resolve a pasted URL / id without the network where possible.
pub fn resolve_url_locally(raw: &str) -> Result<LocalResolve, YouTubeError> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 2048 {
        return Err(YouTubeError::InvalidInput(
            "url is empty or too long".into(),
        ));
    }
    if is_valid_yt_video_id(raw) {
        return Ok(LocalResolve::Done(watch_response(raw, "video", None)));
    }
    if is_valid_yt_channel_id(raw) {
        return Ok(LocalResolve::Done(channel_response(raw)));
    }
    if is_valid_yt_handle(raw) {
        return Ok(LocalResolve::NeedsNetwork(format!(
            "https://www.youtube.com/{raw}"
        )));
    }
    if is_valid_yt_playlist_id(raw)
        && (raw.starts_with("PL") || raw.starts_with("OL") || raw.starts_with("UU"))
    {
        return Ok(LocalResolve::Done(playlist_response(raw)));
    }
    let with_scheme = if raw.contains("://") {
        raw.to_string()
    } else {
        format!("https://{raw}")
    };
    let url = Url::parse(&with_scheme)
        .map_err(|_| YouTubeError::InvalidInput("not a youtube url or id".into()))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(YouTubeError::InvalidInput("unsupported url scheme".into()));
    }
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    if !YT_HOSTS.contains(&host.as_str()) {
        return Err(YouTubeError::InvalidInput(format!(
            "{host} is not a youtube host"
        )));
    }
    let query = |name: &str| {
        url.query_pairs()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.into_owned())
    };
    let start = query("t")
        .or_else(|| query("start"))
        .as_deref()
        .and_then(parse_start_time);
    let segments: Vec<&str> = url
        .path_segments()
        .map(|s| s.filter(|p| !p.is_empty()).collect())
        .unwrap_or_default();

    if host == "youtu.be" {
        let id = segments.first().copied().unwrap_or_default();
        return if is_valid_yt_video_id(id) {
            Ok(LocalResolve::Done(watch_response(id, "video", start)))
        } else {
            Err(YouTubeError::InvalidInput("invalid youtu.be link".into()))
        };
    }
    match segments.as_slice() {
        ["watch", ..] | [] => {
            if let Some(v) = query("v").filter(|v| is_valid_yt_video_id(v)) {
                return Ok(LocalResolve::Done(watch_response(&v, "video", start)));
            }
            if let Some(list) = query("list").filter(|l| is_valid_yt_playlist_id(l)) {
                return Ok(LocalResolve::Done(playlist_response(&list)));
            }
            Err(YouTubeError::InvalidInput(
                "watch url without a valid video id".into(),
            ))
        }
        ["shorts", id, ..] if is_valid_yt_video_id(id) => {
            Ok(LocalResolve::Done(watch_response(id, "short", start)))
        }
        ["live" | "embed" | "v" | "e", id, ..] if is_valid_yt_video_id(id) => {
            Ok(LocalResolve::Done(watch_response(id, "video", start)))
        }
        ["playlist", ..] => query("list")
            .filter(|l| is_valid_yt_playlist_id(l))
            .map(|l| LocalResolve::Done(playlist_response(&l)))
            .ok_or_else(|| {
                YouTubeError::InvalidInput("playlist url without a valid list id".into())
            }),
        ["channel", id, ..] if is_valid_yt_channel_id(id) => {
            Ok(LocalResolve::Done(channel_response(id)))
        }
        [handle, ..] if is_valid_yt_handle(&urlencoding::decode(handle).unwrap_or_default()) => {
            Ok(LocalResolve::NeedsNetwork(format!(
                "https://www.youtube.com/{}",
                urlencoding::decode(handle).unwrap_or_default()
            )))
        }
        ["c" | "user", name, ..]
            if name.len() <= 100
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.')) =>
        {
            Ok(LocalResolve::NeedsNetwork(format!(
                "https://www.youtube.com/{}/{name}",
                segments[0]
            )))
        }
        _ => Err(YouTubeError::InvalidInput(
            "unrecognised youtube url".into(),
        )),
    }
}

/// Body for `navigation/resolve_url`.
pub fn build_resolve_body(url: &str) -> Value {
    json!({ "url": url })
}

/// Parse a `navigation/resolve_url` response.
pub fn parse_resolve_response(json: &Value) -> Result<TubeResolveResponse, YouTubeError> {
    let endpoint = json
        .get("endpoint")
        .ok_or_else(|| YouTubeError::NotFound("url did not resolve".into()))?;
    if let Some(id) = endpoint
        .pointer("/watchEndpoint/videoId")
        .and_then(Value::as_str)
    {
        if is_valid_yt_video_id(id) {
            let start = endpoint
                .pointer("/watchEndpoint/startTimeSeconds")
                .and_then(Value::as_u64);
            return Ok(watch_response(id, "video", start));
        }
    }
    if let Some(id) = endpoint
        .pointer("/reelWatchEndpoint/videoId")
        .and_then(Value::as_str)
    {
        if is_valid_yt_video_id(id) {
            return Ok(watch_response(id, "short", None));
        }
    }
    if let Some(id) = endpoint
        .pointer("/browseEndpoint/browseId")
        .and_then(Value::as_str)
    {
        if is_valid_yt_channel_id(id) {
            return Ok(channel_response(id));
        }
        if let Some(pl) = id.strip_prefix("VL").filter(|p| is_valid_yt_playlist_id(p)) {
            return Ok(playlist_response(pl));
        }
    }
    Err(YouTubeError::NotFound(
        "url resolved to an unsupported destination".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn done(raw: &str) -> TubeResolveResponse {
        match resolve_url_locally(raw).unwrap() {
            LocalResolve::Done(r) => r,
            other => panic!("{raw} needed network: {other:?}"),
        }
    }

    #[test]
    fn local_resolution() {
        assert_eq!(
            done("https://youtu.be/dQw4w9WgXcQ?t=42").target_path,
            "/tube/watch/dQw4w9WgXcQ?t=42"
        );
        assert_eq!(
            done("youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s").target_path,
            "/tube/watch/dQw4w9WgXcQ?t=90"
        );
        let short = done("https://www.youtube.com/shorts/dQw4w9WgXcQ");
        assert_eq!(short.kind, "short");
        assert_eq!(
            done("https://m.youtube.com/live/dQw4w9WgXcQ").id,
            "dQw4w9WgXcQ"
        );
        assert_eq!(
            done("https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ").id,
            "dQw4w9WgXcQ"
        );
        assert_eq!(
            done("https://www.youtube.com/playlist?list=PL590L5WQmH8dsxxjXuVgJ6").target_path,
            "/tube/playlist/PL590L5WQmH8dsxxjXuVgJ6"
        );
        assert_eq!(
            done("https://www.youtube.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw/videos").kind,
            "channel"
        );
        assert_eq!(done("dQw4w9WgXcQ").kind, "video");
        assert_eq!(done("UC_x5XG1OV2P6uZZ5FSM9Ttw").kind, "channel");
        assert_eq!(
            resolve_url_locally("https://www.youtube.com/@GoogleDevelopers").unwrap(),
            LocalResolve::NeedsNetwork("https://www.youtube.com/@GoogleDevelopers".into())
        );
        assert_eq!(
            resolve_url_locally("@GoogleDevelopers").unwrap(),
            LocalResolve::NeedsNetwork("https://www.youtube.com/@GoogleDevelopers".into())
        );
        assert!(matches!(
            resolve_url_locally("https://www.youtube.com/c/GoogleDevelopers").unwrap(),
            LocalResolve::NeedsNetwork(_)
        ));
        assert!(resolve_url_locally("https://evil.example.com/watch?v=dQw4w9WgXcQ").is_err());
        assert!(resolve_url_locally("javascript:alert(1)").is_err());
        assert!(resolve_url_locally("https://www.youtube.com/watch?v=short").is_err());
    }

    #[test]
    fn resolve_response_parsing() {
        let channel =
            json!({"endpoint": {"browseEndpoint": {"browseId": "UC_x5XG1OV2P6uZZ5FSM9Ttw"}}});
        assert_eq!(parse_resolve_response(&channel).unwrap().kind, "channel");
        let playlist =
            json!({"endpoint": {"browseEndpoint": {"browseId": "VLPL590L5WQmH8dsxxjXuVgJ6"}}});
        assert_eq!(
            parse_resolve_response(&playlist).unwrap().id,
            "PL590L5WQmH8dsxxjXuVgJ6"
        );
        let watch = json!({"endpoint": {"watchEndpoint": {"videoId": "dQw4w9WgXcQ", "startTimeSeconds": 5}}});
        assert_eq!(
            parse_resolve_response(&watch).unwrap().target_path,
            "/tube/watch/dQw4w9WgXcQ?t=5"
        );
        assert!(parse_resolve_response(
            &json!({"endpoint": {"urlEndpoint": {"url": "https://x"}}})
        )
        .is_err());
    }

    #[test]
    fn channel_header_artist_badges() {
        fn page_header(image: Option<&str>) -> Value {
            let mut title = json!({"content": "Paper Lanterns"});
            if let Some(image) = image {
                title["attachmentRuns"] = json!([{"element": {"type": {"imageType": {"image": {
                    "sources": [{"clientResource": {"imageName": image}}]
                }}}}}]);
            }
            json!({"header": {"pageHeaderRenderer": {"content": {"pageHeaderViewModel": {
                "title": {"dynamicTextViewModel": {"text": title}}
            }}}}})
        }
        let channel = |json: &Value| parse_channel_header(json).0;

        assert!(channel(&page_header(Some("AUDIO_BADGE"))).is_artist);
        let ticked = channel(&page_header(Some("CHECK_CIRCLE_FILLED")));
        assert!(ticked.verified && !ticked.is_artist);
        let plain = channel(&page_header(None));
        assert!(!plain.verified && !plain.is_artist);

        let legacy = |style: &str| {
            json!({"header": {"c4TabbedHeaderRenderer": {
                "title": "Paper Lanterns",
                "badges": [{"metadataBadgeRenderer": {"style": style}}]
            }}})
        };
        let artist = channel(&legacy("BADGE_STYLE_TYPE_VERIFIED_ARTIST"));
        assert!(artist.verified && artist.is_artist);
        let ticked = channel(&legacy("BADGE_STYLE_TYPE_VERIFIED"));
        assert!(ticked.verified && !ticked.is_artist);
    }

    #[test]
    fn tab_params() {
        assert_eq!(ChannelTab::parse("").unwrap(), ChannelTab::Videos);
        assert_eq!(ChannelTab::parse("live").unwrap(), ChannelTab::Streams);
        assert!(ChannelTab::parse("community").is_err());
        let body = build_channel_browse_body("UC_x5XG1OV2P6uZZ5FSM9Ttw", ChannelTab::Shorts);
        assert_eq!(body["params"], "EgZzaG9ydHPyBgUKA5oBAA==");
        assert_eq!(
            build_playlist_browse_body("PLabc1234567")["browseId"],
            "VLPLabc1234567"
        );
    }
}
