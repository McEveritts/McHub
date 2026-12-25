//! Parser for YouTube Music `/next` responses (album queue, radio queue,
//! OMV watch-next, Lyrics/Related tab browse IDs, and radio continuations).

use super::common::{
    endpoint_browse_id, endpoint_video_type, extract_continuation, extract_menu_hints,
    extract_thumbnails, has_explicit_badge, parse_duration_ms, parse_runs_meta,
    parse_video_type_str, runs_text, split_plain_artists,
};
use super::{ParseStats, RawNextPage, RawTrack};
use mchub_models::is_valid_yt_video_id;
use serde_json::Value;

/// Parses an initial or continuation YouTube Music `/next` JSON payload.
pub fn parse_next(json: &Value) -> RawNextPage {
    let mut page = RawNextPage::default();

    // 1. Continuation response shape (`continuationContents.playlistPanelContinuation`).
    if let Some(ppc) = json.pointer("/continuationContents/playlistPanelContinuation") {
        parse_panel_contents(ppc, &mut page);
        page.next_cursor = extract_continuation(ppc);
        return page;
    }

    // 2. Standard initial response (`contents.singleColumnMusicWatchNextResultsRenderer`).
    let tabs = json
        .pointer(
            "/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs",
        )
        .and_then(Value::as_array);

    let Some(tabs) = tabs else {
        return page;
    };

    for tab_wrap in tabs {
        let Some(tab) = tab_wrap.get("tabRenderer") else {
            page.stats.skipped_renderers += 1;
            continue;
        };

        // Extract Up next playlistPanelRenderer if this tab has content.
        if let Some(panel) =
            tab.pointer("/content/musicQueueRenderer/content/playlistPanelRenderer")
        {
            parse_panel_contents(panel, &mut page);
            if page.next_cursor.is_none() {
                page.next_cursor = extract_continuation(panel);
            }
        }

        // Extract Lyrics and Related tab browseIds.
        let ep = tab.get("endpoint");
        if let Some(bid) = endpoint_browse_id(ep) {
            let page_type = ep.and_then(|e| {
                e.pointer(
                    "/browseEndpoint/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
                )
                .and_then(Value::as_str)
            });
            let title_lower = tab
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();

            if (page_type == Some("MUSIC_PAGE_TYPE_TRACK_LYRICS")
                || bid.starts_with("MPLY")
                || title_lower == "lyrics")
                && page.lyrics_browse_id.is_none()
            {
                page.lyrics_browse_id = Some(bid.to_string());
            } else if (page_type == Some("MUSIC_PAGE_TYPE_TRACK_RELATED")
                || bid.starts_with("MPTR")
                || title_lower == "related")
                && page.related_browse_id.is_none()
            {
                page.related_browse_id = Some(bid.to_string());
            }
        }
    }

    page
}

fn parse_panel_contents(panel: &Value, page: &mut RawNextPage) {
    let Some(items) = panel.get("contents").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        if let Some(ppvr) = item.get("playlistPanelVideoRenderer") {
            if let Some(track) = parse_panel_video_renderer(ppvr, &mut page.stats) {
                page.tracks.push(track);
            }
        } else if let Some(wrapper) = item.get("playlistPanelVideoWrapperRenderer") {
            let primary = wrapper
                .pointer("/primaryRenderer/playlistPanelVideoRenderer")
                .and_then(|v| parse_panel_video_renderer(v, &mut page.stats));
            if let Some(primary_track) = primary {
                let primary_id = primary_track.video_id.clone();
                if let Some(cps) = wrapper.get("counterpart").and_then(Value::as_array) {
                    for cp in cps {
                        if let Some(cp_track) = cp
                            .pointer("/counterpartRenderer/playlistPanelVideoRenderer")
                            .and_then(|v| parse_panel_video_renderer(v, &mut page.stats))
                        {
                            page.counterparts.push((primary_id.clone(), cp_track));
                        }
                    }
                }
                page.tracks.push(primary_track);
            }
        } else if item.get("automixPreviewVideoRenderer").is_some()
            || item.get("continuationItemRenderer").is_some()
        {
            // Expected non-track queue footer items; skip cleanly without degrading.
            page.stats.skipped_renderers += 1;
        } else {
            page.stats.skipped_renderers += 1;
        }
    }
}

fn parse_panel_video_renderer(obj: &Value, stats: &mut ParseStats) -> Option<RawTrack> {
    let video_id = obj
        .get("videoId")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| is_valid_yt_video_id(s));
    let Some(video_id) = video_id else {
        stats.degraded_rows += 1;
        return None;
    };

    let title = runs_text(obj.get("title")).unwrap_or_default();
    if title.is_empty() {
        stats.degraded_rows += 1;
        return None;
    }

    let nav = obj.get("navigationEndpoint");
    let mvt_raw = endpoint_video_type(nav);
    if mvt_raw == Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE") {
        stats.skipped_renderers += 1;
        return None;
    }
    let video_type = mvt_raw.map(parse_video_type_str).unwrap_or_default();

    let byline = parse_runs_meta(
        obj.get("longBylineText")
            .or_else(|| obj.get("shortBylineText")),
    );
    let mut artists = byline.artists;
    if artists.is_empty() {
        if let Some(short) = runs_text(obj.get("shortBylineText")) {
            artists = split_plain_artists(&short);
        } else if let Some(first) = byline.plain_segments.first() {
            artists = split_plain_artists(first);
        }
    }

    let mut album = byline.album;
    let duration_ms = runs_text(obj.get("lengthText"))
        .and_then(|t| parse_duration_ms(&t))
        .or(byline.duration_ms);
    let thumbnails = extract_thumbnails(obj.get("thumbnail"));
    let explicit = has_explicit_badge(obj);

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

    let unavailable = obj.get("unplayableText").is_some_and(|v| !v.is_null());

    Some(RawTrack {
        video_id: video_id.to_string(),
        video_type,
        title,
        artists,
        album,
        duration_ms,
        explicit,
        track_no: None,
        year: byline.year,
        plays_text: byline.plays_text,
        thumbnails,
        credits_browse_id: menu.credits_browse_id,
        radio_playlist_id: menu.radio_playlist_id,
        unavailable,
    })
}
