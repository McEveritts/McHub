//! Tolerant helpers for InnerTube's nested renderer / view-model JSON.

use crate::egress::normalize_image_url;
use mchub_models::{
    is_valid_yt_channel_id, is_valid_yt_playlist_id, is_valid_yt_video_id, TubeChannelSummary,
    TubeRemotePlaylistSummary, TubeSearchItem, TubeVideoKind, TubeVideoSummary,
};
use regex::Regex;
use serde_json::Value;
use std::sync::OnceLock;

const MAX_DEPTH: usize = 96;

/// Flatten a text node: `simpleText`, `runs[].text`, view-model `content`,
/// or a plain string.
pub fn text(v: &Value) -> Option<String> {
    let out = match v {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => {
            if let Some(s) = map.get("simpleText").and_then(Value::as_str) {
                Some(s.to_string())
            } else if let Some(runs) = map.get("runs").and_then(Value::as_array) {
                Some(
                    runs.iter()
                        .filter_map(|r| r.get("text").and_then(Value::as_str))
                        .collect::<String>(),
                )
            } else if let Some(s) = map.get("content").and_then(Value::as_str) {
                Some(s.to_string())
            } else {
                map.get("text").and_then(text)
            }
        }
        _ => None,
    }?;
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// `text()` at a JSON pointer.
pub fn text_at(v: &Value, pointer: &str) -> Option<String> {
    v.pointer(pointer).and_then(text)
}

/// Parse YouTube counts: `1,234 views`, `1.2K`, `3.4M subscribers`, `No views`.
pub fn parse_count(raw: &str) -> Option<u64> {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Long words first: leftmost-first alternation would otherwise try `M`
    // on "million" and backtrack.
    let re = RE.get_or_init(|| {
        Regex::new(r"(?i)(\d[\d,.\u{a0} ]*)\s*(thousand|million|billion|K|M|B)?\b")
            .expect("static regex")
    });
    let lower = raw.to_ascii_lowercase();
    if lower.starts_with("no ") || lower == "no" {
        return Some(0);
    }
    let caps = re.captures(raw)?;
    let number_text: String = caps[1]
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.' || *c == ',')
        .collect();
    let multiplier = match caps
        .get(2)
        .map(|m| m.as_str().to_ascii_lowercase())
        .as_deref()
    {
        Some("k" | "thousand") => 1_000f64,
        Some("m" | "million") => 1_000_000f64,
        Some("b" | "billion") => 1_000_000_000f64,
        _ => 1f64,
    };
    if multiplier > 1.0 {
        let normalized = number_text.replace(',', ".");
        let value: f64 = normalized.parse().ok()?;
        Some((value * multiplier).round() as u64)
    } else {
        number_text.replace([',', '.'], "").parse().ok()
    }
}

/// Parse a duration label (`12:34`, `1:02:03`) into seconds.
pub fn parse_duration_text(raw: &str) -> Option<u64> {
    let parts: Vec<&str> = raw.trim().split(':').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut total = 0u64;
    for part in parts {
        let n: u64 = part.trim().parse().ok()?;
        total = total * 60 + n;
    }
    Some(total)
}

/// Largest image in a `thumbnails[]` / `sources[]` list (or an object holding one).
pub fn best_thumbnail(v: &Value) -> Option<String> {
    let list = v
        .get("thumbnails")
        .or_else(|| v.get("sources"))
        .and_then(Value::as_array)
        .or_else(|| v.as_array())?;
    list.iter()
        .filter_map(|t| {
            let url = normalize_image_url(t.get("url").and_then(Value::as_str)?)?;
            let width = t.get("width").and_then(Value::as_u64).unwrap_or(0);
            Some((width, url))
        })
        .max_by_key(|(w, _)| *w)
        .map(|(_, url)| url)
}

/// Canonical `hqdefault` thumbnail for a video id.
pub fn video_thumbnail(video_id: &str) -> String {
    format!("https://i.ytimg.com/vi/{video_id}/hqdefault.jpg")
}

/// Recursively find the first value stored under `key`.
pub fn find_key<'a>(root: &'a Value, key: &str) -> Option<&'a Value> {
    fn walk<'a>(v: &'a Value, key: &str, depth: usize) -> Option<&'a Value> {
        if depth > MAX_DEPTH {
            return None;
        }
        match v {
            Value::Object(map) => {
                if let Some(found) = map.get(key) {
                    return Some(found);
                }
                map.values().find_map(|child| walk(child, key, depth + 1))
            }
            Value::Array(items) => items.iter().find_map(|child| walk(child, key, depth + 1)),
            _ => None,
        }
    }
    walk(root, key, 0)
}

/// Recursively collect every value stored under `key` (document order).
pub fn find_all<'a>(root: &'a Value, key: &str) -> Vec<&'a Value> {
    fn walk<'a>(v: &'a Value, key: &str, depth: usize, out: &mut Vec<&'a Value>) {
        if depth > MAX_DEPTH {
            return;
        }
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    if k == key {
                        out.push(child);
                    } else {
                        walk(child, key, depth + 1, out);
                    }
                }
            }
            Value::Array(items) => items
                .iter()
                .for_each(|child| walk(child, key, depth + 1, out)),
            _ => {}
        }
    }
    let mut out = Vec::new();
    walk(root, key, 0, &mut out);
    out
}

/// Last continuation token in a subtree (`continuationItemRenderer` or legacy
/// `nextContinuationData`).
pub fn find_continuation_token(root: &Value) -> Option<String> {
    let mut tokens: Vec<String> = find_all(root, "continuationItemRenderer")
        .into_iter()
        .filter_map(|c| {
            c.pointer("/continuationEndpoint/continuationCommand/token")
                .or_else(|| c.pointer("/button/buttonRenderer/command/continuationCommand/token"))
                .and_then(Value::as_str)
                .map(String::from)
        })
        .collect();
    if tokens.is_empty() {
        tokens = find_all(root, "nextContinuationData")
            .into_iter()
            .filter_map(|c| {
                c.get("continuation")
                    .and_then(Value::as_str)
                    .map(String::from)
            })
            .collect();
    }
    tokens.pop()
}

/// `browseId` of the first navigation run (owner / byline texts).
pub fn browse_id_of(v: &Value) -> Option<String> {
    let candidates = [
        "/runs/0/navigationEndpoint/browseEndpoint/browseId",
        "/navigationEndpoint/browseEndpoint/browseId",
        "/browseEndpoint/browseId",
        "/commandRuns/0/onTap/innertubeCommand/browseEndpoint/browseId",
    ];
    candidates
        .iter()
        .find_map(|p| v.pointer(p).and_then(Value::as_str))
        .map(String::from)
}

/// `@handle` from a `canonicalBaseUrl` like `/@handle`.
pub fn handle_of(v: &Value) -> Option<String> {
    find_all(v, "canonicalBaseUrl")
        .into_iter()
        .filter_map(Value::as_str)
        .find_map(|u| {
            u.strip_prefix('/')
                .filter(|h| h.starts_with('@'))
                .map(String::from)
        })
}

/// Badge styles present on a renderer (`badges` / `ownerBadges`).
pub fn badge_styles(v: &Value, field: &str) -> Vec<String> {
    v.get(field)
        .and_then(Value::as_array)
        .map(|badges| {
            badges
                .iter()
                .filter_map(|b| {
                    b.pointer("/metadataBadgeRenderer/style")
                        .and_then(Value::as_str)
                })
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

fn is_verified(v: &Value) -> bool {
    badge_styles(v, "ownerBadges")
        .iter()
        .any(|s| s.contains("VERIFIED"))
}

/// True when `field` holds the official artist badge.
pub fn is_artist_badged(v: &Value, field: &str) -> bool {
    badge_styles(v, field)
        .iter()
        .any(|s| s.to_ascii_uppercase().contains("VERIFIED_ARTIST"))
}

/// Renderer keys recognised as list items.
pub const ITEM_KEYS: [&str; 15] = [
    "videoRenderer",
    "gridVideoRenderer",
    "compactVideoRenderer",
    "playlistVideoRenderer",
    "playlistPanelVideoRenderer",
    "videoWithContextRenderer",
    "reelItemRenderer",
    "shortsLockupViewModel",
    "lockupViewModel",
    "channelRenderer",
    "gridChannelRenderer",
    "playlistRenderer",
    "gridPlaylistRenderer",
    "compactPlaylistRenderer",
    "radioRenderer",
];

/// Subtrees never containing organic results.
const SKIP_KEYS: [&str; 6] = [
    "adSlotRenderer",
    "promotedSparklesWebRenderer",
    "searchPyvRenderer",
    "promotedVideoRenderer",
    "horizontalCardListRenderer",
    "feedNudgeRenderer",
];

/// Walk a subtree and parse every recognised item renderer in document order
/// (duplicates by id removed).
pub fn collect_items(root: &Value) -> Vec<TubeSearchItem> {
    collect_items_from(&[root])
}

/// [`collect_items`] over several scopes, deduplicated across all of them.
pub fn collect_items_from(roots: &[&Value]) -> Vec<TubeSearchItem> {
    fn walk<'a>(v: &'a Value, depth: usize, out: &mut Vec<(&'a str, &'a Value)>) {
        if depth > MAX_DEPTH {
            return;
        }
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    if SKIP_KEYS.contains(&k.as_str()) {
                        continue;
                    }
                    if ITEM_KEYS.contains(&k.as_str()) {
                        out.push((k.as_str(), child));
                    } else {
                        walk(child, depth + 1, out);
                    }
                }
            }
            Value::Array(items) => items.iter().for_each(|c| walk(c, depth + 1, out)),
            _ => {}
        }
    }
    let mut raw = Vec::new();
    for root in roots {
        walk(root, 0, &mut raw);
    }
    let mut items: Vec<TubeSearchItem> = Vec::new();
    for (key, value) in raw {
        let Some(item) = parse_item(key, value) else {
            continue;
        };
        let duplicate = items.iter().any(|existing| match (existing, &item) {
            (TubeSearchItem::Video(a), TubeSearchItem::Video(b)) => a.video_id == b.video_id,
            (TubeSearchItem::Channel(a), TubeSearchItem::Channel(b)) => {
                a.channel_id == b.channel_id
            }
            (TubeSearchItem::Playlist(a), TubeSearchItem::Playlist(b)) => {
                a.playlist_id == b.playlist_id
            }
            _ => false,
        });
        if !duplicate {
            items.push(item);
        }
    }
    items
}

/// Only the videos of [`collect_items`].
pub fn collect_videos(root: &Value) -> Vec<TubeVideoSummary> {
    collect_items(root)
        .into_iter()
        .filter_map(|i| match i {
            TubeSearchItem::Video(v) => Some(v),
            _ => None,
        })
        .collect()
}

/// Parse one renderer by key.
pub fn parse_item(key: &str, v: &Value) -> Option<TubeSearchItem> {
    match key {
        "videoRenderer"
        | "gridVideoRenderer"
        | "compactVideoRenderer"
        | "playlistVideoRenderer"
        | "playlistPanelVideoRenderer"
        | "videoWithContextRenderer" => parse_video_renderer(v).map(TubeSearchItem::Video),
        "reelItemRenderer" => parse_reel_item(v).map(TubeSearchItem::Video),
        "shortsLockupViewModel" => parse_shorts_lockup(v).map(TubeSearchItem::Video),
        "lockupViewModel" => parse_lockup(v),
        "channelRenderer" | "gridChannelRenderer" => {
            parse_channel_renderer(v).map(TubeSearchItem::Channel)
        }
        "playlistRenderer"
        | "gridPlaylistRenderer"
        | "compactPlaylistRenderer"
        | "radioRenderer" => parse_playlist_renderer(v).map(TubeSearchItem::Playlist),
        _ => None,
    }
}

fn overlay_style(v: &Value) -> Option<String> {
    v.get("thumbnailOverlays")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|o| {
            o.pointer("/thumbnailOverlayTimeStatusRenderer/style")
                .and_then(Value::as_str)
        })
        .map(String::from)
}

fn overlay_duration(v: &Value) -> Option<u64> {
    v.get("thumbnailOverlays")
        .and_then(Value::as_array)?
        .iter()
        .find_map(|o| {
            o.pointer("/thumbnailOverlayTimeStatusRenderer/text")
                .and_then(text)
        })
        .and_then(|t| parse_duration_text(&t))
}

/// `videoRenderer` and its many cousins.
pub fn parse_video_renderer(v: &Value) -> Option<TubeVideoSummary> {
    let video_id = v.get("videoId").and_then(Value::as_str)?;
    if !is_valid_yt_video_id(video_id) {
        return None;
    }
    let title = v
        .get("title")
        .and_then(text)
        .or_else(|| v.get("headline").and_then(text))
        .or_else(|| text_at(v, "/title/accessibility/accessibilityData/label"))
        .unwrap_or_default();
    let byline = ["ownerText", "shortBylineText", "longBylineText"]
        .iter()
        .filter_map(|k| v.get(*k))
        .find(|b| text(b).is_some());
    let channel_name = byline.and_then(text).unwrap_or_default();
    let channel_id = byline
        .and_then(browse_id_of)
        .or_else(|| {
            v.pointer("/channelThumbnailSupportedRenderers/channelThumbnailWithLinkRenderer/navigationEndpoint/browseEndpoint/browseId")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .filter(|id| is_valid_yt_channel_id(id))
        .unwrap_or_default();
    let channel_avatar_url = v
        .pointer("/channelThumbnailSupportedRenderers/channelThumbnailWithLinkRenderer/thumbnail")
        .or_else(|| v.get("channelThumbnail"))
        .and_then(best_thumbnail);
    let duration_secs = v
        .get("lengthText")
        .and_then(text)
        .and_then(|t| parse_duration_text(&t))
        .or_else(|| v.get("lengthSeconds").and_then(json_u64))
        .or_else(|| overlay_duration(v));
    let view_text = v
        .get("viewCountText")
        .and_then(text)
        .or_else(|| v.get("shortViewCountText").and_then(text));
    let badges = badge_styles(v, "badges");
    let style = overlay_style(v).unwrap_or_default();
    let is_live = badges.iter().any(|b| b.contains("LIVE_NOW"))
        || style == "LIVE"
        || view_text.as_deref().is_some_and(|t| t.contains("watching"));
    let is_upcoming = v.get("upcomingEventData").is_some() || style == "UPCOMING";
    let is_short =
        style == "SHORTS" || v.pointer("/navigationEndpoint/reelWatchEndpoint").is_some();
    let kind = if is_upcoming {
        TubeVideoKind::Upcoming
    } else if is_live {
        TubeVideoKind::Live
    } else if is_short {
        TubeVideoKind::Short
    } else {
        TubeVideoKind::Video
    };
    let is_members_only = badges.iter().any(|b| b.contains("MEMBERS_ONLY"));
    let published_at = v
        .pointer("/upcomingEventData/startTime")
        .and_then(json_u64)
        .and_then(|ts| chrono::DateTime::from_timestamp(ts as i64, 0))
        .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
    Some(TubeVideoSummary {
        video_id: video_id.to_string(),
        title,
        channel_id,
        channel_name,
        channel_verified: is_verified(v),
        channel_avatar_url,
        thumbnail_url: v
            .get("thumbnail")
            .and_then(best_thumbnail)
            .unwrap_or_else(|| video_thumbnail(video_id)),
        duration_secs,
        published_text: v.get("publishedTimeText").and_then(text),
        published_at,
        views: if is_upcoming {
            None
        } else {
            view_text.as_deref().and_then(parse_count)
        },
        kind,
        is_members_only,
        ..Default::default()
    })
}

fn json_u64(v: &Value) -> Option<u64> {
    v.as_u64()
        .or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

/// Legacy Shorts shelf item.
pub fn parse_reel_item(v: &Value) -> Option<TubeVideoSummary> {
    let video_id = v.get("videoId").and_then(Value::as_str)?;
    if !is_valid_yt_video_id(video_id) {
        return None;
    }
    Some(TubeVideoSummary {
        video_id: video_id.to_string(),
        title: v.get("headline").and_then(text).unwrap_or_default(),
        thumbnail_url: v
            .get("thumbnail")
            .and_then(best_thumbnail)
            .unwrap_or_else(|| video_thumbnail(video_id)),
        views: v
            .get("viewCountText")
            .and_then(text)
            .as_deref()
            .and_then(parse_count),
        kind: TubeVideoKind::Short,
        ..Default::default()
    })
}

/// 2024+ Shorts shelf item.
pub fn parse_shorts_lockup(v: &Value) -> Option<TubeVideoSummary> {
    let video_id = v
        .pointer("/onTap/innertubeCommand/reelWatchEndpoint/videoId")
        .and_then(Value::as_str)
        .map(String::from)
        .or_else(|| {
            v.get("entityId")
                .and_then(Value::as_str)
                .and_then(|e| e.strip_prefix("shorts-shelf-item-"))
                .map(String::from)
        })?;
    if !is_valid_yt_video_id(&video_id) {
        return None;
    }
    let thumbnail_url = v
        .get("thumbnail")
        .and_then(best_thumbnail)
        .or_else(|| {
            v.pointer("/thumbnailViewModel/thumbnailViewModel/image")
                .and_then(best_thumbnail)
        })
        .unwrap_or_else(|| video_thumbnail(&video_id));
    Some(TubeVideoSummary {
        title: text_at(v, "/overlayMetadata/primaryText")
            .or_else(|| v.get("accessibilityText").and_then(text))
            .unwrap_or_default(),
        views: text_at(v, "/overlayMetadata/secondaryText")
            .as_deref()
            .and_then(parse_count),
        thumbnail_url,
        kind: TubeVideoKind::Short,
        video_id,
        ..Default::default()
    })
}

/// 2025+ universal `lockupViewModel` (videos and playlists).
pub fn parse_lockup(v: &Value) -> Option<TubeSearchItem> {
    let content_id = v.get("contentId").and_then(Value::as_str)?.to_string();
    let content_type = v
        .get("contentType")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let meta = v.pointer("/metadata/lockupMetadataViewModel");
    let title = meta.and_then(|m| text_at(m, "/title")).unwrap_or_default();
    let part_values: Vec<&Value> = meta
        .map(|m| {
            find_all(m, "metadataParts")
                .into_iter()
                .filter_map(Value::as_array)
                .flatten()
                .collect()
        })
        .unwrap_or_default();
    let parts: Vec<String> = part_values
        .iter()
        .filter_map(|p| p.get("text").and_then(text))
        .collect();
    // Current layouts show an abbreviated count ("2M") and keep the word
    // "views" (and the exact figure when small) only in the label.
    let labels: Vec<String> = part_values
        .iter()
        .filter_map(|p| {
            p.get("accessibilityLabel")
                .and_then(Value::as_str)
                .map(String::from)
        })
        .collect();
    let channel_id = meta
        .and_then(|m| {
            find_all(m, "browseEndpoint")
                .into_iter()
                .filter_map(|b| b.get("browseId").and_then(Value::as_str))
                .find(|id| is_valid_yt_channel_id(id))
                .map(String::from)
        })
        .unwrap_or_default();
    let avatar = meta
        .and_then(|m| m.pointer("/image/decoratedAvatarViewModel/avatar/avatarViewModel/image"))
        .and_then(best_thumbnail);
    let badges: Vec<String> = find_all(
        v.get("contentImage").unwrap_or(&Value::Null),
        "thumbnailBadgeViewModel",
    )
    .into_iter()
    .filter_map(|b| b.get("text").and_then(text))
    .collect();
    let thumb = v
        .pointer("/contentImage/thumbnailViewModel/image")
        .or_else(|| v.pointer("/contentImage/collectionThumbnailViewModel/primaryThumbnail/thumbnailViewModel/image"))
        .and_then(best_thumbnail);
    match content_type {
        "LOCKUP_CONTENT_TYPE_PLAYLIST"
        | "LOCKUP_CONTENT_TYPE_ALBUM"
        | "LOCKUP_CONTENT_TYPE_PODCAST" => {
            if !is_valid_yt_playlist_id(&content_id) {
                return None;
            }
            let video_count = badges
                .iter()
                .chain(parts.iter())
                .find(|t| {
                    t.to_ascii_lowercase().contains("video")
                        || t.to_ascii_lowercase().contains("episode")
                })
                .and_then(|t| parse_count(t));
            Some(TubeSearchItem::Playlist(TubeRemotePlaylistSummary {
                playlist_id: content_id,
                title,
                channel_id: (!channel_id.is_empty()).then_some(channel_id),
                channel_name: parts.first().cloned(),
                thumbnail_url: thumb,
                video_count,
                saved: false,
            }))
        }
        _ => {
            if !is_valid_yt_video_id(&content_id) {
                return None;
            }
            let lower_badges: Vec<String> = badges.iter().map(|b| b.to_ascii_lowercase()).collect();
            let is_live = lower_badges.iter().any(|b| b == "live");
            let is_upcoming = lower_badges.iter().any(|b| b.contains("upcoming"));
            let duration_secs = badges.iter().find_map(|b| parse_duration_text(b));
            let views = labels
                .iter()
                .chain(parts.iter())
                .find(|p| {
                    let l = p.to_ascii_lowercase();
                    l.contains("view") || l.contains("watching")
                })
                .and_then(|p| parse_count(p));
            let published_text = parts
                .iter()
                .find(|p| {
                    let l = p.to_ascii_lowercase();
                    l.contains(" ago") || l.starts_with("streamed") || l.starts_with("premiered")
                })
                .cloned();
            let channel_name = parts
                .iter()
                .find(|p| {
                    let l = p.to_ascii_lowercase();
                    !l.contains("view") && !l.contains(" ago") && !l.contains("watching")
                })
                .cloned()
                .unwrap_or_default();
            Some(TubeSearchItem::Video(TubeVideoSummary {
                thumbnail_url: thumb.unwrap_or_else(|| video_thumbnail(&content_id)),
                video_id: content_id,
                title,
                channel_id,
                channel_name,
                channel_avatar_url: avatar,
                duration_secs,
                published_text,
                views,
                kind: if is_upcoming {
                    TubeVideoKind::Upcoming
                } else if is_live {
                    TubeVideoKind::Live
                } else {
                    TubeVideoKind::Video
                },
                ..Default::default()
            }))
        }
    }
}

/// `channelRenderer` (search / grids).
pub fn parse_channel_renderer(v: &Value) -> Option<TubeChannelSummary> {
    let channel_id = v.get("channelId").and_then(Value::as_str)?;
    if !is_valid_yt_channel_id(channel_id) {
        return None;
    }
    let sub_text = v.get("subscriberCountText").and_then(text);
    let video_count_text = v.get("videoCountText").and_then(text);
    // YouTube moved the @handle into `subscriberCountText` and the subscriber
    // count into `videoCountText`; accept either arrangement.
    let mut handle = handle_of(v.get("navigationEndpoint").unwrap_or(&Value::Null));
    let mut subscriber_count_text = None;
    for t in [sub_text, video_count_text].into_iter().flatten() {
        if t.starts_with('@') && handle.is_none() {
            handle = Some(t);
        } else if t.to_ascii_lowercase().contains("subscriber") {
            subscriber_count_text = Some(t);
        }
    }
    Some(TubeChannelSummary {
        channel_id: channel_id.to_string(),
        name: v.get("title").and_then(text).unwrap_or_default(),
        handle,
        avatar_url: v.get("thumbnail").and_then(best_thumbnail),
        verified: is_verified(v),
        is_artist: is_artist_badged(v, "ownerBadges"),
        subscriber_count_text,
        description_snippet: v.get("descriptionSnippet").and_then(text),
        subscribed: false,
    })
}

/// `playlistRenderer` (search / grids).
pub fn parse_playlist_renderer(v: &Value) -> Option<TubeRemotePlaylistSummary> {
    let playlist_id = v.get("playlistId").and_then(Value::as_str)?;
    if !is_valid_yt_playlist_id(playlist_id) {
        return None;
    }
    let byline = v.get("shortBylineText").or_else(|| v.get("longBylineText"));
    let thumbnail_url = v
        .pointer("/thumbnails/0")
        .and_then(best_thumbnail)
        .or_else(|| v.get("thumbnail").and_then(best_thumbnail))
        .or_else(|| {
            v.pointer("/thumbnailRenderer/playlistVideoThumbnailRenderer/thumbnail")
                .and_then(best_thumbnail)
        });
    let video_count = v
        .get("videoCount")
        .and_then(json_u64)
        .or_else(|| {
            v.get("videoCountText")
                .and_then(text)
                .as_deref()
                .and_then(parse_count)
        })
        .or_else(|| {
            v.get("videoCountShortText")
                .and_then(text)
                .as_deref()
                .and_then(parse_count)
        });
    Some(TubeRemotePlaylistSummary {
        playlist_id: playlist_id.to_string(),
        title: v.get("title").and_then(text).unwrap_or_default(),
        channel_id: byline
            .and_then(browse_id_of)
            .filter(|id| is_valid_yt_channel_id(id)),
        channel_name: byline.and_then(text),
        thumbnail_url,
        video_count,
        saved: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn text_nodes_and_counts() {
        assert_eq!(text(&json!({"simpleText": " Hi "})).as_deref(), Some("Hi"));
        assert_eq!(
            text(&json!({"runs": [{"text": "a"}, {"text": "b"}]})).as_deref(),
            Some("ab")
        );
        assert_eq!(text(&json!({"content": "vm"})).as_deref(), Some("vm"));
        assert_eq!(text(&json!({"runs": []})), None);
        assert_eq!(parse_count("1,234,567 views"), Some(1_234_567));
        assert_eq!(parse_count("1.2K views"), Some(1_200));
        assert_eq!(parse_count("3.4M subscribers"), Some(3_400_000));
        assert_eq!(parse_count("2B"), Some(2_000_000_000));
        assert_eq!(parse_count("No views"), Some(0));
        assert_eq!(
            parse_count("like this video along with 12,345 other people"),
            Some(12_345)
        );
        assert_eq!(parse_count("views"), None);
        assert_eq!(parse_count("2 million views"), Some(2_000_000));
        assert_eq!(parse_count("1.5 billion views"), Some(1_500_000_000));
        assert_eq!(parse_count("12 thousand watching"), Some(12_000));
        assert_eq!(
            parse_count("2 months ago"),
            Some(2),
            "only multiplier words, not any m-word"
        );
        assert_eq!(
            parse_count("5 Mio. Aufrufe"),
            Some(5),
            "unknown locales degrade, never over-multiply"
        );
        assert_eq!(parse_duration_text("1:02:03"), Some(3723));
        assert_eq!(parse_duration_text("12:34"), Some(754));
        assert_eq!(parse_duration_text("LIVE"), None);
    }

    #[test]
    fn channel_renderer_artist_badge() {
        let channel = |style: &str| {
            parse_channel_renderer(&json!({
                "channelId": "UCfictionalChannel000001",
                "title": {"simpleText": "Paper Lanterns"},
                "ownerBadges": [{"metadataBadgeRenderer": {"style": style}}]
            }))
            .expect("channel")
        };
        assert!(channel("BADGE_STYLE_TYPE_VERIFIED_ARTIST").is_artist);
        assert!(!channel("BADGE_STYLE_TYPE_VERIFIED").is_artist);
    }

    #[test]
    fn thumbnails_pick_largest_allowlisted() {
        let v = json!({"thumbnails": [
            {"url": "https://i.ytimg.com/vi/x/default.jpg", "width": 120},
            {"url": "https://i.ytimg.com/vi/x/hq720.jpg?sqp=abc", "width": 1280},
            {"url": "https://evil.example/x.jpg", "width": 9999}
        ]});
        // Non-allowlisted hosts are ignored even when they are the largest.
        assert_eq!(
            best_thumbnail(&v).as_deref(),
            Some("https://i.ytimg.com/vi/x/hq720.jpg?sqp=abc")
        );
        let v = json!({"sources": [{"url": "//yt3.ggpht.com/abc=s88", "width": 88}]});
        assert_eq!(
            best_thumbnail(&v).as_deref(),
            Some("https://yt3.ggpht.com/abc=s88")
        );
    }
}
