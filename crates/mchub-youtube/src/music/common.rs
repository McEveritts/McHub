//! Shared zero-panic JSON navigation, entity extraction, duration/year parsing,
//! and renderer parsers (`musicResponsiveListItemRenderer`, `musicTwoRowItemRenderer`,
//! `musicNavigationButtonRenderer`).

use super::{
    ParseStats, RawAlbumRef, RawAlbumSummary, RawArtistRef, RawArtistSummary, RawItem,
    RawMoodCategory, RawPlaylistSummary, RawSectionEndpoint, RawThumbnail, RawTrack, RawVideoType,
};
use mchub_models::{is_valid_yt_video_id, music_sort_key, MusicAlbumKind};
use serde_json::Value;

/// Joins `runs[*].text` or returns `simpleText`, trimmed (`None` if empty).
pub fn runs_text(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(s) = val.get("simpleText").and_then(Value::as_str) {
        let t = s.trim();
        return (!t.is_empty()).then(|| t.to_string());
    }
    if let Some(s) = val.as_str() {
        let t = s.trim();
        return (!t.is_empty()).then(|| t.to_string());
    }
    let runs = val.get("runs")?.as_array()?;
    let mut out = String::new();
    for r in runs {
        if let Some(t) = r.get("text").and_then(Value::as_str) {
            out.push_str(t);
        }
    }
    let trimmed = out.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}

/// Joins `runs[*].text` preserving internal newlines (for descriptions/lyrics).
pub fn runs_text_preserve_lines(val: Option<&Value>) -> Option<String> {
    let val = val?;
    if let Some(s) = val.get("simpleText").and_then(Value::as_str) {
        return (!s.trim().is_empty()).then(|| s.to_string());
    }
    let runs = val.get("runs")?.as_array()?;
    let mut out = String::new();
    for r in runs {
        if let Some(t) = r.get("text").and_then(Value::as_str) {
            out.push_str(t);
        }
    }
    (!out.trim().is_empty()).then_some(out)
}

/// Extracts thumbnails from any YTM thumbnail wrapper (`musicThumbnailRenderer`,
/// `croppedSquareThumbnailRenderer`, `thumbnail.thumbnails`, or direct `thumbnails`).
pub fn extract_thumbnails(val: Option<&Value>) -> Vec<RawThumbnail> {
    let Some(val) = val else {
        return Vec::new();
    };
    let arr = val
        .pointer("/musicThumbnailRenderer/thumbnail/thumbnails")
        .or_else(|| val.pointer("/croppedSquareThumbnailRenderer/thumbnail/thumbnails"))
        .or_else(|| val.pointer("/thumbnail/thumbnails"))
        .or_else(|| val.get("thumbnails"))
        .and_then(Value::as_array);
    let Some(arr) = arr else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(url) = item.get("url").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if url.is_empty() {
            continue;
        }
        let width = item
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        let height = item
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .unwrap_or(0);
        out.push(RawThumbnail {
            url: url.to_string(),
            width,
            height,
        });
    }
    out
}

/// Picks the highest-resolution thumbnail URL from a slice.
pub fn best_thumbnail_url(thumbs: &[RawThumbnail]) -> Option<&str> {
    thumbs
        .iter()
        .max_by_key(|t| u64::from(t.width) * u64::from(t.height))
        .or_else(|| thumbs.last())
        .map(|t| t.url.as_str())
}

/// Picks the highest-resolution square thumbnail (`width > 0 && width == height`) when available,
/// falling back to the highest-resolution thumbnail overall (e.g. 16:9 video stills).
pub fn best_square_or_largest_thumbnail_url(thumbs: &[RawThumbnail]) -> Option<&str> {
    thumbs
        .iter()
        .filter(|t| t.width > 0 && t.width == t.height)
        .max_by_key(|t| u64::from(t.width) * u64::from(t.height))
        .map(|t| t.url.as_str())
        .or_else(|| best_thumbnail_url(thumbs))
}

/// Converts a 32-bit ARGB integer (`leftStripeColor`) to `"#rrggbb"`.
pub fn argb_to_hex(argb: u64) -> String {
    let r = (argb >> 16) & 0xff;
    let g = (argb >> 8) & 0xff;
    let b = argb & 0xff;
    format!("#{r:02x}{g:02x}{b:02x}")
}

/// Parses `"4:35"`, `"1:02:10"`, `"44 minutes"`, `"2 hours, 58 minutes"`, or `"30 seconds"`
/// into milliseconds.
pub fn parse_duration_ms(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    // Colon-separated mm:ss or hh:mm:ss
    if s.contains(':') && s.bytes().all(|b| b.is_ascii_digit() || b == b':') {
        let parts: Vec<u64> = s
            .split(':')
            .map(|p| p.parse::<u64>().ok())
            .collect::<Option<_>>()?;
        let secs = match parts.as_slice() {
            [m, sec] if *sec < 60 => m.checked_mul(60)?.checked_add(*sec)?,
            [h, m, sec] if *m < 60 && *sec < 60 => h
                .checked_mul(3600)?
                .checked_add(m.checked_mul(60)?)?
                .checked_add(*sec)?,
            _ => return None,
        };
        return secs.checked_mul(1_000);
    }
    // Prose duration ("44 minutes", "2 hours, 58 minutes", "1 hour, 2 minutes, 10 seconds")
    let lower = s.to_ascii_lowercase();
    let tokens: Vec<&str> = lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    let mut total_secs: u64 = 0;
    let mut matched = false;
    for pair in tokens.windows(2) {
        let Ok(n) = pair[0].parse::<u64>() else {
            continue;
        };
        if pair[1].starts_with("hour") || pair[1] == "hr" || pair[1] == "hrs" {
            total_secs = total_secs.saturating_add(n.saturating_mul(3600));
            matched = true;
        } else if pair[1].starts_with("min") {
            total_secs = total_secs.saturating_add(n.saturating_mul(60));
            matched = true;
        } else if pair[1].starts_with("sec") {
            total_secs = total_secs.saturating_add(n);
            matched = true;
        }
    }
    matched.then(|| total_secs.saturating_mul(1_000))
}

/// Extracts a plausible release year (`1900..=2100`) from a standalone token or bullet text.
pub fn parse_year(raw: &str) -> Option<u16> {
    let trimmed = raw.trim();
    if trimmed.len() == 4 && trimmed.bytes().all(|b| b.is_ascii_digit()) {
        let y = trimmed.parse::<u16>().ok()?;
        return (1900..=2100).contains(&y).then_some(y);
    }
    for part in trimmed.split('•').map(str::trim) {
        if part.len() == 4 && part.bytes().all(|b| b.is_ascii_digit()) {
            if let Ok(y) = part.parse::<u16>() {
                if (1900..=2100).contains(&y) {
                    return Some(y);
                }
            }
        }
    }
    None
}

/// Extracts `"12 songs"` / `"40 tracks"` / `"1,234 songs"` -> `Some(count)`.
pub fn parse_track_count(raw: &str) -> Option<u32> {
    let lower = raw.to_ascii_lowercase();
    for segment in lower.split('•') {
        let seg = segment.trim();
        if seg.contains("song") || seg.contains("track") || seg.contains("video") {
            let digits: String = seg
                .split_whitespace()
                .next()
                .unwrap_or("")
                .chars()
                .filter(|c| c.is_ascii_digit())
                .collect();
            if let Ok(n) = digits.parse::<u32>() {
                return Some(n);
            }
        }
    }
    None
}

/// Normalizes a YTM playlist browseId by stripping a leading `"VL"` prefix.
pub fn normalize_playlist_id(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("VL")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(trimmed)
        .to_string()
}

pub fn endpoint_browse_id(ep: Option<&Value>) -> Option<&str> {
    ep?.pointer("/browseEndpoint/browseId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn endpoint_browse_params(ep: Option<&Value>) -> Option<&str> {
    ep?.pointer("/browseEndpoint/params")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn endpoint_page_type(ep: Option<&Value>) -> Option<&str> {
    ep?.pointer(
        "/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
    )
    .and_then(Value::as_str)
}

pub fn endpoint_watch_video_id(ep: Option<&Value>) -> Option<&str> {
    ep?.pointer("/watchEndpoint/videoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_yt_video_id(s))
}

pub fn endpoint_watch_playlist_id(ep: Option<&Value>) -> Option<&str> {
    ep?.pointer("/watchEndpoint/playlistId")
        .or_else(|| ep?.pointer("/watchPlaylistEndpoint/playlistId"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

pub fn parse_video_type_str(raw: &str) -> RawVideoType {
    match raw {
        "MUSIC_VIDEO_TYPE_ATV" => RawVideoType::Atv,
        "MUSIC_VIDEO_TYPE_OMV" => RawVideoType::Omv,
        "MUSIC_VIDEO_TYPE_UGC" => RawVideoType::Ugc,
        "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC" => RawVideoType::OfficialSourceMusic,
        _ => RawVideoType::Unknown,
    }
}

pub fn endpoint_video_type(ep: Option<&Value>) -> Option<&str> {
    ep?.pointer(
        "/watchEndpoint/watchEndpointMusicSupportedConfigs/watchEndpointMusicConfig/musicVideoType",
    )
    .and_then(Value::as_str)
}

pub fn parse_section_endpoint(ep: Option<&Value>) -> Option<RawSectionEndpoint> {
    let browse_id = endpoint_browse_id(ep)?.to_string();
    let params = endpoint_browse_params(ep).map(str::to_string);
    Some(RawSectionEndpoint {
        browse_id,
        params,
        videos: false,
    })
}

/// Checks `badges` or `subtitleBadges` for `MUSIC_EXPLICIT_BADGE`.
pub fn has_explicit_badge(obj: &Value) -> bool {
    for key in ["badges", "subtitleBadges"] {
        if let Some(arr) = obj.get(key).and_then(Value::as_array) {
            for b in arr {
                if b.pointer("/musicInlineBadgeRenderer/icon/iconType")
                    .and_then(Value::as_str)
                    == Some("MUSIC_EXPLICIT_BADGE")
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Extracts a continuation token from `continuations` array or a trailing `continuationItemRenderer`.
pub fn extract_continuation(obj: &Value) -> Option<String> {
    if let Some(conts) = obj.get("continuations").and_then(Value::as_array) {
        for c in conts {
            if let Some(tok) = c
                .pointer("/nextContinuationData/continuation")
                .or_else(|| c.pointer("/nextRadioContinuationData/continuation"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Some(tok.to_string());
            }
        }
    }
    if let Some(items) = obj
        .get("contents")
        .or_else(|| obj.get("items"))
        .and_then(Value::as_array)
    {
        return continuation_from_items(items);
    }
    None
}

/// Rows of a follow-up page as YouTube Music sends them for playlists with more than 100 songs.
pub fn append_continuation_items(json: &Value) -> Option<&[Value]> {
    json.get("onResponseReceivedActions")?
        .as_array()?
        .iter()
        .find_map(|action| {
            action
                .pointer("/appendContinuationItemsAction/continuationItems")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
        })
}

/// Next-page token of a row list that ends in a `continuationItemRenderer`.
pub fn continuation_from_items(items: &[Value]) -> Option<String> {
    items.iter().rev().take(2).find_map(|it| {
        it.pointer("/continuationItemRenderer/continuationEndpoint/continuationCommand/token")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    })
}

/// Extracts useful navigation targets (`Go to album`, `Go to artist`, `View song credits`, `Start mix`)
/// from a row's `menu.menuRenderer.items`.
#[derive(Default)]
pub struct RowMenuHints {
    pub album: Option<RawAlbumRef>,
    pub artist: Option<RawArtistRef>,
    pub credits_browse_id: Option<String>,
    pub radio_playlist_id: Option<String>,
}

pub fn extract_menu_hints(obj: &Value) -> RowMenuHints {
    let mut hints = RowMenuHints::default();
    let Some(items) = obj
        .pointer("/menu/menuRenderer/items")
        .and_then(Value::as_array)
    else {
        return hints;
    };
    for it in items {
        let Some(mni) = it.get("menuNavigationItemRenderer") else {
            continue;
        };
        let ep = mni.get("navigationEndpoint");
        if let Some(bid) = endpoint_browse_id(ep) {
            match endpoint_page_type(ep) {
                Some("MUSIC_PAGE_TYPE_TRACK_CREDITS") => {
                    hints.credits_browse_id = Some(bid.to_string());
                }
                Some("MUSIC_PAGE_TYPE_ALBUM") if hints.album.is_none() => {
                    hints.album = Some(RawAlbumRef {
                        id: Some(bid.to_string()),
                        name: String::new(),
                    });
                }
                Some("MUSIC_PAGE_TYPE_ARTIST") if hints.artist.is_none() => {
                    hints.artist = Some(RawArtistRef {
                        id: Some(bid.to_string()),
                        name: String::new(),
                    });
                }
                _ => {
                    if bid.starts_with("MPTC") && hints.credits_browse_id.is_none() {
                        hints.credits_browse_id = Some(bid.to_string());
                    }
                }
            }
        }
        if hints.radio_playlist_id.is_none() {
            if let Some(pid) = endpoint_watch_playlist_id(ep) {
                if pid.starts_with("RDAM") || pid.starts_with("RDEM") {
                    hints.radio_playlist_id = Some(pid.to_string());
                }
            }
        }
    }
    hints
}

pub fn parse_album_kind_word(word: &str) -> Option<MusicAlbumKind> {
    match word.trim().to_ascii_lowercase().as_str() {
        "album" => Some(MusicAlbumKind::Album),
        "single" => Some(MusicAlbumKind::Single),
        "ep" => Some(MusicAlbumKind::Ep),
        "compilation" => Some(MusicAlbumKind::Compilation),
        _ => None,
    }
}

pub fn is_separator_run(text: &str) -> bool {
    let t = text.trim();
    t.is_empty() || matches!(t, "•" | "·" | "," | "&" | "and" | "|")
}

pub fn is_plays_or_views_text(text: &str) -> bool {
    let lower = text.trim().to_ascii_lowercase();
    lower.ends_with(" plays")
        || lower.ends_with(" play")
        || lower.ends_with(" views")
        || lower.ends_with(" view")
        || lower.ends_with(" likes")
        || lower.ends_with(" subscribers")
        || lower.ends_with(" monthly audience")
        || lower.ends_with(" monthly listeners")
}

/// Splits a plain artist text like `"Kendrick Lamar & SZA"` into [`RawArtistRef`]s.
pub fn split_plain_artists(text: &str) -> Vec<RawArtistRef> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for piece in trimmed.split(" & ").flat_map(|p| p.split(", ")) {
        let name = piece.trim();
        if !name.is_empty() {
            out.push(RawArtistRef {
                id: None,
                name: name.to_string(),
            });
        }
    }
    out
}

/// Metadata extracted from a `runs` array (subtitle / flexColumn / longBylineText).
#[derive(Default)]
pub struct ParsedRunsMeta {
    pub entity_label: Option<String>,
    pub artists: Vec<RawArtistRef>,
    pub album: Option<RawAlbumRef>,
    pub duration_ms: Option<u64>,
    pub year: Option<u16>,
    pub plays_text: Option<String>,
    pub track_count: Option<u32>,
    pub album_kind: Option<MusicAlbumKind>,
    pub plain_segments: Vec<String>,
}

/// Walks a `runs` array and classifies artist links, album links, entity labels (`Song`/`Video`/
/// `Album`/`Single`/`EP`/`Artist`/`Playlist`), duration, year, plays/views, and song counts.
pub fn parse_runs_meta(text_obj: Option<&Value>) -> ParsedRunsMeta {
    let mut meta = ParsedRunsMeta::default();
    let Some(runs) = text_obj
        .and_then(|v| v.get("runs"))
        .and_then(Value::as_array)
    else {
        return meta;
    };

    // Group runs between `" • "` bullet delimiters so we know which bullet holds artists vs album vs stats.
    let mut segments: Vec<Vec<&Value>> = vec![Vec::new()];
    for run in runs {
        let txt = run.get("text").and_then(Value::as_str).unwrap_or("");
        if txt.trim() == "•" || txt.trim() == "·" {
            segments.push(Vec::new());
        } else {
            segments.last_mut().unwrap().push(run);
        }
    }

    for (seg_idx, seg) in segments.into_iter().enumerate() {
        if seg.is_empty() {
            continue;
        }
        let seg_text: String = seg
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        let trimmed = seg_text.trim();
        if trimmed.is_empty() {
            continue;
        }

        // Check linked runs inside this bullet segment first.
        let mut linked_artist = false;
        let mut linked_album = false;
        for run in &seg {
            let txt = run.get("text").and_then(Value::as_str).unwrap_or("").trim();
            if txt.is_empty() || is_separator_run(txt) {
                continue;
            }
            let ep = run.get("navigationEndpoint");
            if let Some(bid) = endpoint_browse_id(ep) {
                match endpoint_page_type(ep) {
                    Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL") => {
                        if !meta.artists.iter().any(|a| a.id.as_deref() == Some(bid)) {
                            meta.artists.push(RawArtistRef {
                                id: Some(bid.to_string()),
                                name: txt.to_string(),
                            });
                        }
                        linked_artist = true;
                    }
                    Some("MUSIC_PAGE_TYPE_ALBUM") => {
                        if meta.album.is_none() {
                            meta.album = Some(RawAlbumRef {
                                id: Some(bid.to_string()),
                                name: txt.to_string(),
                            });
                        }
                        linked_album = true;
                    }
                    _ => {}
                }
            }
        }
        if linked_artist || linked_album {
            continue;
        }

        // Unlinked bullet segment classification (also split on embedded `•`/`·` in single-run strings).
        for (sub_idx, sub_piece) in trimmed
            .split(['•', '·'])
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .enumerate()
        {
            let lower = sub_piece.to_ascii_lowercase();
            if seg_idx == 0
                && sub_idx == 0
                && matches!(
                    lower.as_str(),
                    "song"
                        | "video"
                        | "album"
                        | "single"
                        | "ep"
                        | "compilation"
                        | "artist"
                        | "playlist"
                        | "chart"
                        | "station"
                        | "podcast"
                        | "episode"
                        | "profile"
                )
            {
                meta.entity_label = Some(lower.clone());
                if let Some(k) = parse_album_kind_word(&lower) {
                    meta.album_kind = Some(k);
                }
                continue;
            }
            if meta.album_kind.is_none() {
                if let Some(k) = parse_album_kind_word(&lower) {
                    meta.album_kind = Some(k);
                    continue;
                }
            }
            if meta.duration_ms.is_none() && sub_piece.contains(':') {
                if let Some(ms) = parse_duration_ms(sub_piece) {
                    meta.duration_ms = Some(ms);
                    continue;
                }
            }
            if meta.year.is_none() {
                if let Some(y) = parse_year(sub_piece) {
                    meta.year = Some(y);
                    continue;
                }
            }
            if meta.track_count.is_none() {
                if let Some(tc) = parse_track_count(sub_piece) {
                    meta.track_count = Some(tc);
                    continue;
                }
            }
            if is_plays_or_views_text(sub_piece) {
                if meta.plays_text.is_none() {
                    meta.plays_text = Some(sub_piece.to_string());
                }
                continue;
            }
            meta.plain_segments.push(sub_piece.to_string());
        }
    }

    meta
}

/// Optional context hint telling [`parse_responsive_list_item`] what kind of shelf/filter
/// a row belongs to when the row itself omits an explicit `"Song"` / `"Video"` / `"Album"` label.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RowKindHint {
    #[default]
    Auto,
    Track,
    Video,
    Album,
    Artist,
    Playlist,
}

/// Parses one `musicResponsiveListItemRenderer` object into a typed [`RawItem`].
/// Never panics; skips non-music items (podcasts/episodes) and counts them in `stats`.
pub fn parse_responsive_list_item(
    obj: &Value,
    hint: RowKindHint,
    stats: &mut ParseStats,
) -> Option<RawItem> {
    let nav = obj.get("navigationEndpoint");
    let nav_browse_id = endpoint_browse_id(nav);
    let nav_page_type = endpoint_page_type(nav);

    // Check non-music page types early.
    if matches!(
        nav_page_type,
        Some(
            "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"
                | "MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE"
        )
    ) {
        stats.skipped_renderers += 1;
        return None;
    }

    // Collect flex columns text values.
    let flex_cols: Vec<Option<&Value>> = obj
        .get("flexColumns")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|c| c.pointer("/musicResponsiveListItemFlexColumnRenderer/text"))
                .collect()
        })
        .unwrap_or_default();

    let title = flex_cols
        .first()
        .and_then(|c| runs_text(*c))
        .unwrap_or_default();
    if title.is_empty() {
        stats.degraded_rows += 1;
        return None;
    }

    let thumbnails = extract_thumbnails(obj.get("thumbnail"));
    let explicit = has_explicit_badge(obj);

    // Determine browse entity kind (Album / Artist / Playlist) if navigationEndpoint points to one.
    match nav_page_type {
        Some("MUSIC_PAGE_TYPE_ALBUM") => {
            let Some(id) = nav_browse_id else {
                stats.degraded_rows += 1;
                return None;
            };
            let meta = parse_runs_meta(flex_cols.get(1).copied().flatten());
            let mut artists = meta.artists;
            if artists.is_empty() {
                if let Some(first_plain) = meta.plain_segments.first() {
                    artists = split_plain_artists(first_plain);
                }
            }
            return Some(RawItem::Album(RawAlbumSummary {
                id: id.to_string(),
                title,
                artists,
                kind: meta.album_kind.unwrap_or(MusicAlbumKind::Album),
                year: meta.year,
                explicit,
                thumbnails,
            }));
        }
        Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL") => {
            let Some(id) = nav_browse_id else {
                stats.degraded_rows += 1;
                return None;
            };
            let meta = parse_runs_meta(flex_cols.get(1).copied().flatten());
            let subtitle = meta
                .plays_text
                .or_else(|| meta.plain_segments.first().cloned())
                .or_else(|| runs_text(flex_cols.get(1).copied().flatten()));
            return Some(RawItem::Artist(RawArtistSummary {
                id: id.to_string(),
                name: title,
                subtitle,
                thumbnails,
            }));
        }
        Some("MUSIC_PAGE_TYPE_PLAYLIST") => {
            let Some(raw_id) = nav_browse_id else {
                stats.degraded_rows += 1;
                return None;
            };
            let meta = parse_runs_meta(flex_cols.get(1).copied().flatten());
            let owner = meta
                .artists
                .first()
                .map(|a| a.name.clone())
                .or_else(|| meta.plain_segments.first().cloned());
            let subtitle = runs_text(flex_cols.get(1).copied().flatten());
            return Some(RawItem::Playlist(RawPlaylistSummary {
                id: normalize_playlist_id(raw_id),
                title,
                subtitle,
                owner,
                track_count: meta.track_count,
                thumbnails,
            }));
        }
        _ => {}
    }

    // Fallback when browseId is present without music pageType config (e.g. trimmed or odd rows).
    if let Some(id) = nav_browse_id {
        if id.starts_with("MPREb_") || hint == RowKindHint::Album {
            let meta = parse_runs_meta(flex_cols.get(1).copied().flatten());
            let mut artists = meta.artists;
            if artists.is_empty() {
                if let Some(first_plain) = meta.plain_segments.first() {
                    artists = split_plain_artists(first_plain);
                }
            }
            return Some(RawItem::Album(RawAlbumSummary {
                id: id.to_string(),
                title,
                artists,
                kind: meta.album_kind.unwrap_or(MusicAlbumKind::Album),
                year: meta.year,
                explicit,
                thumbnails,
            }));
        }
        if id.starts_with("UC") || hint == RowKindHint::Artist {
            let subtitle = runs_text(flex_cols.get(1).copied().flatten());
            return Some(RawItem::Artist(RawArtistSummary {
                id: id.to_string(),
                name: title,
                subtitle,
                thumbnails,
            }));
        }
        if id.starts_with("VL") || hint == RowKindHint::Playlist {
            let meta = parse_runs_meta(flex_cols.get(1).copied().flatten());
            return Some(RawItem::Playlist(RawPlaylistSummary {
                id: normalize_playlist_id(id),
                title,
                subtitle: runs_text(flex_cols.get(1).copied().flatten()),
                owner: meta
                    .artists
                    .first()
                    .map(|a| a.name.clone())
                    .or_else(|| meta.plain_segments.first().cloned()),
                track_count: meta.track_count,
                thumbnails,
            }));
        }
    }

    // Track / Video row extraction.
    let overlay_ep = obj.pointer(
        "/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint",
    );
    let title_ep = flex_cols
        .first()
        .and_then(|c| c.and_then(|v| v.pointer("/runs/0/navigationEndpoint")));

    let mvt_raw = endpoint_video_type(overlay_ep)
        .or_else(|| endpoint_video_type(title_ep))
        .or_else(|| endpoint_video_type(nav));
    if mvt_raw == Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE") {
        stats.skipped_renderers += 1;
        return None;
    }
    let video_type = mvt_raw.map(parse_video_type_str).unwrap_or_default();

    let video_id = obj
        .pointer("/playlistItemData/videoId")
        .and_then(Value::as_str)
        .filter(|s| is_valid_yt_video_id(s))
        .or_else(|| endpoint_watch_video_id(overlay_ep))
        .or_else(|| endpoint_watch_video_id(title_ep))
        .or_else(|| endpoint_watch_video_id(nav));

    let unavailable = obj
        .get("musicItemRendererDisplayPolicy")
        .and_then(Value::as_str)
        == Some("MUSIC_ITEM_RENDERER_DISPLAY_POLICY_GREY_OUT");

    let Some(video_id) = video_id else {
        stats.degraded_rows += 1;
        return None;
    };

    // Parse metadata from flex columns 1..N.
    let mut artists: Vec<RawArtistRef> = Vec::new();
    let mut album: Option<RawAlbumRef> = None;
    let mut duration_ms: Option<u64> = None;
    let mut year: Option<u16> = None;
    let mut plays_text: Option<String> = None;
    let mut entity_label: Option<String> = None;
    let mut plain_fallbacks: Vec<String> = Vec::new();

    for (col_idx, col) in flex_cols.iter().enumerate().skip(1) {
        let meta = parse_runs_meta(*col);
        if entity_label.is_none() {
            entity_label = meta.entity_label;
        }
        for a in meta.artists {
            if !artists
                .iter()
                .any(|x| (a.id.is_some() && x.id == a.id) || x.name.eq_ignore_ascii_case(&a.name))
            {
                artists.push(a);
            }
        }
        if album.is_none() && meta.album.is_some() {
            album = meta.album;
        }
        if duration_ms.is_none() {
            duration_ms = meta.duration_ms;
        }
        if year.is_none() {
            year = meta.year;
        }
        if plays_text.is_none() {
            plays_text = meta.plays_text;
        }
        if col_idx == 1 {
            plain_fallbacks.extend(meta.plain_segments);
        } else if album.is_none() {
            // In suggestions/playlist rows, col 2+ sometimes carries plain album name.
            if let Some(seg) = meta.plain_segments.into_iter().next() {
                if !is_plays_or_views_text(&seg) && parse_duration_ms(&seg).is_none() {
                    album = Some(RawAlbumRef {
                        id: None,
                        name: seg,
                    });
                }
            }
        }
    }

    if artists.is_empty() {
        if let Some(first_plain) = plain_fallbacks.first() {
            artists = split_plain_artists(first_plain);
        }
    }

    // Check fixedColumns for duration (album tracks, playlist tracks, olak tracks).
    if duration_ms.is_none() {
        if let Some(fixed) = obj.get("fixedColumns").and_then(Value::as_array) {
            for fc in fixed {
                if let Some(txt) =
                    runs_text(fc.pointer("/musicResponsiveListItemFixedColumnRenderer/text"))
                {
                    if let Some(ms) = parse_duration_ms(&txt) {
                        duration_ms = Some(ms);
                        break;
                    }
                }
            }
        }
    }

    // Track number / chart rank from `index` (album pages) or `customIndexColumn` (chart playlists).
    let track_no = runs_text(obj.get("index"))
        .or_else(|| {
            runs_text(obj.pointer("/customIndexColumn/musicCustomIndexColumnRenderer/text"))
        })
        .and_then(|s| s.parse::<u16>().ok())
        .filter(|&n| n > 0);

    // Enrich from menu items (`View song credits`, `Go to album`, `Go to artist`, `Start mix`).
    let menu = extract_menu_hints(obj);
    if let Some(menu_alb) = menu.album {
        match &mut album {
            Some(existing) if existing.id.is_none() => existing.id = menu_alb.id,
            None if !menu_alb.name.is_empty() || menu_alb.id.is_some() => album = Some(menu_alb),
            _ => {}
        }
    }
    if artists.is_empty() {
        if let Some(ma) = menu.artist {
            if !ma.name.is_empty() {
                artists.push(ma);
            }
        }
    }

    let track = RawTrack {
        video_id: video_id.to_string(),
        video_type,
        title,
        artists,
        album,
        duration_ms,
        explicit,
        track_no,
        year,
        plays_text,
        thumbnails,
        credits_browse_id: menu.credits_browse_id,
        radio_playlist_id: menu.radio_playlist_id,
        unavailable,
    };

    let is_video_item = match hint {
        RowKindHint::Video => true,
        RowKindHint::Track => false,
        _ => entity_label.as_deref() == Some("video"),
    };

    if is_video_item {
        Some(RawItem::Video(track))
    } else {
        Some(RawItem::Track(track))
    }
}

/// Parses one `musicTwoRowItemRenderer` card (carousels & grids across Home, Explore,
/// New Releases, Charts, Artist, Album, Related).
pub fn parse_two_row_item(obj: &Value, stats: &mut ParseStats) -> Option<RawItem> {
    let title = runs_text(obj.get("title"))?;
    let nav = obj
        .get("navigationEndpoint")
        .or_else(|| obj.pointer("/title/runs/0/navigationEndpoint"));
    let browse_id = endpoint_browse_id(nav);
    let page_type = endpoint_page_type(nav);
    let thumbnails = extract_thumbnails(obj.get("thumbnailRenderer"));
    let explicit = has_explicit_badge(obj);
    let meta = parse_runs_meta(obj.get("subtitle"));

    if matches!(
        page_type,
        Some(
            "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"
                | "MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE"
        )
    ) {
        stats.skipped_renderers += 1;
        return None;
    }

    match page_type {
        Some("MUSIC_PAGE_TYPE_ALBUM") => {
            let id = browse_id?.to_string();
            let mut artists = meta.artists;
            if artists.is_empty() {
                if let Some(p) = meta.plain_segments.first() {
                    artists = split_plain_artists(p);
                }
            }
            return Some(RawItem::Album(RawAlbumSummary {
                id,
                title,
                artists,
                kind: meta.album_kind.unwrap_or(MusicAlbumKind::Album),
                year: meta.year,
                explicit,
                thumbnails,
            }));
        }
        Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL") => {
            let id = browse_id?.to_string();
            let subtitle = meta
                .plays_text
                .or_else(|| meta.plain_segments.first().cloned())
                .or_else(|| runs_text(obj.get("subtitle")));
            return Some(RawItem::Artist(RawArtistSummary {
                id,
                name: title,
                subtitle,
                thumbnails,
            }));
        }
        Some("MUSIC_PAGE_TYPE_PLAYLIST") => {
            let id = normalize_playlist_id(browse_id?);
            let owner = meta
                .artists
                .first()
                .map(|a| a.name.clone())
                .or_else(|| meta.plain_segments.first().cloned());
            return Some(RawItem::Playlist(RawPlaylistSummary {
                id,
                title,
                subtitle: runs_text(obj.get("subtitle")),
                owner,
                track_count: meta.track_count,
                thumbnails,
            }));
        }
        _ => {}
    }

    // Watch endpoint card (video or song card).
    let overlay_ep = obj.pointer(
        "/thumbnailOverlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint",
    );
    let video_id = endpoint_watch_video_id(nav).or_else(|| endpoint_watch_video_id(overlay_ep));
    if let Some(vid) = video_id {
        let mvt_raw = endpoint_video_type(nav).or_else(|| endpoint_video_type(overlay_ep));
        if mvt_raw == Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE") {
            stats.skipped_renderers += 1;
            return None;
        }
        let video_type = mvt_raw.map(parse_video_type_str).unwrap_or_default();
        let mut artists = meta.artists;
        if artists.is_empty() {
            if let Some(p) = meta.plain_segments.first() {
                artists = split_plain_artists(p);
            }
        }
        let track = RawTrack {
            video_id: vid.to_string(),
            video_type,
            title,
            artists,
            album: meta.album,
            duration_ms: meta.duration_ms,
            explicit,
            track_no: None,
            year: meta.year,
            plays_text: meta.plays_text,
            thumbnails,
            credits_browse_id: None,
            radio_playlist_id: endpoint_watch_playlist_id(nav).map(str::to_string),
            unavailable: false,
        };
        return if video_type.is_audio_track() {
            Some(RawItem::Track(track))
        } else {
            Some(RawItem::Video(track))
        };
    }

    // Fallback by browseId prefix when pageType omitted.
    if let Some(id) = browse_id {
        if id.starts_with("MPREb_") {
            return Some(RawItem::Album(RawAlbumSummary {
                id: id.to_string(),
                title,
                artists: meta.artists,
                kind: meta.album_kind.unwrap_or(MusicAlbumKind::Album),
                year: meta.year,
                explicit,
                thumbnails,
            }));
        }
        if id.starts_with("VL") {
            return Some(RawItem::Playlist(RawPlaylistSummary {
                id: normalize_playlist_id(id),
                title,
                subtitle: runs_text(obj.get("subtitle")),
                owner: meta.plain_segments.first().cloned(),
                track_count: meta.track_count,
                thumbnails,
            }));
        }
        if id.starts_with("UC") {
            return Some(RawItem::Artist(RawArtistSummary {
                id: id.to_string(),
                name: title,
                subtitle: runs_text(obj.get("subtitle")),
                thumbnails,
            }));
        }
    }

    stats.degraded_rows += 1;
    None
}

/// Parses one `musicNavigationButtonRenderer` (mood/genre/explore nav tile).
pub fn parse_nav_button(obj: &Value) -> Option<RawMoodCategory> {
    let title = runs_text(obj.get("buttonText"))?;
    let ep = obj.get("clickCommand");
    let browse_id = endpoint_browse_id(ep)?.to_string();
    let params = endpoint_browse_params(ep).map(str::to_string);
    let tint_hex = obj
        .pointer("/solid/leftStripeColor")
        .and_then(Value::as_u64)
        .map(argb_to_hex);
    Some(RawMoodCategory {
        title,
        browse_id,
        params,
        tint_hex,
    })
}

/// Strips noisy video/release suffixes (`(Official Music Video)`, `[Official Audio]`, etc.),
/// folds diacritics/case, and strips punctuation for deterministic audio-track matching.
pub fn normalize_title_for_match(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    // Iteratively strip trailing parenthetical/bracketed video/audio noise tags.
    loop {
        let trimmed = s.trim_end();
        let stripped = strip_trailing_noise_group(trimmed, '(', ')')
            .or_else(|| strip_trailing_noise_group(trimmed, '[', ']'));
        match stripped {
            Some(next) if next.len() < trimmed.len() => s = next.to_string(),
            _ => break,
        }
    }
    let key = music_sort_key(&s);
    collapse_alnum(&key)
}

fn strip_trailing_noise_group(s: &str, open: char, close: char) -> Option<&str> {
    let rest = s.strip_suffix(close)?;
    let idx = rest.rfind(open)?;
    let inside = rest[idx + open.len_utf8()..].trim().to_ascii_lowercase();
    let is_noise = inside.contains("official")
        || inside.contains("music video")
        || inside.contains("lyric")
        || inside.contains("visualizer")
        || inside == "audio"
        || inside == "video"
        || inside == "hd"
        || inside == "4k"
        || inside == "explicit"
        || inside == "clean";
    if is_noise {
        Some(rest[..idx].trim_end())
    } else {
        None
    }
}

/// Normalizes an artist name for song-search matching (folds diacritics, drops punctuation).
pub fn normalize_artist_for_match(raw: &str) -> String {
    let key = music_sort_key(raw);
    collapse_alnum(&key)
}

fn collapse_alnum(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = true;
    for ch in raw.chars() {
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}
