//! Parsers for YouTube Music `/browse` pages: Home, Explore, New Releases,
//! Moods & Genres list, Mood category page, Charts (including 69+ countries from
//! `frameworkUpdates` form entities), Artist page, Artist section pages, and Related tab.

use super::common::{
    append_continuation_items, continuation_from_items, endpoint_browse_id, endpoint_browse_params,
    endpoint_watch_playlist_id, endpoint_watch_video_id, extract_continuation, extract_thumbnails,
    parse_nav_button, parse_responsive_list_item, parse_section_endpoint, parse_two_row_item,
    runs_text, runs_text_preserve_lines, RowKindHint,
};
use super::{
    ParseStats, RawArtistPage, RawArtistRef, RawBrowsePage, RawChartCountry, RawChartsPage,
    RawItem, RawMoodCategory, RawMoodsPage, RawPlaylistSummary, RawSectionEndpoint, RawShelf,
    RawShelfStyleHint,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};

/// Chart playlists identified from a parsed `FEmusic_charts` response for building
/// song chart shelves (`Trending 20` and `Top 100`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChartSongPlaylists {
    pub trending_20: Option<RawPlaylistSummary>,
    pub top_100_videos: Option<RawPlaylistSummary>,
}

/// Identifies a country's `Trending 20` (`OLAK5uy_*`) and `Top 100 Music Videos`
/// chart playlists by structure and title — never by hardcoded playlist IDs.
pub fn find_chart_song_playlists(charts: &RawChartsPage) -> ChartSongPlaylists {
    // Prefer the main chart-playlist shelf (typically "Video charts"), excluding the US "Genres"
    // shelf which holds genre-specific Top 50 playlists.
    let chart_playlists: Vec<&RawPlaylistSummary> = charts
        .shelves
        .iter()
        .find(|s| {
            let lower = s.title.to_ascii_lowercase();
            !lower.contains("genre")
                && s.items
                    .iter()
                    .any(|item| matches!(item, RawItem::Playlist(_)))
        })
        .map(|s| {
            s.items
                .iter()
                .filter_map(|item| match item {
                    RawItem::Playlist(p) => Some(p),
                    _ => None,
                })
                .collect()
        })
        .unwrap_or_default();

    if chart_playlists.is_empty() {
        return ChartSongPlaylists::default();
    }

    let is_live = |title: &str| {
        let lower = title.to_ascii_lowercase();
        lower.contains("live performance")
            || lower
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w == "live")
    };

    // 1. Trending 20: structurally the OLAK5uy_* playlist on the chart shelf (prefer one whose
    //    title also says "trending"), with a title-only fallback if prefix ever changes.
    let trending_20 = chart_playlists
        .iter()
        .copied()
        .find(|p| {
            p.id.starts_with("OLAK5uy_")
                && p.title.to_ascii_lowercase().contains("trending")
                && !is_live(&p.title)
        })
        .or_else(|| {
            chart_playlists
                .iter()
                .copied()
                .find(|p| p.id.starts_with("OLAK5uy_") && !is_live(&p.title))
        })
        .or_else(|| {
            chart_playlists
                .iter()
                .copied()
                .find(|p| p.title.to_ascii_lowercase().contains("trending") && !is_live(&p.title))
        })
        .cloned();

    let trending_id = trending_20.as_ref().map(|p| p.id.as_str());

    // 2. Top 100 Music Videos: matches "Top 100 Music Videos <country>" (never "Top 100 Live
    //    Performances" and never "Daily Top Music Videos").
    let top_100_videos = chart_playlists
        .iter()
        .copied()
        .filter(|p| Some(p.id.as_str()) != trending_id && !is_live(&p.title))
        .find(|p| {
            let lower = p.title.to_ascii_lowercase();
            lower.contains("top 100") && (lower.contains("music video") || lower.contains("video"))
        })
        .or_else(|| {
            chart_playlists
                .iter()
                .copied()
                .filter(|p| Some(p.id.as_str()) != trending_id && !is_live(&p.title))
                .find(|p| p.title.to_ascii_lowercase().contains("top 100"))
        })
        .cloned();

    ChartSongPlaylists {
        trending_20,
        top_100_videos,
    }
}

fn is_video_section_title(title: &str) -> bool {
    let lower = title.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    if lower.contains("video") {
        return true;
    }
    let has_live_word = lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w == "live");
    has_live_word && !lower.contains("album") && !lower.contains("song")
}

fn row_hint_from_title(title: &str) -> RowKindHint {
    let lower = title.trim().to_ascii_lowercase();
    if is_video_section_title(&lower) {
        RowKindHint::Video
    } else if lower.contains("song") || lower.contains("trending") {
        RowKindHint::Track
    } else if lower.contains("artist") {
        RowKindHint::Artist
    } else if lower.contains("album") {
        RowKindHint::Album
    } else {
        RowKindHint::Auto
    }
}

/// Parses generic YouTube Music browse pages (`FEmusic_home`, `FEmusic_explore`,
/// `FEmusic_new_releases`, `FEmusic_new_releases_albums`, mood category pages,
/// artist section pages, `MPTRt_*` related tab, and browse continuations).
pub fn parse_browse_page(json: &Value) -> RawBrowsePage {
    parse_browse_page_with_hint(json, RowKindHint::Auto)
}

/// Parses a YouTube Music browse page with an explicit [`RowKindHint`] carried from the
/// originating shelf or endpoint (e.g. `RowKindHint::Video` when following an artist's
/// `Videos` / `Live performances` "See all" endpoint, including localized titles or continuations).
pub fn parse_browse_page_with_hint(json: &Value, caller_hint: RowKindHint) -> RawBrowsePage {
    let mut page = RawBrowsePage::default();

    // 1. Continuation payloads. "See all" of an artist's songs or videos is a playlist, and long
    //    playlists append plain rows.
    if let Some(items) = append_continuation_items(json) {
        let rows = json!({ "contents": items });
        if let Some(shelf) =
            parse_music_shelf_renderer(&rows, caller_hint, RowKindHint::Auto, &mut page.stats)
        {
            if !shelf.items.is_empty() {
                page.shelves.push(shelf);
            }
        }
        page.next_cursor = continuation_from_items(items);
        return page;
    }
    if let Some(sl_cont) = json.pointer("/continuationContents/sectionListContinuation") {
        parse_section_list_contents(
            sl_cont,
            caller_hint,
            RowKindHint::Auto,
            &mut page.shelves,
            &mut page.stats,
        );
        page.next_cursor = extract_continuation(sl_cont);
        return page;
    }
    if let Some(grid_cont) = json.pointer("/continuationContents/gridContinuation") {
        if let Some(shelf) =
            parse_grid_renderer(grid_cont, caller_hint, RowKindHint::Auto, &mut page.stats)
        {
            if !shelf.items.is_empty() {
                page.shelves.push(shelf);
            }
        }
        page.next_cursor = extract_continuation(grid_cont);
        return page;
    }
    if let Some(pl_cont) = json.pointer("/continuationContents/musicPlaylistShelfContinuation") {
        if let Some(shelf) =
            parse_music_shelf_renderer(pl_cont, caller_hint, RowKindHint::Auto, &mut page.stats)
        {
            if !shelf.items.is_empty() {
                page.shelves.push(shelf);
            }
        }
        page.next_cursor = extract_continuation(pl_cont);
        return page;
    }

    // 2. Page title header (if present).
    page.title = runs_text(json.pointer("/header/musicHeaderRenderer/title"))
        .or_else(|| runs_text(json.pointer("/header/musicVisualHeaderRenderer/title")));
    let title_hint = page
        .title
        .as_deref()
        .map(row_hint_from_title)
        .unwrap_or(RowKindHint::Auto);

    // 3. Locate `sectionListRenderer` across single-column, two-column, or bare (`related.json`).
    let sl = json
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer")
        .or_else(|| {
            json.pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer")
        })
        .or_else(|| json.pointer("/contents/sectionListRenderer"));

    let Some(sl) = sl else {
        return page;
    };

    // Extract top filter chips (`FEmusic_home` mood chips: Energize, Relax, Feel good, Workout...).
    if let Some(chips) = sl
        .pointer("/header/chipCloudRenderer/chips")
        .and_then(Value::as_array)
    {
        for chip in chips {
            let Some(cc) = chip.get("chipCloudChipRenderer") else {
                continue;
            };
            let ep = cc.get("navigationEndpoint");
            if let (Some(title), Some(browse_id)) =
                (runs_text(cc.get("text")), endpoint_browse_id(ep))
            {
                page.chips.push(RawMoodCategory {
                    title,
                    browse_id: browse_id.to_string(),
                    params: endpoint_browse_params(ep).map(str::to_string),
                    tint_hex: None,
                });
            }
        }
    }

    parse_section_list_contents(
        sl,
        caller_hint,
        title_hint,
        &mut page.shelves,
        &mut page.stats,
    );
    // On a two-column playlist the section list itself continues with "Related playlists"; more
    // songs are announced inside the playlist shelf.
    let playlist_shelf = json
        .pointer("/contents/twoColumnBrowseResultsRenderer")
        .and_then(|_| sl.get("contents"))
        .and_then(Value::as_array)
        .and_then(|sections| {
            sections
                .iter()
                .find_map(|sec| sec.get("musicPlaylistShelfRenderer"))
        });
    page.next_cursor = extract_continuation(playlist_shelf.unwrap_or(sl));
    page
}

/// Parses `FEmusic_charts` including the full country selector built from
/// `musicMultiSelectMenuItemRenderer` joined with `frameworkUpdates.entityBatchUpdate.mutations`
/// (`musicFormBooleanChoice`).
pub fn parse_charts(json: &Value) -> RawChartsPage {
    let mut page = RawChartsPage::default();

    // 1. Index `musicFormBooleanChoice` mutations by `entityKey`.
    let mut choices_by_key: HashMap<&str, (&str, bool)> = HashMap::new();
    if let Some(mutations) = json
        .pointer("/frameworkUpdates/entityBatchUpdate/mutations")
        .and_then(Value::as_array)
    {
        for m in mutations {
            let Some(choice) = m.pointer("/payload/musicFormBooleanChoice") else {
                continue;
            };
            let entity_key = m
                .get("entityKey")
                .or_else(|| choice.get("id"))
                .and_then(Value::as_str);
            let opaque = choice.get("opaqueToken").and_then(Value::as_str);
            let selected = choice
                .get("selected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if let (Some(k), Some(code)) = (entity_key, opaque) {
                choices_by_key.insert(k, (code, selected));
            }
        }
    }

    let sl = json.pointer(
        "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer",
    );

    // 2. Join country menu options with form entities, preserving order and deduplicating by code.
    let mut seen_codes: HashSet<String> = HashSet::new();
    if let Some(sections) = sl.and_then(|s| s.get("contents")).and_then(Value::as_array) {
        for sec in sections {
            if let Some(subheaders) = sec
                .pointer("/musicShelfRenderer/subheaders")
                .and_then(Value::as_array)
            {
                for sub in subheaders {
                    if let Some(items) = sub
                        .pointer("/musicSideAlignedItemRenderer/startItems")
                        .and_then(Value::as_array)
                    {
                        for item in items {
                            let Some(options) = item
                                .pointer("/musicSortFilterButtonRenderer/menu/musicMultiSelectMenuRenderer/options")
                                .and_then(Value::as_array)
                            else {
                                continue;
                            };
                            for opt in options {
                                let Some(mi) = opt.get("musicMultiSelectMenuItemRenderer") else {
                                    // Dividers (`musicMenuItemDividerRenderer`) are expected UI chrome.
                                    continue;
                                };
                                let Some(name) = runs_text(mi.get("title")) else {
                                    page.stats.degraded_rows += 1;
                                    continue;
                                };
                                let Some(fk) = mi.get("formItemEntityKey").and_then(Value::as_str)
                                else {
                                    page.stats.degraded_rows += 1;
                                    continue;
                                };
                                let Some(&(code, selected)) = choices_by_key.get(fk) else {
                                    page.stats.degraded_rows += 1;
                                    continue;
                                };
                                let code_str = code.trim().to_ascii_uppercase();
                                if code_str.is_empty() {
                                    continue;
                                }
                                if selected && page.selected_country.is_none() {
                                    page.selected_country = Some(code_str.clone());
                                }
                                if seen_codes.insert(code_str.clone()) {
                                    page.countries.push(RawChartCountry {
                                        code: code_str,
                                        name,
                                        selected,
                                    });
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    // Fallback: if mutations existed without menu titles, still capture selected country code.
    if page.selected_country.is_none() {
        page.selected_country = choices_by_key
            .values()
            .find(|(_, sel)| *sel)
            .map(|(code, _)| code.trim().to_ascii_uppercase());
    }

    // 3. Parse chart shelves (Video charts, Genres, Top albums, Top artists; podcasts skipped & counted).
    if let Some(sl) = sl {
        parse_section_list_contents(
            sl,
            RowKindHint::Auto,
            RowKindHint::Auto,
            &mut page.shelves,
            &mut page.stats,
        );
        // Drop empty shelves (e.g. the subheader-only country selector musicShelfRenderer or
        // podcast-only shelf whose items were all skipped).
        page.shelves.retain(|s| !s.items.is_empty());
    }

    page
}

/// Parses `FEmusic_moods_and_genres` into categorized mood/genre shelves (`Moods & moments`, `Genres`).
pub fn parse_moods(json: &Value) -> RawMoodsPage {
    let mut page = RawMoodsPage {
        title: runs_text(json.pointer("/header/musicHeaderRenderer/title"))
            .or_else(|| Some("Moods & genres".to_string())),
        ..Default::default()
    };

    let Some(sl) = json.pointer(
        "/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer",
    ) else {
        return page;
    };

    parse_section_list_contents(
        sl,
        RowKindHint::Auto,
        RowKindHint::Auto,
        &mut page.shelves,
        &mut page.stats,
    );
    page.shelves.retain(|s| !s.items.is_empty());
    page
}

/// Parses an Artist browse page (`UC...`).
pub fn parse_artist(artist_id: &str, json: &Value) -> RawArtistPage {
    let mut page = RawArtistPage {
        id: artist_id.to_string(),
        ..Default::default()
    };

    // 1. Header (`musicImmersiveHeaderRenderer` or `musicVisualHeaderRenderer`).
    let header = json
        .pointer("/header/musicImmersiveHeaderRenderer")
        .or_else(|| json.pointer("/header/musicVisualHeaderRenderer"));

    if let Some(hdr) = header {
        page.name = runs_text(hdr.get("title")).unwrap_or_default();
        page.listeners_text = runs_text(hdr.get("monthlyListenerCount")).or_else(|| {
            runs_text(
                hdr.pointer("/subscriptionButton/subscribeButtonRenderer/subscriberCountText"),
            )
        });
        page.bio = runs_text_preserve_lines(hdr.get("description"));

        let thumbs = extract_thumbnails(hdr.get("thumbnail"));
        page.banner_thumbnails = thumbs.clone();
        page.avatar_thumbnails = extract_thumbnails(hdr.get("foregroundThumbnail"));
        if page.avatar_thumbnails.is_empty() {
            page.avatar_thumbnails = thumbs;
        }

        let radio_ep = hdr
            .pointer("/startRadioButton/buttonRenderer/navigationEndpoint")
            .or_else(|| hdr.pointer("/playButton/buttonRenderer/navigationEndpoint"));
        page.radio_video_id = endpoint_watch_video_id(radio_ep).map(str::to_string);
        page.radio_playlist_id = endpoint_watch_playlist_id(radio_ep).map(str::to_string);
    }

    // 2. Shelves (`Top songs`, `Albums`, `Singles & EPs`, `Videos`, `Live performances`,
    //    `Featured on`, `Playlists by ...`, `Fans might also like`) + bio description shelf.
    let sl = json
        .pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer")
        .or_else(|| json.pointer("/contents/sectionListRenderer"));

    if let Some(sl) = sl {
        if let Some(sections) = sl.get("contents").and_then(Value::as_array) {
            for sec in sections {
                if let Some(desc) = sec.get("musicDescriptionShelfRenderer") {
                    if page.bio.is_none() {
                        page.bio = runs_text_preserve_lines(desc.get("description"));
                    }
                    continue;
                }
                parse_single_section(
                    sec,
                    RowKindHint::Auto,
                    RowKindHint::Auto,
                    &mut page.shelves,
                    &mut page.stats,
                );
            }
        }
    }

    page.shelves.retain(|s| !s.items.is_empty());
    // An artist's own albums come without a name, because the page already says whose they are.
    // Anywhere else they would read as compilations.
    if !page.name.is_empty() {
        for item in page.shelves.iter_mut().flat_map(|s| s.items.iter_mut()) {
            if let RawItem::Album(album) = item {
                if album.artists.is_empty() {
                    album.artists.push(RawArtistRef {
                        id: Some(page.id.clone()),
                        name: page.name.clone(),
                    });
                }
            }
        }
    }
    page
}

fn parse_section_list_contents(
    sl: &Value,
    caller_hint: RowKindHint,
    title_hint: RowKindHint,
    shelves: &mut Vec<RawShelf>,
    stats: &mut ParseStats,
) {
    let Some(sections) = sl.get("contents").and_then(Value::as_array) else {
        return;
    };
    for sec in sections {
        parse_single_section(sec, caller_hint, title_hint, shelves, stats);
    }
}

fn parse_single_section(
    sec: &Value,
    caller_hint: RowKindHint,
    title_hint: RowKindHint,
    shelves: &mut Vec<RawShelf>,
    stats: &mut ParseStats,
) {
    if let Some(carousel) = sec
        .get("musicCarouselShelfRenderer")
        .or_else(|| sec.get("musicImmersiveCarouselShelfRenderer"))
    {
        if let Some(shelf) = parse_carousel_renderer(carousel, caller_hint, title_hint, stats) {
            if !shelf.items.is_empty() {
                shelves.push(shelf);
            }
        }
    } else if let Some(ms) = sec
        .get("musicShelfRenderer")
        .or_else(|| sec.get("musicPlaylistShelfRenderer"))
    {
        if let Some(shelf) = parse_music_shelf_renderer(ms, caller_hint, title_hint, stats) {
            if !shelf.items.is_empty() {
                shelves.push(shelf);
            }
        }
    } else if let Some(grid) = sec.get("gridRenderer") {
        if let Some(shelf) = parse_grid_renderer(grid, caller_hint, title_hint, stats) {
            if !shelf.items.is_empty() {
                shelves.push(shelf);
            }
        }
    } else if sec.get("musicDescriptionShelfRenderer").is_some()
        || sec.get("musicTastebuilderShelfRenderer").is_some()
        || sec.get("itemSectionRenderer").is_some()
    {
        if let Some(isr) = sec.get("itemSectionRenderer") {
            if let Some(contents) = isr.get("contents").and_then(Value::as_array) {
                for sub in contents {
                    parse_single_section(sub, caller_hint, title_hint, shelves, stats);
                }
                return;
            }
        }
        stats.skipped_renderers += 1;
    } else {
        stats.skipped_renderers += 1;
    }
}

fn extract_carousel_header(
    carousel: &Value,
) -> (String, Option<String>, Option<RawSectionEndpoint>) {
    let hdr = carousel.pointer("/header/musicCarouselShelfBasicHeaderRenderer");
    let title = runs_text(hdr.and_then(|h| h.get("title")))
        .or_else(|| runs_text(carousel.get("title")))
        .unwrap_or_default();
    let subtitle = runs_text(hdr.and_then(|h| h.get("strapline")));
    let see_all = parse_section_endpoint(
        hdr.and_then(|h| h.pointer("/moreContentButton/buttonRenderer/navigationEndpoint")),
    )
    .or_else(|| {
        parse_section_endpoint(hdr.and_then(|h| h.pointer("/title/runs/0/navigationEndpoint")))
    });
    (title, subtitle, see_all)
}

fn infer_shelf_style(
    title: &str,
    items: &[RawItem],
    is_grid: bool,
    is_list_shelf: bool,
) -> RawShelfStyleHint {
    if items.is_empty() {
        return RawShelfStyleHint::Cards;
    }
    if items.iter().all(|i| matches!(i, RawItem::Mood(_))) {
        return RawShelfStyleHint::Chips;
    }
    if items.iter().all(|i| matches!(i, RawItem::Artist(_))) {
        return RawShelfStyleHint::Circles;
    }
    if items.iter().all(|i| matches!(i, RawItem::Track(_)))
        || (is_list_shelf
            && items
                .iter()
                .all(|i| matches!(i, RawItem::Track(_) | RawItem::Video(_))))
    {
        return RawShelfStyleHint::SongRows;
    }
    let lower = title.to_ascii_lowercase();
    if is_grid || lower.contains("all albums") {
        return RawShelfStyleHint::SquareGrid;
    }
    RawShelfStyleHint::Cards
}

fn resolve_shelf_row_hint(
    shelf_title: &str,
    caller_hint: RowKindHint,
    title_hint: RowKindHint,
) -> RowKindHint {
    let shelf_hint = row_hint_from_title(shelf_title);
    if shelf_hint != RowKindHint::Auto {
        shelf_hint
    } else if caller_hint != RowKindHint::Auto {
        caller_hint
    } else if shelf_title.trim().is_empty() {
        title_hint
    } else {
        RowKindHint::Auto
    }
}

fn parse_carousel_renderer(
    carousel: &Value,
    caller_hint: RowKindHint,
    title_hint: RowKindHint,
    stats: &mut ParseStats,
) -> Option<RawShelf> {
    let (title, subtitle, mut see_all) = extract_carousel_header(carousel);
    let row_hint = resolve_shelf_row_hint(&title, caller_hint, title_hint);

    let mut items = Vec::new();
    if let Some(contents) = carousel.get("contents").and_then(Value::as_array) {
        for entry in contents {
            if let Some(two) = entry.get("musicTwoRowItemRenderer") {
                if let Some(item) = parse_two_row_item(two, stats) {
                    items.push(item);
                }
            } else if let Some(rli) = entry.get("musicResponsiveListItemRenderer") {
                if let Some(item) = parse_responsive_list_item(rli, row_hint, stats) {
                    items.push(item);
                }
            } else if let Some(nb) = entry.get("musicNavigationButtonRenderer") {
                if let Some(mood) = parse_nav_button(nb) {
                    items.push(RawItem::Mood(mood));
                } else {
                    stats.degraded_rows += 1;
                }
            } else {
                // e.g. `musicMultiRowListItemRenderer` (podcast episodes) or unknown future renderers.
                stats.skipped_renderers += 1;
            }
        }
    }

    if let Some(ref mut ep) = see_all {
        if !items.is_empty() && items.iter().all(|i| matches!(i, RawItem::Video(_))) {
            ep.videos = true;
        }
    }

    let style_hint = infer_shelf_style(&title, &items, false, false);
    Some(RawShelf {
        title,
        subtitle,
        style_hint,
        items,
        see_all,
    })
}

fn parse_music_shelf_renderer(
    ms: &Value,
    caller_hint: RowKindHint,
    title_hint: RowKindHint,
    stats: &mut ParseStats,
) -> Option<RawShelf> {
    let title = runs_text(ms.get("title")).unwrap_or_default();
    let subtitle = runs_text(ms.get("subtitle"));
    let mut see_all = parse_section_endpoint(ms.get("bottomEndpoint"));
    let row_hint = resolve_shelf_row_hint(&title, caller_hint, title_hint);

    let mut items = Vec::new();
    if let Some(contents) = ms.get("contents").and_then(Value::as_array) {
        for entry in contents {
            if let Some(rli) = entry.get("musicResponsiveListItemRenderer") {
                if let Some(item) = parse_responsive_list_item(rli, row_hint, stats) {
                    items.push(item);
                }
            } else if let Some(two) = entry.get("musicTwoRowItemRenderer") {
                if let Some(item) = parse_two_row_item(two, stats) {
                    items.push(item);
                }
            } else if entry.get("continuationItemRenderer").is_some() {
                // Handled by caller.
            } else {
                stats.skipped_renderers += 1;
            }
        }
    }

    if let Some(ref mut ep) = see_all {
        if !items.is_empty() && items.iter().all(|i| matches!(i, RawItem::Video(_))) {
            ep.videos = true;
        }
    }

    let style_hint = infer_shelf_style(&title, &items, false, true);
    Some(RawShelf {
        title,
        subtitle,
        style_hint,
        items,
        see_all,
    })
}

fn parse_grid_renderer(
    grid: &Value,
    caller_hint: RowKindHint,
    title_hint: RowKindHint,
    stats: &mut ParseStats,
) -> Option<RawShelf> {
    let title = runs_text(grid.pointer("/header/gridHeaderRenderer/title"))
        .or_else(|| runs_text(grid.get("title")))
        .unwrap_or_default();
    let row_hint = resolve_shelf_row_hint(&title, caller_hint, title_hint);
    let mut items = Vec::new();
    if let Some(entries) = grid.get("items").and_then(Value::as_array) {
        for entry in entries {
            if let Some(two) = entry.get("musicTwoRowItemRenderer") {
                if let Some(item) = parse_two_row_item(two, stats) {
                    items.push(item);
                }
            } else if let Some(nb) = entry.get("musicNavigationButtonRenderer") {
                if let Some(mood) = parse_nav_button(nb) {
                    items.push(RawItem::Mood(mood));
                } else {
                    stats.degraded_rows += 1;
                }
            } else if let Some(rli) = entry.get("musicResponsiveListItemRenderer") {
                if let Some(item) = parse_responsive_list_item(rli, row_hint, stats) {
                    items.push(item);
                }
            } else if entry.get("continuationItemRenderer").is_some() {
                // Handled by caller.
            } else {
                stats.skipped_renderers += 1;
            }
        }
    }
    let style_hint = infer_shelf_style(&title, &items, true, false);
    Some(RawShelf {
        title,
        subtitle: None,
        style_hint,
        items,
        see_all: None,
    })
}
