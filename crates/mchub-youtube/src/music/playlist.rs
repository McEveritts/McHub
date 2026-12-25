//! Parser for YouTube Music playlist browse responses (`VLRDCLAK...`, `VLPL...`,
//! `VLOLAK5uy_...` album audio playlists, and playlist continuations).

use super::common::{
    append_continuation_items, continuation_from_items, extract_continuation, extract_thumbnails,
    normalize_playlist_id, parse_duration_ms, parse_responsive_list_item, parse_runs_meta,
    parse_track_count, parse_year, runs_text, runs_text_preserve_lines, RowKindHint,
};
use super::{RawItem, RawPlaylistPage};
use serde_json::Value;

/// Parses an initial or continuation YouTube Music playlist browse payload.
pub fn parse_playlist(playlist_id: &str, json: &Value) -> RawPlaylistPage {
    let mut page = RawPlaylistPage {
        id: normalize_playlist_id(playlist_id),
        ..Default::default()
    };

    // 1. Follow-up pages. Playlists with more than 100 songs answer with
    //    `appendContinuationItemsAction`; the two `continuationContents` shapes are older ones.
    if let Some(items) = append_continuation_items(json) {
        parse_rows(items, &mut page);
        page.next_cursor = continuation_from_items(items);
        return page;
    }
    if let Some(cont) = json.pointer("/continuationContents/musicPlaylistShelfContinuation") {
        parse_shelf_rows(cont, &mut page);
        page.next_cursor = extract_continuation(cont);
        return page;
    }
    if let Some(sl_cont) = json.pointer("/continuationContents/sectionListContinuation") {
        if let Some(sections) = sl_cont.get("contents").and_then(Value::as_array) {
            for sec in sections {
                if let Some(shelf) = sec
                    .get("musicPlaylistShelfRenderer")
                    .or_else(|| sec.get("musicShelfRenderer"))
                {
                    parse_shelf_rows(shelf, &mut page);
                    if page.next_cursor.is_none() {
                        page.next_cursor = extract_continuation(shelf);
                    }
                } else {
                    page.stats.skipped_renderers += 1;
                }
            }
        }
        return page;
    }

    // 2. Header (present on editorial/user playlists; absent on raw OLAK audio playlists).
    let header = json
        .pointer("/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer")
        .or_else(|| {
            json.pointer("/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicEditablePlaylistDetailHeaderRenderer/header/musicResponsiveHeaderRenderer")
        })
        .or_else(|| json.pointer("/header/musicDetailHeaderRenderer"));

    if let Some(hdr) = header {
        page.title = runs_text(hdr.get("title")).unwrap_or_default();
        page.thumbnails = extract_thumbnails(hdr.get("thumbnail"));
        page.description = runs_text_preserve_lines(
            hdr.pointer("/description/musicDescriptionShelfRenderer/description")
                .or_else(|| hdr.get("description")),
        )
        .unwrap_or_default();

        let sub = parse_runs_meta(hdr.get("subtitle"));
        let strap = parse_runs_meta(hdr.get("straplineTextOne"));
        page.year = sub
            .year
            .or_else(|| runs_text(hdr.get("subtitle")).and_then(|s| parse_year(&s)));
        page.owner = strap
            .artists
            .first()
            .map(|a| a.name.clone())
            .or_else(|| strap.plain_segments.first().cloned())
            .or_else(|| sub.artists.first().map(|a| a.name.clone()))
            .or_else(|| sub.plain_segments.first().cloned());

        if let Some(sec_sub) = runs_text(hdr.get("secondSubtitle")) {
            page.track_count = parse_track_count(&sec_sub);
            for part in sec_sub.split('•').map(str::trim) {
                if page.duration_ms.is_none() {
                    page.duration_ms = parse_duration_ms(part);
                }
            }
        }
    }

    // 3. Playlist shelf tracks & continuations.
    let sec_list = json
        .pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer")
        .or_else(|| {
            json.pointer(
                "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer",
            )
        });

    if let Some(sl) = sec_list {
        if let Some(sections) = sl.get("contents").and_then(Value::as_array) {
            for sec in sections {
                if let Some(shelf) = sec
                    .get("musicPlaylistShelfRenderer")
                    .or_else(|| sec.get("musicShelfRenderer"))
                {
                    if let Some(pid) = shelf
                        .get("playlistId")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        page.id = normalize_playlist_id(pid);
                    }
                    parse_shelf_rows(shelf, &mut page);
                    if page.next_cursor.is_none() {
                        page.next_cursor = extract_continuation(shelf);
                    }
                } else if sec.get("musicDescriptionShelfRenderer").is_some() {
                    if page.description.is_empty() {
                        page.description = runs_text_preserve_lines(
                            sec.pointer("/musicDescriptionShelfRenderer/description"),
                        )
                        .unwrap_or_default();
                    }
                } else {
                    page.stats.skipped_renderers += 1;
                }
            }
        }
        // The section list has a continuation of its own. It leads to "Related playlists", never to
        // more songs, so it is not a next page.
    }

    if page.track_count.is_none() && !page.tracks.is_empty() {
        page.track_count = u32::try_from(page.tracks.len()).ok();
    }
    if page.duration_ms.is_none() {
        let sum: u64 = page.tracks.iter().filter_map(|t| t.duration_ms).sum();
        if sum > 0 {
            page.duration_ms = Some(sum);
        }
    }

    page
}

fn parse_shelf_rows(shelf: &Value, page: &mut RawPlaylistPage) {
    if let Some(rows) = shelf.get("contents").and_then(Value::as_array) {
        parse_rows(rows, page);
    }
}

fn parse_rows(rows: &[Value], page: &mut RawPlaylistPage) {
    for (idx, row) in rows.iter().enumerate() {
        if let Some(rli) = row.get("musicResponsiveListItemRenderer") {
            if let Some(RawItem::Track(mut track) | RawItem::Video(mut track)) =
                parse_responsive_list_item(rli, RowKindHint::Track, &mut page.stats)
            {
                if track.track_no.is_none() {
                    track.track_no = u16::try_from(idx + 1).ok();
                }
                page.tracks.push(track);
            }
        } else if row.get("continuationItemRenderer").is_some() {
            // The caller reads the next-page token from it.
        } else {
            page.stats.skipped_renderers += 1;
        }
    }
}
