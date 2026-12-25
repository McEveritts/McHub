//! Album page parser (`MPREb_*`) and deterministic audio-track matchers

use super::common::{
    endpoint_watch_playlist_id, extract_thumbnails, has_explicit_badge, normalize_artist_for_match,
    normalize_title_for_match, parse_duration_ms, parse_responsive_list_item, parse_runs_meta,
    parse_track_count, parse_two_row_item, runs_text, runs_text_preserve_lines,
    split_plain_artists, RowKindHint,
};
use super::{RawAlbumPage, RawAlbumRef, RawItem, RawTrack};
use mchub_models::MusicAlbumKind;
use serde_json::Value;

/// Maximum duration difference tolerated when matching an album/search track to an ATV audio id.
pub const AUDIO_MATCH_DURATION_TOLERANCE_MS: u64 = 7_000;

/// Parses a YouTube Music album browse response (`MPREb_*`).
pub fn parse_album(album_id: &str, json: &Value) -> RawAlbumPage {
    let mut page = RawAlbumPage {
        id: album_id.to_string(),
        ..Default::default()
    };

    // 1. Parse header (`twoColumnBrowseResultsRenderer` responsive header or legacy `musicDetailHeaderRenderer`).
    let header = json
        .pointer("/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer")
        .or_else(|| json.pointer("/header/musicDetailHeaderRenderer"));

    if let Some(hdr) = header {
        page.title = runs_text(hdr.get("title")).unwrap_or_default();
        page.thumbnails = extract_thumbnails(hdr.get("thumbnail"));
        page.explicit = has_explicit_badge(hdr);

        let sub = parse_runs_meta(hdr.get("subtitle"));
        page.kind = sub.album_kind.unwrap_or(MusicAlbumKind::Album);
        page.year = sub.year;

        let strap = parse_runs_meta(hdr.get("straplineTextOne"));
        if !strap.artists.is_empty() {
            page.artists = strap.artists;
        } else if !sub.artists.is_empty() {
            page.artists = sub.artists;
        } else if let Some(plain) = strap
            .plain_segments
            .first()
            .or_else(|| sub.plain_segments.first())
        {
            page.artists = split_plain_artists(plain);
        }

        if let Some(sec_sub) = runs_text(hdr.get("secondSubtitle")) {
            page.track_count = parse_track_count(&sec_sub);
            for part in sec_sub.split('•').map(str::trim) {
                if page.duration_ms.is_none() {
                    page.duration_ms = parse_duration_ms(part);
                }
            }
        }

        page.description = runs_text_preserve_lines(
            hdr.pointer("/description/musicDescriptionShelfRenderer/description")
                .or_else(|| hdr.get("description")),
        );

        // Extract `OLAK5uy_...` audio playlist ID from header buttons.
        if let Some(buttons) = hdr.get("buttons").and_then(Value::as_array) {
            for btn in buttons {
                let ep = btn
                    .pointer("/musicPlayButtonRenderer/playNavigationEndpoint")
                    .or_else(|| btn.pointer("/buttonRenderer/navigationEndpoint"));
                if let Some(pid) = endpoint_watch_playlist_id(ep) {
                    page.audio_playlist_id = Some(pid.to_string());
                    break;
                }
                // Check menu button inside header buttons for OLAK playlist id.
                if let Some(items) = btn.pointer("/menuRenderer/items").and_then(Value::as_array) {
                    for it in items {
                        let mep = it.pointer("/menuNavigationItemRenderer/navigationEndpoint");
                        if let Some(pid) = endpoint_watch_playlist_id(mep) {
                            if pid.starts_with("OLAK") {
                                page.audio_playlist_id = Some(pid.to_string());
                                break;
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Parse track list & secondary carousels (`Other versions`, `More by ...` / `Releases for you`).
    let sections = json
        .pointer("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents")
        .or_else(|| json.pointer("/contents/singleColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents"))
        .and_then(Value::as_array);

    let album_ref = (!page.title.is_empty()).then(|| RawAlbumRef {
        id: Some(album_id.to_string()),
        name: page.title.clone(),
    });

    if let Some(sections) = sections {
        for sec in sections {
            if let Some(shelf) = sec.get("musicShelfRenderer") {
                if let Some(rows) = shelf.get("contents").and_then(Value::as_array) {
                    for (idx, row) in rows.iter().enumerate() {
                        let Some(rli) = row.get("musicResponsiveListItemRenderer") else {
                            page.stats.skipped_renderers += 1;
                            continue;
                        };
                        // Fallback audio_playlist_id from row's watchEndpoint if header didn't carry it.
                        if page.audio_playlist_id.is_none() {
                            if let Some(pid) = rli
                                .pointer("/overlay/musicItemThumbnailOverlayRenderer/content/musicPlayButtonRenderer/playNavigationEndpoint/watchEndpoint/playlistId")
                                .or_else(|| rli.pointer("/flexColumns/0/musicResponsiveListItemFlexColumnRenderer/text/runs/0/navigationEndpoint/watchEndpoint/playlistId"))
                                .and_then(Value::as_str)
                                .filter(|s| s.starts_with("OLAK"))
                            {
                                page.audio_playlist_id = Some(pid.to_string());
                            }
                        }

                        let Some(RawItem::Track(mut track)) =
                            parse_responsive_list_item(rli, RowKindHint::Track, &mut page.stats)
                        else {
                            continue;
                        };
                        if track.track_no.is_none() {
                            track.track_no = u16::try_from(idx + 1).ok();
                        }
                        if track.artists.is_empty() {
                            track.artists = page.artists.clone();
                        }
                        if track.album.is_none() {
                            track.album = album_ref.clone();
                        }
                        if track.year.is_none() {
                            track.year = page.year;
                        }
                        if track.thumbnails.is_empty() {
                            track.thumbnails = page.thumbnails.clone();
                        }
                        page.tracks.push(track);
                    }
                }
            } else if let Some(carousel) = sec.get("musicCarouselShelfRenderer") {
                let shelf_title = runs_text(
                    carousel.pointer("/header/musicCarouselShelfBasicHeaderRenderer/title"),
                )
                .unwrap_or_default();
                let lower = shelf_title.to_ascii_lowercase();
                let is_other_versions = lower.contains("other version");
                if let Some(items) = carousel.get("contents").and_then(Value::as_array) {
                    for item in items {
                        let Some(two) = item.get("musicTwoRowItemRenderer") else {
                            page.stats.skipped_renderers += 1;
                            continue;
                        };
                        if let Some(RawItem::Album(alb)) = parse_two_row_item(two, &mut page.stats)
                        {
                            if is_other_versions {
                                page.other_versions.push(alb);
                            } else {
                                page.more_by_artist.push(alb);
                            }
                        }
                    }
                }
            } else if sec.get("musicDescriptionShelfRenderer").is_some() {
                if page.description.is_none() {
                    page.description = runs_text_preserve_lines(
                        sec.pointer("/musicDescriptionShelfRenderer/description"),
                    );
                }
            } else {
                page.stats.skipped_renderers += 1;
            }
        }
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

/// Checks whether two durations are within [`AUDIO_MATCH_DURATION_TOLERANCE_MS`] (7 seconds).
/// Returns `true` when either duration is missing (caller should enforce title match in that case).
fn durations_within_tolerance(a: Option<u64>, b: Option<u64>) -> bool {
    match (a, b) {
        (Some(x), Some(y)) => x.abs_diff(y) <= AUDIO_MATCH_DURATION_TOLERANCE_MS,
        _ => true,
    }
}

/// Finds the audio version of one album row in the album's `OLAK5uy_` audio playlist.
///
/// The position is only a hint: songs that cannot be played are missing from the audio playlist,
/// and an album of several discs starts counting again on each. So the title decides:
/// 1. the same title, at `target_pos` if possible, else anywhere in the list;
/// 2. the song at `target_pos`, if one title is missing or contains the other one, and both
///    lengths are known.
///
/// Lengths that differ by more than 7 s refuse a song in both cases, and so does any kind but
/// `RawVideoType::Atv`.
pub fn match_album_audio_track<'a>(
    target_pos: Option<usize>,
    target_title: &str,
    target_duration_ms: Option<u64>,
    olak_tracks: &'a [RawTrack],
) -> Option<&'a RawTrack> {
    let title = normalize_title_for_match(target_title);
    let fits = |cand: &RawTrack| {
        cand.video_type.is_audio_track()
            && durations_within_tolerance(target_duration_ms, cand.duration_ms)
    };
    let at_position = target_pos
        .and_then(|pos| olak_tracks.get(pos))
        .filter(|cand| fits(cand));

    if !title.is_empty() {
        let same_title = |cand: &&RawTrack| normalize_title_for_match(&cand.title) == title;
        let found = at_position
            .filter(same_title)
            .or_else(|| olak_tracks.iter().filter(|c| fits(c)).find(same_title));
        if found.is_some() {
            return found;
        }
    }

    at_position.filter(|cand| {
        let other = normalize_title_for_match(&cand.title);
        target_duration_ms.is_some()
            && cand.duration_ms.is_some()
            && (title.contains(&other) || other.contains(&title))
    })
}

/// Pairs every track of an album page with its matched ATV audio `video_id` from the
/// album's `OLAK5uy_` playlist (1:1 aligned output vector).
pub fn match_album_audio_all(
    album_tracks: &[RawTrack],
    olak_tracks: &[RawTrack],
) -> Vec<Option<String>> {
    album_tracks
        .iter()
        .enumerate()
        .map(|(idx, track)| {
            if track.video_type.is_audio_track() {
                return Some(track.video_id.clone());
            }
            match_album_audio_track(Some(idx), &track.title, track.duration_ms, olak_tracks)
                .map(|m| m.video_id.clone())
        })
        .collect()
}

/// Matches a songs-filter search result by
/// normalized title + normalized primary artist + duration within 7 s (refused if durations differ).
/// Accepts `RawVideoType::Atv` candidates only.
pub fn match_search_audio_track<'a>(
    target_title: &str,
    primary_artist: &str,
    target_duration_ms: Option<u64>,
    candidates: &'a [RawTrack],
) -> Option<&'a RawTrack> {
    let norm_title = normalize_title_for_match(target_title);
    let norm_artist = normalize_artist_for_match(primary_artist);
    if norm_title.is_empty() || norm_artist.is_empty() {
        return None;
    }

    candidates.iter().find(|cand| {
        if !cand.video_type.is_audio_track() {
            return false;
        }
        if normalize_title_for_match(&cand.title) != norm_title {
            return false;
        }
        let artist_match = cand.artists.iter().any(|a| {
            let ca = normalize_artist_for_match(&a.name);
            ca == norm_artist || ca.contains(&norm_artist) || norm_artist.contains(&ca)
        });
        if !artist_match {
            return false;
        }
        // Require duration within 7 s when both durations are known.
        match (target_duration_ms, cand.duration_ms) {
            (Some(td), Some(cd)) => td.abs_diff(cd) <= AUDIO_MATCH_DURATION_TOLERANCE_MS,
            _ => true,
        }
    })
}
