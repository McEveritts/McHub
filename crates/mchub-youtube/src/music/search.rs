//! Parsers for YouTube Music `/search` (all filters + unfiltered top result + continuations)
//! and `/music/get_search_suggestions` (queries + rich items).

use super::common::{
    endpoint_browse_id, endpoint_browse_params, endpoint_page_type, endpoint_video_type,
    endpoint_watch_playlist_id, endpoint_watch_video_id, extract_continuation, extract_thumbnails,
    has_explicit_badge, normalize_playlist_id, parse_responsive_list_item, parse_runs_meta,
    parse_video_type_str, runs_text, split_plain_artists, RowKindHint,
};
use super::{
    ParseStats, RawAlbumSummary, RawArtistRef, RawArtistSummary, RawItem, RawPlaylistSummary,
    RawSearchPage, RawSuggestionsPage, RawTrack,
};
use mchub_models::MusicAlbumKind;
use serde_json::Value;

/// YTM InnerTube search filter params verified against `probe/filters.json`.
pub const SEARCH_FILTER_SONGS: &str = "EgWKAQIIAWoSEAkQBRADEAQQChAQEBUQDhAR";
pub const SEARCH_FILTER_VIDEOS: &str = "EgWKAQIQAWoSEAkQBRADEAQQChAQEBUQDhAR";
pub const SEARCH_FILTER_ALBUMS: &str = "EgWKAQIYAWoSEAkQBRADEAQQChAQEBUQDhAR";
pub const SEARCH_FILTER_ARTISTS: &str = "EgWKAQIgAWoSEAkQBRADEAQQChAQEBUQDhAR";
pub const SEARCH_FILTER_FEATURED_PLAYLISTS: &str = "EgeKAQQoADgBahIQCRAFEAMQBBAKEBAQFRAOEBE%3D";
pub const SEARCH_FILTER_COMMUNITY_PLAYLISTS: &str = "EgeKAQQoAEABahIQCRAFEAMQBBAKEBAQFRAOEBE%3D";

/// Maps a normalized search filter type string (`songs`, `albums`, `artists`, `playlists`,
/// `featured_playlists`, `community_playlists`, `videos`) to its YTM search `params`.
pub fn search_filter_params(filter_type: Option<&str>) -> Option<&'static str> {
    match filter_type?.trim().to_ascii_lowercase().as_str() {
        "song" | "songs" | "track" | "tracks" => Some(SEARCH_FILTER_SONGS),
        "video" | "videos" => Some(SEARCH_FILTER_VIDEOS),
        "album" | "albums" => Some(SEARCH_FILTER_ALBUMS),
        "artist" | "artists" => Some(SEARCH_FILTER_ARTISTS),
        "playlist" | "playlists" | "featured" | "featured_playlists" => {
            Some(SEARCH_FILTER_FEATURED_PLAYLISTS)
        }
        "community" | "community_playlists" => Some(SEARCH_FILTER_COMMUNITY_PLAYLISTS),
        _ => None,
    }
}

fn hint_from_filter(filter_hint: Option<&str>) -> RowKindHint {
    match filter_hint
        .map(|s| s.trim().to_ascii_lowercase())
        .as_deref()
    {
        Some("song" | "songs" | "track" | "tracks") => RowKindHint::Track,
        Some("video" | "videos") => RowKindHint::Video,
        Some("album" | "albums") => RowKindHint::Album,
        Some("artist" | "artists") => RowKindHint::Artist,
        Some(
            "playlist"
            | "playlists"
            | "featured"
            | "featured_playlists"
            | "community"
            | "community_playlists",
        ) => RowKindHint::Playlist,
        _ => RowKindHint::Auto,
    }
}

fn hint_from_shelf_title(title: &str) -> RowKindHint {
    let lower = title.trim().to_ascii_lowercase();
    if lower.contains("song") {
        RowKindHint::Track
    } else if lower.contains("video") {
        RowKindHint::Video
    } else if lower.contains("album") {
        RowKindHint::Album
    } else if lower.contains("artist") {
        RowKindHint::Artist
    } else if lower.contains("playlist") {
        RowKindHint::Playlist
    } else {
        RowKindHint::Auto
    }
}

/// Parses an initial or continuation YouTube Music `/search` payload.
pub fn parse_search(json: &Value, filter_hint: Option<&str>) -> RawSearchPage {
    let mut page = RawSearchPage::default();
    let default_hint = hint_from_filter(filter_hint);

    // 1. Continuation response (`continuationContents.musicShelfContinuation`).
    if let Some(cont) = json.pointer("/continuationContents/musicShelfContinuation") {
        parse_shelf_items(cont, default_hint, &mut page);
        page.next_cursor = extract_continuation(cont);
        return page;
    }

    // 2. Initial tabbed search results.
    let tab_content = json
        .pointer("/contents/tabbedSearchResultsRenderer/tabs/0/tabRenderer/content")
        .or_else(|| json.get("contents"));
    let Some(sl) = tab_content.and_then(|c| c.get("sectionListRenderer")) else {
        return page;
    };

    // Extract filter chips (`Songs`, `Albums`, `Artists`, `Videos`, `Featured playlists`, `Community playlists`).
    if let Some(chips) = sl
        .pointer("/header/chipCloudRenderer/chips")
        .and_then(Value::as_array)
    {
        for chip in chips {
            let Some(cc) = chip.get("chipCloudChipRenderer") else {
                continue;
            };
            if let (Some(label), Some(params)) = (
                runs_text(cc.get("text")),
                endpoint_browse_params(cc.get("navigationEndpoint")).or_else(|| {
                    cc.pointer("/navigationEndpoint/searchEndpoint/params")
                        .and_then(Value::as_str)
                }),
            ) {
                page.filter_params.push((label, params.to_string()));
            }
        }
    }

    let Some(sections) = sl.get("contents").and_then(Value::as_array) else {
        return page;
    };

    for sec in sections {
        if let Some(card) = sec.get("musicCardShelfRenderer") {
            if page.top.is_none() {
                page.top = parse_card_shelf_top(card, &mut page.stats);
            }
            // Some card shelves also attach nested `contents` (e.g. top songs under top artist).
            if let Some(nested) = card.get("contents").and_then(Value::as_array) {
                for row in nested {
                    if let Some(rli) = row.get("musicResponsiveListItemRenderer") {
                        if let Some(mut item) =
                            parse_responsive_list_item(rli, RowKindHint::Auto, &mut page.stats)
                        {
                            name_artist_from_card(&mut item, page.top.as_ref());
                            push_search_item(&mut page, item);
                        }
                    } else if row.get("messageRenderer").is_some() {
                        // Label header like "More from YouTube" inside card shelf.
                    } else {
                        page.stats.skipped_renderers += 1;
                    }
                }
            }
        } else if let Some(shelf) = sec.get("musicShelfRenderer") {
            let title = runs_text(shelf.get("title")).unwrap_or_default();
            let shelf_hint = if default_hint != RowKindHint::Auto {
                default_hint
            } else {
                hint_from_shelf_title(&title)
            };
            parse_shelf_items(shelf, shelf_hint, &mut page);
            if page.next_cursor.is_none() {
                page.next_cursor = extract_continuation(shelf);
            }
        } else if let Some(isr) = sec.get("itemSectionRenderer") {
            if let Some(rows) = isr.get("contents").and_then(Value::as_array) {
                for row in rows {
                    if let Some(rli) = row.get("musicResponsiveListItemRenderer") {
                        if let Some(item) =
                            parse_responsive_list_item(rli, default_hint, &mut page.stats)
                        {
                            push_search_item(&mut page, item);
                        }
                    } else {
                        page.stats.skipped_renderers += 1;
                    }
                }
            }
        } else {
            page.stats.skipped_renderers += 1;
        }
    }

    if page.next_cursor.is_none() {
        page.next_cursor = extract_continuation(sl);
    }

    page
}

fn parse_shelf_items(shelf: &Value, hint: RowKindHint, page: &mut RawSearchPage) {
    let Some(rows) = shelf.get("contents").and_then(Value::as_array) else {
        return;
    };
    for row in rows {
        if let Some(rli) = row.get("musicResponsiveListItemRenderer") {
            if let Some(item) = parse_responsive_list_item(rli, hint, &mut page.stats) {
                push_search_item(page, item);
            }
        } else if row.get("continuationItemRenderer").is_some() {
            // Extracted separately.
        } else {
            page.stats.skipped_renderers += 1;
        }
    }
}

/// Songs listed on an artist's card do not repeat the artist's name.
fn name_artist_from_card(item: &mut RawItem, top: Option<&RawItem>) {
    if let (RawItem::Track(track) | RawItem::Video(track), Some(RawItem::Artist(artist))) =
        (item, top)
    {
        if track.artists.is_empty() {
            track.artists.push(RawArtistRef {
                id: Some(artist.id.clone()),
                name: artist.name.clone(),
            });
        }
    }
}

fn push_search_item(page: &mut RawSearchPage, item: RawItem) {
    match item {
        RawItem::Track(t) => page.songs.push(t),
        RawItem::Video(v) => page.videos.push(v),
        RawItem::Album(a) => page.albums.push(a),
        RawItem::Artist(a) => page.artists.push(a),
        RawItem::Playlist(p) => page.playlists.push(p),
        RawItem::Mood(_) => {}
    }
}

fn parse_card_shelf_top(card: &Value, stats: &mut ParseStats) -> Option<RawItem> {
    let title = runs_text(card.get("title"))?;
    let ep = card
        .get("onTap")
        .or_else(|| card.pointer("/title/runs/0/navigationEndpoint"));
    let browse_id = endpoint_browse_id(ep);
    let page_type = endpoint_page_type(ep);
    let thumbnails = extract_thumbnails(card.get("thumbnail"));
    let explicit = has_explicit_badge(card);
    let meta = parse_runs_meta(card.get("subtitle"));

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
                .or_else(|| runs_text(card.get("subtitle")));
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
                subtitle: runs_text(card.get("subtitle")),
                owner,
                track_count: meta.track_count,
                thumbnails,
            }));
        }
        Some(
            "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"
            | "MUSIC_PAGE_TYPE_NON_MUSIC_AUDIO_TRACK_PAGE",
        ) => {
            stats.skipped_renderers += 1;
            return None;
        }
        _ => {}
    }

    if let Some(vid) = endpoint_watch_video_id(ep) {
        let mvt = endpoint_video_type(ep)
            .map(parse_video_type_str)
            .unwrap_or_default();
        let mut artists = meta.artists;
        if artists.is_empty() {
            if let Some(p) = meta.plain_segments.first() {
                artists = split_plain_artists(p);
            }
        }
        let track = RawTrack {
            video_id: vid.to_string(),
            video_type: mvt,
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
            radio_playlist_id: endpoint_watch_playlist_id(ep).map(str::to_string),
            unavailable: false,
        };
        return if meta.entity_label.as_deref() == Some("video") {
            Some(RawItem::Video(track))
        } else {
            Some(RawItem::Track(track))
        };
    }

    stats.degraded_rows += 1;
    None
}

/// Parses a `/music/get_search_suggestions` response into query completions and rich items.
pub fn parse_suggestions(json: &Value) -> RawSuggestionsPage {
    let mut page = RawSuggestionsPage::default();
    let Some(sections) = json.get("contents").and_then(Value::as_array) else {
        return page;
    };
    for sec in sections {
        let Some(sr) = sec.get("searchSuggestionsSectionRenderer") else {
            page.stats.skipped_renderers += 1;
            continue;
        };
        let Some(contents) = sr.get("contents").and_then(Value::as_array) else {
            continue;
        };
        for entry in contents {
            if let Some(sugg) = entry.get("searchSuggestionRenderer") {
                let query = sugg
                    .pointer("/navigationEndpoint/searchEndpoint/query")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or_else(|| runs_text(sugg.get("suggestion")));
                if let Some(q) = query {
                    if !page.queries.iter().any(|x| x.eq_ignore_ascii_case(&q)) {
                        page.queries.push(q);
                    }
                } else {
                    page.stats.degraded_rows += 1;
                }
            } else if let Some(rli) = entry.get("musicResponsiveListItemRenderer") {
                if let Some(item) =
                    parse_responsive_list_item(rli, RowKindHint::Auto, &mut page.stats)
                {
                    page.items.push(item);
                }
            } else {
                page.stats.skipped_renderers += 1;
            }
        }
    }
    page
}
