//! Fixture & adversarial unit tests for every YouTube Music parser and audio-id matcher.

use super::*;
use mchub_models::MusicAlbumKind;
use serde_json::{json, Value};

fn load_fixture(name: &str) -> Value {
    let raw = match name {
        "home" => include_str!("fixtures/home.json"),
        "explore" => include_str!("fixtures/explore.json"),
        "new_releases" => include_str!("fixtures/new_releases.json"),
        "new_releases_albums" => include_str!("fixtures/new_releases_albums.json"),
        "charts" => include_str!("fixtures/charts.json"),
        "charts_jp" => include_str!("fixtures/charts_jp.json"),
        "charts_zz" => include_str!("fixtures/charts_zz.json"),
        "trending20_us" => include_str!("fixtures/trending20_us.json"),
        "trending20_jp" => include_str!("fixtures/trending20_jp.json"),
        "top100_videos_us" => include_str!("fixtures/top100_videos_us.json"),
        "top100_videos_jp" => include_str!("fixtures/top100_videos_jp.json"),
        "moods" => include_str!("fixtures/moods.json"),
        "mood_chill" => include_str!("fixtures/mood_chill.json"),
        "mood_african" => include_str!("fixtures/mood_african.json"),
        "artist" => include_str!("fixtures/artist.json"),
        "artist_section_top_songs" => include_str!("fixtures/artist_section_top_songs.json"),
        "artist_section_singles" => include_str!("fixtures/artist_section_singles.json"),
        "artist_section_videos" => include_str!("fixtures/artist_section_videos.json"),
        "artist_section_live" => include_str!("fixtures/artist_section_live.json"),
        "album" => include_str!("fixtures/album.json"),
        "olak" => include_str!("fixtures/olak.json"),
        "playlist" => include_str!("fixtures/playlist.json"),
        "search_all" => include_str!("fixtures/search_all.json"),
        "search_songs" => include_str!("fixtures/search_songs.json"),
        "search_albums" => include_str!("fixtures/search_albums.json"),
        "search_artists" => include_str!("fixtures/search_artists.json"),
        "search_featured" => include_str!("fixtures/search_featured.json"),
        "search_community" => include_str!("fixtures/search_community.json"),
        "suggestions" => include_str!("fixtures/suggestions.json"),
        "next_radio" => include_str!("fixtures/next_radio.json"),
        "next_album" => include_str!("fixtures/next_album.json"),
        "next_omv" => include_str!("fixtures/next_omv.json"),
        "related" => include_str!("fixtures/related.json"),
        "lyrics_web" => include_str!("fixtures/lyrics_web.json"),
        "lyrics_timed" => include_str!("fixtures/lyrics_timed.json"),
        "credits" => include_str!("fixtures/credits.json"),
        other => panic!("unknown fixture: {other}"),
    };
    serde_json::from_str(raw).expect("valid fixture json")
}

#[test]
fn parses_home_explore_new_releases_and_moods() {
    let home = parse_browse_page(&load_fixture("home"));
    assert_eq!(home.shelves.len(), 2);
    assert_eq!(home.shelves[0].title, "Pump it up");
    assert_eq!(home.shelves[1].title, "Throwbacks");
    assert!(!home.chips.is_empty(), "home mood chips parsed");
    assert!(home.next_cursor.is_some());
    assert!(
        home.stats.skipped_renderers >= 1,
        "musicTastebuilderShelfRenderer skipped and counted"
    );

    let explore = parse_browse_page(&load_fixture("explore"));
    assert!(explore
        .shelves
        .iter()
        .any(|s| s.title == "New albums & singles"));
    assert!(explore.shelves.iter().any(|s| s.title == "Moods & genres"));
    assert!(explore.shelves.iter().any(|s| s.title == "Trending"));
    assert!(explore
        .shelves
        .iter()
        .any(|s| s.title == "New music videos"));
    assert!(
        explore.stats.skipped_renderers >= 3,
        "Popular episodes podcast multi-row items skipped and counted"
    );

    let nr = parse_browse_page(&load_fixture("new_releases"));
    assert!(nr.shelves.iter().any(|s| s.title == "Albums & singles"));
    assert!(nr.shelves.iter().any(|s| s.title == "Music videos"));

    let nra = parse_browse_page(&load_fixture("new_releases_albums"));
    assert_eq!(nra.shelves.len(), 1);
    assert_eq!(nra.shelves[0].items.len(), 6);
    assert!(matches!(nra.shelves[0].items[0], RawItem::Album(_)));

    let moods = parse_moods(&load_fixture("moods"));
    assert_eq!(moods.shelves.len(), 2);
    assert_eq!(moods.shelves[0].title, "Moods & moments");
    assert_eq!(moods.shelves[1].title, "Genres");
    match &moods.shelves[0].items[0] {
        RawItem::Mood(m) => {
            assert_eq!(m.title, "Chill");
            assert_eq!(m.browse_id, "FEmusic_moods_and_genres_category");
            assert!(m.params.is_some());
            assert!(m.tint_hex.as_deref().unwrap_or("").starts_with('#'));
        }
        other => panic!("expected Mood, got {other:?}"),
    }
}

#[test]
fn parses_charts_with_all_countries_from_form_entities() {
    let charts = parse_charts(&load_fixture("charts"));
    assert_eq!(charts.selected_country.as_deref(), Some("US"));
    assert_eq!(
        charts.countries.len(),
        69,
        "all 69 unique countries decoded from frameworkUpdates form entities"
    );
    assert!(charts
        .countries
        .iter()
        .any(|c| c.code == "US" && c.name == "United States" && c.selected));
    assert!(charts
        .countries
        .iter()
        .any(|c| c.code == "ZZ" && c.name == "Global"));
    assert!(charts
        .countries
        .iter()
        .any(|c| c.code == "JP" && c.name == "Japan"));

    assert!(charts.shelves.iter().any(|s| s.title == "Video charts"));
    assert!(charts.shelves.iter().any(|s| s.title == "Genres"));
    let albums = charts
        .shelves
        .iter()
        .find(|s| s.title == "Top albums")
        .expect("Top albums shelf");
    assert!(matches!(albums.items[0], RawItem::Album(_)));
    let artists = charts
        .shelves
        .iter()
        .find(|s| s.title == "Top artists")
        .expect("Top artists shelf");
    assert!(matches!(artists.items[0], RawItem::Artist(_)));
    // Podcast shows skipped and counted.
    assert!(
        !charts
            .shelves
            .iter()
            .any(|s| s.title.to_ascii_lowercase().contains("podcast")),
        "podcast-only shelf dropped after skipping non-music items"
    );
    assert!(charts.stats.skipped_renderers >= 3);
}

#[test]
fn parses_artist_and_section_see_all_endpoints() {
    let artist = parse_artist("UCprAFmT0C6O4X0ToEXpeFTQ", &load_fixture("artist"));
    assert_eq!(artist.name, "Kendrick Lamar");
    assert_eq!(
        artist.listeners_text.as_deref(),
        Some("138M monthly audience")
    );
    assert!(artist
        .bio
        .as_deref()
        .unwrap_or("")
        .contains("Kendrick Lamar"));
    assert!(!artist.banner_thumbnails.is_empty());
    assert_eq!(artist.radio_video_id.as_deref(), Some("phLb_SoPBlA"));
    assert_eq!(
        artist.radio_playlist_id.as_deref(),
        Some("RDEMiH8aXmL0GBif6quidMdHew")
    );

    let top_songs = artist
        .shelves
        .iter()
        .find(|s| s.title == "Top songs")
        .expect("Top songs");
    assert!(top_songs.see_all.is_some());
    match &top_songs.items[0] {
        RawItem::Track(t) => {
            assert_eq!(t.video_id, "vdXsLt0o_9g");
            assert_eq!(t.video_type, RawVideoType::Atv);
            assert!(t.explicit);
            assert!(t.album.is_some());
        }
        other => panic!("expected Track, got {other:?}"),
    }

    let singles = artist
        .shelves
        .iter()
        .find(|s| s.title == "Singles & EPs")
        .expect("Singles & EPs");
    let see_all = singles.see_all.as_ref().expect("Singles see_all");
    assert_eq!(see_all.browse_id, "MPADUCprAFmT0C6O4X0ToEXpeFTQ");
    assert!(see_all.params.is_some());

    assert!(artist.shelves.iter().any(|s| s.title == "Albums"));
    assert!(artist.shelves.iter().any(|s| s.title == "Videos"));
    assert!(artist
        .shelves
        .iter()
        .any(|s| s.title == "Fans might also like"));
}

#[test]
fn parses_album_and_olak_and_proves_12_of_12_audio_match_and_duration_refusal() {
    let album = parse_album("MPREb_wCND3crJyDP", &load_fixture("album"));
    assert_eq!(album.title, "GNX");
    assert_eq!(album.kind, MusicAlbumKind::Album);
    assert_eq!(album.year, Some(2024));
    assert_eq!(album.artists.len(), 1);
    assert_eq!(album.artists[0].name, "Kendrick Lamar");
    assert_eq!(
        album.artists[0].id.as_deref(),
        Some("UCprAFmT0C6O4X0ToEXpeFTQ")
    );
    assert_eq!(
        album.audio_playlist_id.as_deref(),
        Some("OLAK5uy_lONzr2WDx7bOXJWJNC1YloDy76sCBUHyw")
    );
    assert_eq!(album.tracks.len(), 12);
    assert_eq!(album.other_versions.len(), 1);
    assert_eq!(album.more_by_artist.len(), 2);
    assert!(album.description.as_deref().unwrap_or("").contains("GNX"));
    assert!(album
        .tracks
        .iter()
        .all(|t| t.video_type == RawVideoType::Omv));
    assert!(album.tracks[0].explicit);
    assert!(!album.tracks[2].explicit); // luther is clean

    let olak = parse_playlist(
        "VLOLAK5uy_lONzr2WDx7bOXJWJNC1YloDy76sCBUHyw",
        &load_fixture("olak"),
    );
    assert_eq!(olak.id, "OLAK5uy_lONzr2WDx7bOXJWJNC1YloDy76sCBUHyw");
    assert_eq!(olak.tracks.len(), 12);
    assert!(olak
        .tracks
        .iter()
        .all(|t| t.video_type == RawVideoType::Atv));

    // Prove 12 of 12 match between album.json (OMV) and olak.json (ATV) — every ID differs!
    let matched = match_album_audio_all(&album.tracks, &olak.tracks);
    assert_eq!(matched.len(), 12);
    for (i, (alb_t, olak_t)) in album.tracks.iter().zip(olak.tracks.iter()).enumerate() {
        assert_eq!(
            matched[i].as_deref(),
            Some(olak_t.video_id.as_str()),
            "track #{} ({}) must resolve to OLAK ATV id",
            i + 1,
            alb_t.title
        );
        assert_ne!(
            alb_t.video_id, olak_t.video_id,
            "album page row is OMV while OLAK row is distinct ATV"
        );
    }

    // Prove normalized title fallback works when track positions shift (e.g., bonus intro added).
    let mut shifted_olak = olak.tracks.clone();
    shifted_olak.rotate_right(2);
    let luther = &album.tracks[2];
    let shifted_match =
        match_album_audio_track(Some(2), &luther.title, luther.duration_ms, &shifted_olak);
    assert_eq!(
        shifted_match.map(|t| t.video_id.as_str()),
        Some("zlYSOF5-QJY"),
        "normalized title fallback locates luther even when shifted"
    );

    // Prove it REFUSES a wrong match when durations differ by > 7 s (e.g. 5:12 music video vs 2:58 track).
    let mut bad_duration_olak = olak.tracks.clone();
    bad_duration_olak[2].duration_ms = Some(312_000); // 5:12 vs 2:58 (178_000 ms) -> 134 s diff!
    let refused = match_album_audio_track(
        Some(2),
        &luther.title,
        luther.duration_ms,
        &bad_duration_olak,
    );
    assert!(
        refused.is_none(),
        "must refuse match when duration differs by > 7 seconds (got {refused:?})"
    );

    // A song that cannot be played is missing from the audio playlist, so every later song moves up
    // one place. Songs of the same length must not be mistaken for each other.
    let even = |mut t: RawTrack| {
        t.duration_ms = Some(180_000);
        t
    };
    let rows: Vec<RawTrack> = album.tracks.iter().cloned().map(even).collect();
    let mut gap: Vec<RawTrack> = olak.tracks.iter().cloned().map(even).collect();
    let missing = gap.remove(1);
    let paired = match_album_audio_all(&rows, &gap);
    for (i, original) in olak.tracks.iter().enumerate() {
        let expected =
            (original.video_id != missing.video_id).then_some(original.video_id.as_str());
        assert_eq!(paired[i].as_deref(), expected, "row {i}");
    }

    // Boundary check: 7_000 ms difference is accepted; 7_001 ms is refused.
    bad_duration_olak[2].duration_ms = Some(178_000 + 7_000);
    assert!(
        match_album_audio_track(Some(2), &luther.title, Some(178_000), &bad_duration_olak,)
            .is_some()
    );
    bad_duration_olak[2].duration_ms = Some(178_000 + 7_001);
    assert!(
        match_album_audio_track(Some(2), &luther.title, Some(178_000), &bad_duration_olak,)
            .is_none()
    );
}

#[test]
fn search_audio_matcher_matches_and_refuses_duration_mismatch() {
    let songs = parse_search(&load_fixture("search_songs"), Some("songs"));
    assert_eq!(songs.songs.len(), 5);

    // Exact match on title + primary artist + duration within 7 s.
    let found = match_search_audio_track(
        "Not Like Us (Official Music Video)",
        "Kendrick Lamar",
        Some(274_000), // 4:34 vs 4:35 (1 s diff)
        &songs.songs,
    );
    assert_eq!(found.map(|t| t.video_id.as_str()), Some("phLb_SoPBlA"));

    // Refuses when duration differs by > 7 s.
    let wrong_dur = match_search_audio_track(
        "Not Like Us",
        "Kendrick Lamar",
        Some(320_000), // 45 s off
        &songs.songs,
    );
    assert!(wrong_dur.is_none());

    // Refuses when primary artist does not match.
    let wrong_artist = match_search_audio_track(
        "Not Like Us",
        "Totally Different Artist",
        Some(275_000),
        &songs.songs,
    );
    assert!(wrong_artist.is_none());
}

#[test]
fn parses_playlist_all_search_filters_and_suggestions() {
    let pl = parse_playlist(
        "VLRDCLAK5uy_llO_Q2poD5rxl31e6b5DClFPaM53sm8fI",
        &load_fixture("playlist"),
    );
    assert_eq!(pl.id, "RDCLAK5uy_llO_Q2poD5rxl31e6b5DClFPaM53sm8fI");
    assert_eq!(pl.title, "Presenting Kendrick Lamar");
    assert_eq!(pl.track_count, Some(40));
    assert_eq!(pl.tracks.len(), 6);
    // The saved page has a section-list continuation. It leads to "Related playlists", not to songs.
    assert_eq!(pl.next_cursor, None);

    let all = parse_search(&load_fixture("search_all"), None);
    match all.top.as_ref().expect("top result card") {
        RawItem::Album(alb) => {
            assert_eq!(alb.id, "MPREb_wCND3crJyDP");
            assert_eq!(alb.title, "GNX");
            assert_eq!(alb.year, Some(2024));
        }
        other => panic!("expected top Album, got {other:?}"),
    }
    assert!(!all.artists.is_empty());
    assert!(!all.songs.is_empty());
    assert!(!all.videos.is_empty());
    assert!(!all.filter_params.is_empty());

    let songs = parse_search(&load_fixture("search_songs"), Some("songs"));
    assert_eq!(songs.songs.len(), 5);
    assert!(songs.next_cursor.is_some());
    assert_eq!(songs.songs[0].video_id, "phLb_SoPBlA");
    assert_eq!(songs.songs[0].duration_ms, Some(275_000));
    assert_eq!(
        songs.songs[0].credits_browse_id.as_deref(),
        Some("MPTCphLb_SoPBlA")
    );

    let albums = parse_search(&load_fixture("search_albums"), Some("albums"));
    assert_eq!(albums.albums.len(), 4);
    assert_eq!(albums.albums[0].id, "MPREb_wCND3crJyDP");
    assert!(albums.next_cursor.is_some());

    let artists = parse_search(&load_fixture("search_artists"), Some("artists"));
    assert_eq!(artists.artists.len(), 3);
    assert_eq!(artists.artists[0].id, "UCprAFmT0C6O4X0ToEXpeFTQ");

    let featured = parse_search(&load_fixture("search_featured"), Some("playlists"));
    assert_eq!(featured.playlists.len(), 4);
    assert_eq!(
        featured.playlists[0].id,
        "RDCLAK5uy_llO_Q2poD5rxl31e6b5DClFPaM53sm8fI"
    );
    assert_eq!(featured.playlists[0].track_count, Some(40));

    let community = parse_search(&load_fixture("search_community"), Some("community"));
    assert_eq!(community.playlists.len(), 4);
    assert_eq!(
        community.playlists[0].id,
        "PLxCZc4rvJIh48tdZoaVtCUxPsaSJ0dxLn"
    );

    let sugg = parse_suggestions(&load_fixture("suggestions"));
    assert_eq!(sugg.queries.len(), 6);
    assert_eq!(sugg.queries[0], "kendrick lamar");
    assert_eq!(sugg.items.len(), 5);
    assert!(matches!(sugg.items[0], RawItem::Artist(_)));
    assert!(matches!(sugg.items[1], RawItem::Track(_)));
}

#[test]
fn parses_next_radio_album_omv_and_related() {
    let radio = parse_next(&load_fixture("next_radio"));
    assert_eq!(radio.tracks.len(), 6);
    assert_eq!(radio.tracks[0].video_id, "phLb_SoPBlA");
    assert_eq!(radio.tracks[0].video_type, RawVideoType::Atv);
    assert_eq!(radio.tracks[0].year, Some(2024));
    assert_eq!(
        radio.tracks[0].album.as_ref().and_then(|a| a.id.as_deref()),
        Some("MPREb_KTxpHsPdd8z")
    );
    assert_eq!(
        radio.tracks[0].credits_browse_id.as_deref(),
        Some("MPTCphLb_SoPBlA")
    );
    assert_eq!(
        radio.lyrics_browse_id.as_deref(),
        Some("MPLYt_KTxpHsPdd8z-1")
    );
    assert_eq!(
        radio.related_browse_id.as_deref(),
        Some("MPTRt_KTxpHsPdd8z-1")
    );
    assert!(radio.next_cursor.is_some());

    let next_alb = parse_next(&load_fixture("next_album"));
    assert_eq!(next_alb.tracks.len(), 4);
    assert_eq!(
        next_alb.lyrics_browse_id.as_deref(),
        Some("MPLYt_rIeG7PjgC4Q")
    );

    let next_omv = parse_next(&load_fixture("next_omv"));
    assert_eq!(next_omv.tracks.len(), 4);
    assert_eq!(next_omv.tracks[0].video_id, "sNY_2TEmzho");
    assert_eq!(next_omv.tracks[0].video_type, RawVideoType::Omv);
    assert_eq!(next_omv.tracks[0].duration_ms, Some(312_000)); // 5:12 music video
    assert_eq!(next_omv.tracks[0].artists.len(), 2);

    // Continuation response shape for radio.
    let cont_json = json!({
        "continuationContents": {
            "playlistPanelContinuation": {
                "contents": [{
                    "playlistPanelVideoRenderer": {
                        "videoId": "phLb_SoPBlA",
                        "title": { "runs": [{ "text": "Continuation Song" }] },
                        "lengthText": { "runs": [{ "text": "3:21" }] }
                    }
                }],
                "continuations": [{
                    "nextRadioContinuationData": { "continuation": "NEXT_RADIO_TOK" }
                }]
            }
        }
    });
    let cont = parse_next(&cont_json);
    assert_eq!(cont.tracks.len(), 1);
    assert_eq!(cont.tracks[0].title, "Continuation Song");
    assert_eq!(cont.next_cursor.as_deref(), Some("NEXT_RADIO_TOK"));

    let related = parse_browse_page(&load_fixture("related"));
    assert!(related
        .shelves
        .iter()
        .any(|s| s.title == "You might also like"));
    assert!(related
        .shelves
        .iter()
        .any(|s| s.title == "Recommended playlists"));
    assert!(related.shelves.iter().any(|s| s.title == "Similar artists"));
}

#[test]
fn parses_plain_lyrics_timed_lyrics_and_credits() {
    let plain = parse_lyrics_web(&load_fixture("lyrics_web"));
    assert!(!plain.synced);
    assert_eq!(plain.lines.len(), 8);
    assert_eq!(plain.lines[0].text, "Paper lanterns on the water");
    assert_eq!(plain.source.as_deref(), Some("Source: LyricFind"));

    let timed = parse_lyrics_timed(&load_fixture("lyrics_timed"));
    assert!(timed.synced);
    assert_eq!(timed.lines.len(), 12);
    assert_eq!(timed.lines[0].start_ms, Some(90));
    assert_eq!(timed.lines[0].end_ms, Some(2430));
    assert_eq!(timed.lines[0].text, "Paper lanterns on the water");
    assert_eq!(timed.source.as_deref(), Some("Source: LyricFind"));

    // Auto-dispatch prefers synced when present, plain otherwise.
    assert!(parse_lyrics(&load_fixture("lyrics_timed")).synced);
    assert!(!parse_lyrics(&load_fixture("lyrics_web")).synced);

    let credits = parse_credits(&load_fixture("credits"));
    assert_eq!(credits.sections.len(), 3);
    assert_eq!(credits.sections[0].role, "Performed by");
    assert_eq!(credits.sections[0].names, vec!["Kendrick Lamar"]);
    assert_eq!(credits.sections[1].role, "Written by");
    assert_eq!(credits.sections[1].names.len(), 5);
    assert_eq!(credits.sections[2].role, "Produced by");
    assert_eq!(credits.sections[2].names, vec!["Mustard"]);
    assert!(credits
        .label
        .as_deref()
        .unwrap_or("")
        .contains("Interscope Records"));
    let meta = credits.track_meta.expect("credits track metadata");
    assert_eq!(meta.video_id, "phLb_SoPBlA");
    assert_eq!(meta.title, "Not Like Us");
    assert_eq!(meta.year, Some(2024));
}

#[test]
fn parsers_never_panic_on_malformed_empty_or_unknown_renderers() {
    let inputs = [
        Value::Null,
        json!({}),
        json!([]),
        json!("garbage"),
        json!({
            "contents": {
                "singleColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "sectionListRenderer": {
                                    "contents": [
                                        { "totallyUnknownFutureRenderer": { "foo": 1 } },
                                        {
                                            "musicShelfRenderer": {
                                                "title": { "runs": [{ "text": "Mixed" }] },
                                                "contents": [
                                                    { "unknownRowRenderer": {} },
                                                    { "musicResponsiveListItemRenderer": { "flexColumns": [] } },
                                                    {
                                                        "musicResponsiveListItemRenderer": {
                                                            "playlistItemData": { "videoId": "phLb_SoPBlA" },
                                                            "flexColumns": [{
                                                                "musicResponsiveListItemFlexColumnRenderer": {
                                                                    "text": { "runs": [{ "text": "Surviving Song" }] }
                                                                }
                                                            }]
                                                        }
                                                    }
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        }),
    ];

    for val in &inputs {
        let _ = parse_browse_page(val);
        let _ = parse_charts(val);
        let _ = parse_moods(val);
        let _ = parse_artist("UCtest", val);
        let _ = parse_album("MPREb_test", val);
        let _ = parse_playlist("VLPLtest", val);
        let _ = parse_next(val);
        let _ = parse_search(val, None);
        let _ = parse_suggestions(val);
        let _ = parse_lyrics(val);
        let _ = parse_credits(val);
    }

    let mixed = parse_browse_page(&inputs[4]);
    assert_eq!(mixed.shelves.len(), 1);
    assert_eq!(mixed.shelves[0].items.len(), 1);
    assert_eq!(mixed.stats.skipped_renderers, 2);
    assert_eq!(mixed.stats.degraded_rows, 1);
}

#[test]
fn parses_mood_category_page_artist_section_and_next_counterparts() {
    // Mood category detail page (carousel of genre playlists + continuation).
    let mood_page = json!({
        "header": { "musicHeaderRenderer": { "title": { "runs": [{ "text": "Chill" }] } } },
        "contents": {
            "singleColumnBrowseResultsRenderer": {
                "tabs": [{
                    "tabRenderer": {
                        "content": {
                            "sectionListRenderer": {
                                "contents": [{
                                    "musicCarouselShelfRenderer": {
                                        "header": {
                                            "musicCarouselShelfBasicHeaderRenderer": {
                                                "title": { "runs": [{ "text": "Featured playlists" }] }
                                            }
                                        },
                                        "contents": [{
                                            "musicTwoRowItemRenderer": {
                                                "title": { "runs": [{ "text": "Chill Vibes" }] },
                                                "subtitle": { "runs": [{ "text": "Playlist • YouTube Music" }] },
                                                "navigationEndpoint": {
                                                    "browseEndpoint": {
                                                        "browseId": "VLRDCLAK5uy_chill001",
                                                        "browseEndpointContextSupportedConfigs": {
                                                            "browseEndpointContextMusicConfig": {
                                                                "pageType": "MUSIC_PAGE_TYPE_PLAYLIST"
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }]
                                    }
                                }],
                                "continuations": [{
                                    "nextContinuationData": { "continuation": "MOOD_CONT_1" }
                                }]
                            }
                        }
                    }
                }]
            }
        }
    });
    let parsed_mood = parse_browse_page(&mood_page);
    assert_eq!(parsed_mood.title.as_deref(), Some("Chill"));
    assert_eq!(parsed_mood.shelves.len(), 1);
    assert_eq!(parsed_mood.shelves[0].items.len(), 1);
    assert_eq!(parsed_mood.next_cursor.as_deref(), Some("MOOD_CONT_1"));

    // Artist section page (grid of albums from `MPAD...` discography browse).
    let artist_sec = json!({
        "header": { "musicHeaderRenderer": { "title": { "runs": [{ "text": "Singles & EPs" }] } } },
        "contents": {
            "singleColumnBrowseResultsRenderer": {
                "tabs": [{
                    "tabRenderer": {
                        "content": {
                            "sectionListRenderer": {
                                "contents": [{
                                    "gridRenderer": {
                                        "items": [{
                                            "musicTwoRowItemRenderer": {
                                                "title": { "runs": [{ "text": "Not Like Us" }] },
                                                "subtitle": { "runs": [{ "text": "Single • 2024" }] },
                                                "navigationEndpoint": {
                                                    "browseEndpoint": {
                                                        "browseId": "MPREb_KTxpHsPdd8z",
                                                        "browseEndpointContextSupportedConfigs": {
                                                            "browseEndpointContextMusicConfig": {
                                                                "pageType": "MUSIC_PAGE_TYPE_ALBUM"
                                                            }
                                                        }
                                                    }
                                                }
                                            }
                                        }]
                                    }
                                }]
                            }
                        }
                    }
                }]
            }
        }
    });
    let parsed_sec = parse_browse_page(&artist_sec);
    assert_eq!(parsed_sec.title.as_deref(), Some("Singles & EPs"));
    assert_eq!(parsed_sec.shelves.len(), 1);
    match &parsed_sec.shelves[0].items[0] {
        RawItem::Album(a) => {
            assert_eq!(a.id, "MPREb_KTxpHsPdd8z");
            assert_eq!(a.kind, MusicAlbumKind::Single);
            assert_eq!(a.year, Some(2024));
        }
        other => panic!("expected Single album, got {other:?}"),
    }

    // `playlistPanelVideoWrapperRenderer` counterpart extraction.
    let wrapper_next = json!({
        "contents": {
            "singleColumnMusicWatchNextResultsRenderer": {
                "tabbedRenderer": {
                    "watchNextTabbedResultsRenderer": {
                        "tabs": [{
                            "tabRenderer": {
                                "title": "Up next",
                                "content": {
                                    "musicQueueRenderer": {
                                        "content": {
                                            "playlistPanelRenderer": {
                                                "contents": [{
                                                    "playlistPanelVideoWrapperRenderer": {
                                                        "primaryRenderer": {
                                                            "playlistPanelVideoRenderer": {
                                                                "videoId": "sNY_2TEmzho",
                                                                "title": { "runs": [{ "text": "luther" }] },
                                                                "lengthText": { "runs": [{ "text": "2:58" }] },
                                                                "navigationEndpoint": {
                                                                    "watchEndpoint": {
                                                                        "videoId": "sNY_2TEmzho",
                                                                        "watchEndpointMusicSupportedConfigs": {
                                                                            "watchEndpointMusicConfig": {
                                                                                "musicVideoType": "MUSIC_VIDEO_TYPE_OMV"
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        },
                                                        "counterpart": [{
                                                            "counterpartRenderer": {
                                                                "playlistPanelVideoRenderer": {
                                                                    "videoId": "zlYSOF5-QJY",
                                                                    "title": { "runs": [{ "text": "luther" }] },
                                                                    "lengthText": { "runs": [{ "text": "2:58" }] },
                                                                    "navigationEndpoint": {
                                                                        "watchEndpoint": {
                                                                            "videoId": "zlYSOF5-QJY",
                                                                            "watchEndpointMusicSupportedConfigs": {
                                                                                "watchEndpointMusicConfig": {
                                                                                    "musicVideoType": "MUSIC_VIDEO_TYPE_ATV"
                                                                                }
                                                                            }
                                                                        }
                                                                    }
                                                                }
                                                            }
                                                        }]
                                                    }
                                                }]
                                            }
                                        }
                                    }
                                }
                            }
                        }]
                    }
                }
            }
        }
    });
    let parsed_next = parse_next(&wrapper_next);
    assert_eq!(parsed_next.tracks.len(), 1);
    assert_eq!(parsed_next.tracks[0].video_id, "sNY_2TEmzho");
    assert_eq!(parsed_next.counterparts.len(), 1);
    assert_eq!(parsed_next.counterparts[0].0, "sNY_2TEmzho");
    assert_eq!(parsed_next.counterparts[0].1.video_id, "zlYSOF5-QJY");
    assert_eq!(parsed_next.counterparts[0].1.video_type, RawVideoType::Atv);

    // Ensure every RawItem variant (especially Album which carries its own `kind`) round-trips JSON.
    let items = vec![
        RawItem::Album(RawAlbumSummary {
            id: "MPREb_test".to_string(),
            title: "GNX".to_string(),
            kind: MusicAlbumKind::Single,
            year: Some(2024),
            ..Default::default()
        }),
        RawItem::Artist(RawArtistSummary {
            id: "UCtest".to_string(),
            name: "Artist".to_string(),
            ..Default::default()
        }),
        RawItem::Playlist(RawPlaylistSummary {
            id: "PLtest".to_string(),
            title: "Playlist".to_string(),
            ..Default::default()
        }),
        RawItem::Track(RawTrack {
            video_id: "phLb_SoPBlA".to_string(),
            video_type: RawVideoType::Atv,
            title: "Song".to_string(),
            ..Default::default()
        }),
        RawItem::Video(RawTrack {
            video_id: "sNY_2TEmzho".to_string(),
            video_type: RawVideoType::Omv,
            title: "Video".to_string(),
            ..Default::default()
        }),
        RawItem::Mood(RawMoodCategory {
            title: "Chill".to_string(),
            browse_id: "FEmusic_moods_and_genres_category".to_string(),
            params: Some("abc".to_string()),
            tint_hex: Some("#112233".to_string()),
        }),
    ];
    let encoded = serde_json::to_string(&items).expect("serialize RawItem vec");
    let decoded: Vec<RawItem> = serde_json::from_str(&encoded).expect("deserialize RawItem vec");
    assert_eq!(decoded, items);
}

#[test]
fn parses_live_charts_countries_and_chart_song_playlists_without_hardcoded_ids() {
    // 1. US charts: 4 shelves, both Trending 20 (OLAK5uy_) and Top 100 Music Videos.
    let us = parse_charts(&load_fixture("charts"));
    assert_eq!(us.selected_country.as_deref(), Some("US"));
    assert_eq!(us.countries.len(), 69);
    let us_pls = find_chart_song_playlists(&us);
    let us_tr = us_pls.trending_20.expect("US Trending 20");
    assert!(us_tr.id.starts_with("OLAK5uy_"));
    assert!(us_tr.title.contains("Trending 20"));
    let us_top = us_pls.top_100_videos.expect("US Top 100 Music Videos");
    assert!(us_top.title.contains("Top 100 Music Videos"));
    assert!(!us_top.title.to_ascii_lowercase().contains("live"));

    // 2. Japan charts: fewer shelves (no Genres, no Top albums), both playlists present.
    let jp = parse_charts(&load_fixture("charts_jp"));
    assert_eq!(jp.selected_country.as_deref(), Some("JP"));
    assert_eq!(jp.countries.len(), 69);
    assert_eq!(jp.stats.degraded_rows, 0);
    assert!(!jp.shelves.iter().any(|s| s.title == "Genres"));
    assert!(!jp.shelves.iter().any(|s| s.title == "Top albums"));
    let jp_pls = find_chart_song_playlists(&jp);
    assert!(jp_pls
        .trending_20
        .as_ref()
        .is_some_and(|p| p.id.starts_with("OLAK5uy_") && p.title.contains("Japan")));
    assert!(jp_pls
        .top_100_videos
        .as_ref()
        .is_some_and(|p| p.title.contains("Top 100 Music Videos Japan")));

    // 3. Global (ZZ) charts: NO Trending 20, only Top 100 Music Videos Global.
    let zz = parse_charts(&load_fixture("charts_zz"));
    assert_eq!(zz.selected_country.as_deref(), Some("ZZ"));
    assert_eq!(zz.countries.len(), 69);
    assert_eq!(zz.stats.degraded_rows, 0);
    let zz_pls = find_chart_song_playlists(&zz);
    assert!(
        zz_pls.trending_20.is_none(),
        "Global charts have no Trending 20 playlist"
    );
    assert!(zz_pls
        .top_100_videos
        .as_ref()
        .is_some_and(|p| p.title.contains("Top 100 Music Videos Global")));

    // 4. Parse real trimmed chart playlist payloads (US + JP) with zero degraded rows.
    let tr_us = parse_playlist(&us_tr.id, &load_fixture("trending20_us"));
    assert_eq!(tr_us.stats.degraded_rows, 0);
    assert!(tr_us.description.contains("hottest songs"));
    assert!(tr_us
        .tracks
        .iter()
        .any(|t| t.video_type == RawVideoType::Omv));
    assert!(tr_us
        .tracks
        .iter()
        .any(|t| t.video_type == RawVideoType::Atv));
    assert_eq!(tr_us.tracks[0].track_no, Some(1));

    let tr_jp = parse_playlist(
        &jp_pls.trending_20.unwrap().id,
        &load_fixture("trending20_jp"),
    );
    assert_eq!(tr_jp.stats.degraded_rows, 0);
    assert!(tr_jp
        .tracks
        .iter()
        .any(|t| t.video_type == RawVideoType::Ugc));
    assert!(tr_jp.tracks.iter().any(|t| t.unavailable));
    assert!(tr_jp
        .tracks
        .iter()
        .any(|t| t.video_type == RawVideoType::Atv && t.explicit));

    let t100_us = parse_playlist(&us_top.id, &load_fixture("top100_videos_us"));
    assert_eq!(t100_us.stats.degraded_rows, 0);
    assert!(t100_us.description.contains("most popular music videos"));
    assert_eq!(t100_us.tracks[0].track_no, Some(1));
    assert!(t100_us
        .tracks
        .iter()
        .all(|t| t.video_type == RawVideoType::Omv));

    let t100_jp = parse_playlist(
        &jp_pls.top_100_videos.unwrap().id,
        &load_fixture("top100_videos_jp"),
    );
    assert_eq!(t100_jp.stats.degraded_rows, 0);
    assert!(t100_jp
        .tracks
        .iter()
        .any(|t| t.video_type == RawVideoType::Ugc));

    // 5. Thumbnail selection prefers square cover over larger 16:9 video still, falling back to 16:9.
    let mixed_thumbs = vec![
        RawThumbnail {
            url: "https://i.ytimg.com/vi/abc/hqdefault.jpg".to_string(),
            width: 400,
            height: 225,
        },
        RawThumbnail {
            url: "https://yt3.googleusercontent.com/square=w120-h120-l90-rj".to_string(),
            width: 120,
            height: 120,
        },
    ];
    assert_eq!(
        best_square_or_largest_thumbnail_url(&mixed_thumbs),
        Some("https://yt3.googleusercontent.com/square=w120-h120-l90-rj")
    );
    assert_eq!(
        best_square_or_largest_thumbnail_url(&mixed_thumbs[..1]),
        Some("https://i.ytimg.com/vi/abc/hqdefault.jpg")
    );
}

#[test]
fn parses_live_moods_and_artist_see_all_sections_preserving_video_vs_track_kind() {
    // 1. Live mood & genre pages parse with zero degraded rows.
    let chill = parse_browse_page(&load_fixture("mood_chill"));
    assert_eq!(chill.title.as_deref(), Some("Chill"));
    assert_eq!(chill.stats.degraded_rows, 0);
    assert_eq!(chill.shelves.len(), 2);
    assert!(chill.shelves[0]
        .items
        .iter()
        .all(|i| matches!(i, RawItem::Playlist(_))));

    let african = parse_browse_page(&load_fixture("mood_african"));
    assert_eq!(african.title.as_deref(), Some("African"));
    assert_eq!(african.stats.degraded_rows, 0);
    assert!(african
        .shelves
        .iter()
        .find(|s| s.title == "Songs")
        .unwrap()
        .items
        .iter()
        .all(|i| matches!(i, RawItem::Track(_))));
    assert!(african
        .shelves
        .iter()
        .find(|s| s.title == "Music videos")
        .unwrap()
        .items
        .iter()
        .all(|i| matches!(i, RawItem::Video(_))));
    assert!(african
        .shelves
        .iter()
        .find(|s| s.title == "Albums")
        .unwrap()
        .items
        .iter()
        .all(|i| matches!(i, RawItem::Album(_))));

    // 2. Artist page marks `see_all.videos` on video shelves only.
    let artist = parse_artist("UCprAFmT0C6O4X0ToEXpeFTQ", &load_fixture("artist"));
    let shelf_by_title = |name: &str| {
        artist
            .shelves
            .iter()
            .find(|s| s.title == name)
            .unwrap_or_else(|| panic!("missing artist shelf {name}"))
    };
    assert!(!shelf_by_title("Top songs").see_all.as_ref().unwrap().videos);
    assert!(
        !shelf_by_title("Singles & EPs")
            .see_all
            .as_ref()
            .unwrap()
            .videos
    );
    assert!(shelf_by_title("Videos").see_all.as_ref().unwrap().videos);
    assert!(
        shelf_by_title("Live performances")
            .see_all
            .as_ref()
            .unwrap()
            .videos
    );

    // 3. Real artist "See all" section payloads classify identically to the artist page.
    let sec_songs = parse_browse_page(&load_fixture("artist_section_top_songs"));
    assert_eq!(sec_songs.stats.degraded_rows, 0);
    assert!(!sec_songs.shelves[0].items.is_empty());
    assert!(sec_songs.shelves[0]
        .items
        .iter()
        .all(|i| matches!(i, RawItem::Track(_))));

    let sec_singles = parse_browse_page(&load_fixture("artist_section_singles"));
    assert_eq!(sec_singles.stats.degraded_rows, 0);
    assert!(!sec_singles.shelves[0].items.is_empty());
    assert!(sec_singles.shelves[0]
        .items
        .iter()
        .all(|i| matches!(i, RawItem::Album(_))));

    let sec_videos = parse_browse_page(&load_fixture("artist_section_videos"));
    assert_eq!(sec_videos.title.as_deref(), Some("Videos"));
    assert_eq!(sec_videos.stats.degraded_rows, 0);
    assert!(!sec_videos.shelves[0].items.is_empty());
    assert!(
        sec_videos.shelves[0]
            .items
            .iter()
            .all(|i| matches!(i, RawItem::Video(_))),
        "Videos see-all rows must be RawItem::Video"
    );

    let sec_live = parse_browse_page(&load_fixture("artist_section_live"));
    assert_eq!(sec_live.title.as_deref(), Some("Live performances"));
    assert_eq!(sec_live.stats.degraded_rows, 0);
    assert!(!sec_live.shelves[0].items.is_empty());
    assert!(
        sec_live.shelves[0]
            .items
            .iter()
            .all(|i| matches!(i, RawItem::Video(_))),
        "Live performances see-all rows (OMV/UGC/OfficialSourceMusic) must be RawItem::Video"
    );

    // 4. Localized video section title + headerless continuation stay Video when endpoint hint is passed.
    let mut localized = load_fixture("artist_section_videos");
    localized["header"]["musicHeaderRenderer"]["title"]["runs"][0]["text"] = json!("動画");
    let loc_parsed = parse_browse_page_with_hint(&localized, RowKindHint::Video);
    assert!(loc_parsed.shelves[0]
        .items
        .iter()
        .all(|i| matches!(i, RawItem::Video(_))));

    let video_cont = json!({
        "continuationContents": {
            "musicPlaylistShelfContinuation": {
                "contents": [{
                    "musicResponsiveListItemRenderer": {
                        "playlistItemData": { "videoId": "JQbjS0_ZfJ0" },
                        "flexColumns": [{
                            "musicResponsiveListItemFlexColumnRenderer": {
                                "text": { "runs": [{ "text": "Continued Video" }] }
                            }
                        }]
                    }
                }]
            }
        }
    });
    let cont_parsed = parse_browse_page_with_hint(&video_cont, RowKindHint::Video);
    assert!(matches!(cont_parsed.shelves[0].items[0], RawItem::Video(_)));
}

/// Shapes seen on 23 Dec 2026 on a public playlist with 248 songs (100 + 100 + 44 rows).
#[test]
fn long_playlists_page_through_append_actions() {
    let row = |n: u32| {
        json!({ "musicResponsiveListItemRenderer": {
            "playlistItemData": { "videoId": format!("longsong{n:03}") },
            "flexColumns": [{ "musicResponsiveListItemFlexColumnRenderer": {
                "text": { "runs": [{ "text": format!("Song {n}") }] }
            }}]
        }})
    };
    let more = |tok: &str| {
        json!({ "continuationItemRenderer": { "continuationEndpoint": {
            "continuationCommand": { "token": tok, "request": "CONTINUATION_REQUEST_TYPE_BROWSE" }
        }}})
    };
    let first = json!({ "contents": { "twoColumnBrowseResultsRenderer": { "secondaryContents": {
        "sectionListRenderer": {
            "contents": [{ "musicPlaylistShelfRenderer": {
                "playlistId": "PLlongplaylist",
                "contents": [row(1), row(2), more("PAGE_2")]
            }}],
            "continuations": [{ "nextContinuationData": { "continuation": "RELATED" } }]
        }
    }}}});
    let page = parse_playlist("VLPLlongplaylist", &first);
    assert_eq!(page.tracks.len(), 2);
    assert_eq!(page.next_cursor.as_deref(), Some("PAGE_2"));

    let append = |items: Vec<Value>| {
        json!({ "onResponseReceivedActions": [{
            "clickTrackingParams": "x",
            "appendContinuationItemsAction": {
                "continuationItems": items, "targetId": "PLlongplaylist"
            }
        }]})
    };
    let second = parse_playlist(
        "PLlongplaylist",
        &append(vec![row(3), row(4), more("PAGE_3")]),
    );
    let titles: Vec<&str> = second.tracks.iter().map(|t| t.title.as_str()).collect();
    assert_eq!(titles, ["Song 3", "Song 4"]);
    assert_eq!(second.next_cursor.as_deref(), Some("PAGE_3"));

    let last = parse_playlist("PLlongplaylist", &append(vec![row(5)]));
    assert_eq!(last.tracks.len(), 1);
    assert_eq!(last.next_cursor, None);

    // "Related playlists" holds no songs and offers no further page of them.
    let related = parse_playlist(
        "PLlongplaylist",
        &json!({ "continuationContents": { "sectionListContinuation": {
            "contents": [{ "musicCarouselShelfRenderer": { "contents": [] } }],
            "continuations": [{ "nextContinuationData": { "continuation": "RELATED_2" } }]
        }}}),
    );
    assert!(related.tracks.is_empty());
    assert_eq!(related.next_cursor, None);

    // "See all" of an artist's songs goes through the general page parser.
    let see_all = parse_browse_page(&first);
    assert_eq!(see_all.shelves[0].items.len(), 2);
    assert_eq!(see_all.next_cursor.as_deref(), Some("PAGE_2"));
    let see_all_2 = parse_browse_page(&append(vec![row(3), row(4), more("PAGE_3")]));
    assert_eq!(see_all_2.shelves[0].items.len(), 2);
    assert_eq!(see_all_2.next_cursor.as_deref(), Some("PAGE_3"));
}

/// Shape seen on 23 Dec 2026: the songs on an artist's card leave the artist out.
#[test]
fn songs_on_an_artist_card_get_that_artist() {
    let col = |text: &str| {
        json!({ "musicResponsiveListItemFlexColumnRenderer": {
            "text": { "runs": text.split_inclusive(" • ").flat_map(|part| {
                match part.strip_suffix(" • ") {
                    Some(head) => vec![json!({ "text": head }), json!({ "text": " • " })],
                    None => vec![json!({ "text": part })],
                }
            }).collect::<Vec<_>>() }
        }})
    };
    let page = parse_search(
        &json!({ "contents": { "tabbedSearchResultsRenderer": { "tabs": [{ "tabRenderer": {
            "content": { "sectionListRenderer": { "contents": [{ "musicCardShelfRenderer": {
                "title": { "runs": [{ "text": "The Paper Lanterns", "navigationEndpoint": {
                    "browseEndpoint": {
                        "browseId": "UCpaperlanterns000000000",
                        "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig": {
                                "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                            }
                        }
                    }
                }}]},
                "subtitle": { "runs": [
                    { "text": "Artist" }, { "text": " • " }, { "text": "1.2M monthly audience" }
                ]},
                "contents": [{ "musicResponsiveListItemRenderer": {
                    "playlistItemData": { "videoId": "paperlantr1" },
                    "flexColumns": [col("Harbor Lights"), col("Song • 3:35"), col("1.9M plays")]
                }}]
            }}]}}
        }}]}}}),
        None,
    );
    assert!(matches!(page.top, Some(RawItem::Artist(_))));
    let song = &page.songs[0];
    assert_eq!(song.title, "Harbor Lights");
    assert_eq!(song.duration_ms, Some(215_000));
    assert_eq!(song.artists.len(), 1);
    assert_eq!(song.artists[0].name, "The Paper Lanterns");
    assert_eq!(
        song.artists[0].id.as_deref(),
        Some("UCpaperlanterns000000000")
    );
}
