//! Comprehensive integration and unit tests for the McHub Music Library, Playlists,
//! Smart Playlists, Folders, Pins, Prefs, and Importer server subsystem.

use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::http::{header, HeaderValue};
use chrono::{Duration as ChronoDuration, SecondsFormat, Utc};
use futures::StreamExt;
use mchub_models::{
    music_sort_key, LoginRequest, MusicAlbumKind, MusicAlbumPage, MusicAlbumSummary,
    MusicArtistPage, MusicArtistSummary, MusicComposerSummary, MusicCreateFolderRequest,
    MusicCreatePlaylistRequest, MusicEntityFavoriteRequest, MusicGenreSummary, MusicItem,
    MusicLibraryExportPayload, MusicLibraryPage, MusicLibrarySearchResponse, MusicPin,
    MusicPinInput, MusicPinKind, MusicPinsUpdateRequest, MusicPlaylistAddItemsRequest,
    MusicPlaylistFolder, MusicPlaylistImportJob, MusicPlaylistImportRequest,
    MusicPlaylistImportStatus, MusicPlaylistKind, MusicPlaylistPage, MusicPlaylistReorderRequest,
    MusicPlaylistSource, MusicPlaylistSummary, MusicPrefs, MusicPrefsEnvelope, MusicShelfPage,
    MusicSmartField, MusicSmartOp, MusicSmartRule, MusicSmartRules, MusicSort, MusicTrack,
    MusicTrackFavoriteRequest, MusicTrackHiddenRequest, MusicTrackRatingRequest,
    MusicTrackReplaceRequest, MusicUpdateFolderRequest, MusicUpdatePlaylistRequest,
    SessionResponse, SortDir, WsServerEvent,
};
use mchub_server::music::importer::parse_youtube_playlist_id;
use mchub_server::music::playlists::{require_playlist_role, PlaylistRole};
use mchub_server::music::smart::{compile_smart_where, evaluate_smart_playlist};
use mchub_server::music::store::{TrackMintInput, TrackSourceInput, TrackSourceKind};
use mchub_server::{build_router, config::Config, state::AppState};
use reqwest::StatusCode;
use rusqlite::params;
use serde_json::json;
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Message as WsMsg};

struct TestServer {
    addr: SocketAddr,
    origin: String,
    state: std::sync::Arc<AppState>,
    _temp: tempfile::TempDir,
}

impl TestServer {
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.origin)
    }

    fn sqlite(&self) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(self._temp.path().join("data/mchub.sqlite"))
            .expect("open test sqlite");
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
            .expect("set pragmas");
        conn
    }
}

async fn spawn_server(demo_mode: bool) -> TestServer {
    let temp = tempfile::tempdir().expect("create tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&data_dir).expect("create data_dir");
    std::fs::create_dir_all(&dist_dir).expect("create dist_dir");
    std::fs::write(dist_dir.join("index.html"), "<!doctype html><html></html>")
        .expect("write dummy index.html");

    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind test listener");
    let addr = listener.local_addr().expect("listener addr");
    let origin = format!("http://{addr}");

    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_origin = Some(origin.clone());
    config.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = demo_mode;
    config.music.enabled = true;

    let state = AppState::new(config).expect("init AppState");
    let router = build_router(std::sync::Arc::clone(&state));
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .expect("serve mchub test instance");
    });

    TestServer {
        addr,
        origin,
        state,
        _temp: temp,
    }
}

fn http() -> reqwest::Client {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("build reqwest client")
}

fn extract_session_cookie(headers: &reqwest::header::HeaderMap) -> Option<String> {
    headers
        .get_all(reqwest::header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|s| s.split(';').next())
        .map(str::trim)
        .find(|first| first.starts_with("mchub_session="))
        .map(str::to_string)
}

async fn login(srv: &TestServer, username: &str, password: &str) -> (String, SessionResponse) {
    let client = http();
    let resp = client
        .post(srv.url("/api/hub/auth/login"))
        .header("Origin", &srv.origin)
        .json(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        })
        .send()
        .await
        .expect("login request");
    assert_eq!(resp.status(), StatusCode::OK);
    let cookie = extract_session_cookie(resp.headers()).expect("session cookie");
    let session: SessionResponse = resp.json().await.expect("session json");
    (cookie, session)
}

async fn connect_ws(
    srv: &TestServer,
    cookie: &str,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let ws_url = format!("ws://{}/api/hub/ws", srv.addr);
    let mut ws_req = ws_url.into_client_request().unwrap();
    ws_req
        .headers_mut()
        .insert(header::COOKIE, HeaderValue::from_str(cookie).unwrap());
    ws_req
        .headers_mut()
        .insert(header::ORIGIN, HeaderValue::from_str(&srv.origin).unwrap());
    let (stream, _) = tokio_tungstenite::connect_async(ws_req)
        .await
        .expect("connect ws");
    stream
}

async fn drain_ws_events(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    wait_ms: u64,
) -> Vec<WsServerEvent> {
    let mut out = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(wait_ms);
    while tokio::time::Instant::now() < deadline {
        let rem = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Some(Ok(msg))) = tokio::time::timeout(rem, ws.next()).await else {
            break;
        };
        if let WsMsg::Text(txt) = msg {
            if let Ok(ev) = serde_json::from_str::<WsServerEvent>(&txt) {
                out.push(ev);
            }
        }
    }
    out
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

// =============================================================================================
// 1. Apple Music sorting, buckets, compilations, partial albums, fav pref, hidden, Get Info
// =============================================================================================

#[tokio::test]
async fn library_views_apple_music_rules_sorts_overrides_and_partial_albums() {
    let srv = spawn_server(true).await;
    let client = http();
    let (alex_cookie, alex) = login(&srv, "alex", "demo").await;
    let (sam_cookie, _sam) = login(&srv, "sam", "demo").await;

    // 1. Artists view excludes "Various Artists" & compilation-only artists, sorts articles/diacritics/# last.
    let artists_page: MusicLibraryPage<MusicArtistSummary> = client
        .get(srv.url("/api/hub/music/library/artists?sort=title&dir=asc"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!artists_page.items.is_empty());
    assert!(
        !artists_page
            .items
            .iter()
            .any(|a| a.id == "art_various" || a.name.eq_ignore_ascii_case("various artists")),
        "Various Artists must stay out of Artists"
    );
    // Verify Apple Music ordering: Élan Noir (E) < The Midnight Signal (M) < A Quiet Harbor (Q) < 404 Orchestra (#).
    let pos = |name: &str| {
        artists_page
            .items
            .iter()
            .position(|a| a.name == name)
            .unwrap_or_else(|| panic!("expected artist '{name}' in library"))
    };
    assert!(pos("Élan Noir") < pos("The Midnight Signal"));
    assert!(pos("The Midnight Signal") < pos("A Quiet Harbor"));
    assert!(pos("A Quiet Harbor") < pos("404 Orchestra"));
    // Last bucket must be `#`!
    assert_eq!(
        artists_page.buckets.last().map(|(b, _)| b.as_str()),
        Some("#")
    );
    let bucket_sum: u64 = artists_page
        .buckets
        .iter()
        .map(|(_, c)| u64::from(*c))
        .sum();
    assert_eq!(bucket_sum, artists_page.total);

    // 2. Compilations view returns only compilations.
    let comps: MusicLibraryPage<MusicAlbumSummary> = client
        .get(srv.url("/api/hub/music/library/compilations"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!comps.items.is_empty());
    assert!(comps
        .items
        .iter()
        .all(|a| a.kind == MusicAlbumKind::Compilation));

    // Add a fresh compilation-only artist + album and verify the artist stays out of Artists.
    {
        let conn = srv.sqlite();
        let now = now_iso();
        conn.execute(
            "INSERT INTO music_artists (id, name, sort_name, updated_at) VALUES ('art_comp_only', 'Comp Only Artist', 'comp only artist', ?1)",
            params![&now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_albums (id, title, sort_title, kind, is_compilation, primary_artist, sort_artist, track_count, updated_at)
             VALUES ('alb_comp_test', 'Pure Compilation', 'pure compilation', 'compilation', 1, 'Various Artists', 'various artists', 1, ?1)",
            params![&now],
        )
        .unwrap();
        let mut conn2 = srv.sqlite();
        let tx = conn2.transaction().unwrap();
        mchub_server::music::store::resolve_or_mint_track(
            &tx,
            &TrackMintInput {
                preferred_id: Some("trk_comp_only_01".to_string()),
                title: "Comp Song".to_string(),
                artists: vec![mchub_models::MusicArtistRef {
                    id: Some("art_comp_only".to_string()),
                    name: "Comp Only Artist".to_string(),
                }],
                album: Some(mchub_models::MusicAlbumRef {
                    id: Some("alb_comp_test".to_string()),
                    name: "Pure Compilation".to_string(),
                }),
                album_kind: Some(MusicAlbumKind::Compilation),
                is_compilation: true,
                sources: vec![TrackSourceInput {
                    video_id: "CompVid0001".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(180_000),
                    is_primary: true,
                }],
                ..Default::default()
            },
        )
        .unwrap();
        tx.commit().unwrap();
    }
    let add_comp_resp = client
        .put(srv.url("/api/hub/music/library/albums/alb_comp_test"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(add_comp_resp.status(), StatusCode::OK);
    let artists_after_comp: MusicLibraryPage<MusicArtistSummary> = client
        .get(srv.url("/api/hub/music/library/artists"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !artists_after_comp
            .items
            .iter()
            .any(|a| a.id == "art_comp_only"),
        "compilation-only artist must not enter Library -> Artists"
    );

    // 3. Adding a full album adds all its tracks; removing one track leaves a partial album.
    // alb_03 starts partial (4 of 10). Adding alb_03 completes it (10 of 10).
    let added_alb: MusicAlbumPage = client
        .put(srv.url("/api/hub/music/library/albums/alb_03"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(added_alb.tracks.len(), 10);
    assert!(!added_alb.complete_available);
    assert_eq!(added_alb.album.library_track_count, Some(10));

    // Remove ONE track -> leaves partial album (9 of 10, complete_available = true).
    let drop_ref = added_alb.tracks[0].track_ref.clone();
    let del_one = client
        .delete(srv.url(&format!("/api/hub/music/library/tracks/{drop_ref}")))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del_one.status(), StatusCode::OK);

    let partial_alb: MusicAlbumPage = client
        .get(srv.url("/api/hub/music/library/albums/alb_03"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(partial_alb.tracks.len(), 9);
    assert!(partial_alb.complete_available);
    assert_eq!(partial_alb.album.library_track_count, Some(9));

    // Multi-disc album alb_01 sorts disc 1 tracks before disc 2 tracks.
    let multi_disc: MusicAlbumPage = client
        .get(srv.url("/api/hub/music/library/albums/alb_01"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(multi_disc.tracks.len(), 12);
    for w in multi_disc.tracks.windows(2) {
        let a = (w[0].disc_no.unwrap_or(1), w[0].track_no.unwrap_or(u16::MAX));
        let b = (w[1].disc_no.unwrap_or(1), w[1].track_no.unwrap_or(u16::MAX));
        assert!(a <= b, "album tracks must be ordered by disc then track");
    }

    // 4. Every sort in both directions on /library/songs.
    for sort in [
        "title",
        "artist",
        "album",
        "year",
        "recently_added",
        "recently_played",
        "plays",
        "rating",
        "duration",
    ] {
        for dir in ["asc", "desc"] {
            let resp = client
                .get(srv.url(&format!(
                    "/api/hub/music/library/songs?sort={sort}&dir={dir}&limit=50"
                )))
                .header("Cookie", &alex_cookie)
                .send()
                .await
                .unwrap();
            assert_eq!(resp.status(), StatusCode::OK, "sort={sort} dir={dir}");
            let page: MusicLibraryPage<MusicTrack> = resp.json().await.unwrap();
            assert!(!page.items.is_empty(), "sort={sort} dir={dir}");
        }
    }

    // 5. Favouriting adds to library when add_favorites_to_library = true, does NOT when false.
    // Pick a track NOT in Alex's library (alb_13 first track).
    let unowned_ref: String = {
        let conn = srv.sqlite();
        conn.query_row(
            "SELECT id FROM music_tracks t
             WHERE NOT EXISTS(SELECT 1 FROM music_library_tracks lt WHERE lt.user_id = ?1 AND lt.track_id = t.id)
             ORDER BY id ASC LIMIT 1",
            params![&alex.user.id],
            |r| r.get(0),
        )
        .unwrap()
    };
    let unowned_ref_2: String = {
        let conn = srv.sqlite();
        conn.query_row(
            "SELECT id FROM music_tracks t
             WHERE id <> ?2
               AND NOT EXISTS(SELECT 1 FROM music_library_tracks lt WHERE lt.user_id = ?1 AND lt.track_id = t.id)
             ORDER BY id ASC LIMIT 1",
            params![&alex.user.id, &unowned_ref],
            |r| r.get(0),
        )
        .unwrap()
    };

    // Default add_favorites_to_library = true -> favoriting adds to library!
    let fav_added: MusicTrack = client
        .put(srv.url(&format!("/api/hub/music/tracks/{unowned_ref}/favorite")))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicTrackFavoriteRequest { favorite: true })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(fav_added.state.favorite);
    assert!(
        fav_added.state.in_library,
        "favoriting must add to library when add_favorites_to_library is true"
    );

    // Disable add_favorites_to_library in prefs -> favoriting must NOT add to library!
    let prefs = MusicPrefs {
        add_favorites_to_library: false,
        ..Default::default()
    };
    let pref_resp = client
        .put(srv.url("/api/hub/music/prefs"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&prefs)
        .send()
        .await
        .unwrap();
    assert_eq!(pref_resp.status(), StatusCode::OK);
    let pref_env: MusicPrefsEnvelope = pref_resp.json().await.unwrap();
    assert!(!pref_env.prefs.add_favorites_to_library);

    let fav_not_added: MusicTrack = client
        .put(srv.url(&format!("/api/hub/music/tracks/{unowned_ref_2}/favorite")))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicTrackFavoriteRequest { favorite: true })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(fav_not_added.state.favorite);
    assert!(
        !fav_not_added.state.in_library,
        "favoriting must NOT add to library when add_favorites_to_library is false"
    );

    // 6. Hidden songs stay in library (they only leave recommendations).
    // Also test album & artist favorite endpoints (respecting add_favorites_to_library = false).
    let alb_fav: MusicAlbumSummary = client
        .put(srv.url("/api/hub/music/albums/alb_09/favorite"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicEntityFavoriteRequest { favorite: true })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(alb_fav.favorite);
    assert!(!alb_fav.in_library);

    let art_fav: MusicArtistSummary = client
        .put(srv.url("/api/hub/music/artists/art_nordic_glass/favorite"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicEntityFavoriteRequest { favorite: true })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(art_fav.favorite);
    assert!(!art_fav.in_library);

    let hidden_trk: MusicTrack = client
        .put(srv.url("/api/hub/music/tracks/trk_demo_001/hidden"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicTrackHiddenRequest { hidden: true })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(hidden_trk.state.hidden);
    assert!(hidden_trk.state.in_library);
    let songs_check: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?limit=500"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        songs_check
            .items
            .iter()
            .any(|t| t.track_ref == "trk_demo_001" && t.state.hidden),
        "hidden song must remain in library"
    );

    // 7. Get Info overrides affect sorting, genres, composers, and stay isolated per user!
    let patched: MusicTrack = client
        .patch(srv.url("/api/hub/music/tracks/trk_demo_001/info"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&json!({
            "title": "The Aaaardvark Élan",
            "artist": "An Aaaardvark Artist",
            "genre": "Custom Baroque Synth",
            "composer": "Alex Custom Composer",
            "year": 1999
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(patched.title, "The Aaaardvark Élan");
    assert_eq!(patched.genre.as_deref(), Some("Custom Baroque Synth"));
    assert_eq!(patched.composer.as_deref(), Some("Alex Custom Composer"));
    assert_eq!(patched.year, Some(1999));

    // Must sort FIRST under bucket "A" (ignoring leading "The ")!
    let after_override: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?sort=title&dir=asc&limit=5"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_override.items[0].track_ref, "trk_demo_001");
    assert_eq!(after_override.items[0].title, "The Aaaardvark Élan");

    // Genres & composers views reflect Alex's override.
    let genres: MusicLibraryPage<MusicGenreSummary> = client
        .get(srv.url("/api/hub/music/library/genres"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(genres
        .items
        .iter()
        .any(|g| g.name == "Custom Baroque Synth" && g.track_count == 1));

    let composers: MusicLibraryPage<MusicComposerSummary> = client
        .get(srv.url("/api/hub/music/library/composers"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(composers
        .items
        .iter()
        .any(|c| c.name == "Alex Custom Composer" && c.track_count == 1));

    // Sam does NOT see Alex's Get Info override!
    let sam_songs: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?sort=title&dir=asc&limit=500"))
        .header("Cookie", &sam_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let sam_t1 = sam_songs
        .items
        .iter()
        .find(|t| t.track_ref == "trk_demo_001")
        .unwrap();
    assert_ne!(sam_t1.title, "The Aaaardvark Élan");
    assert_ne!(sam_t1.genre.as_deref(), Some("Custom Baroque Synth"));

    // Recent, Search, Artist Detail, and Export endpoints return valid scoped data.
    let recent: MusicShelfPage = client
        .get(srv.url("/api/hub/music/library/recent"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(recent.shelves.len() >= 2);

    let search: MusicLibrarySearchResponse = client
        .get(srv.url("/api/hub/music/library/search?q=aaaardvark"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(search.songs.iter().any(|t| t.track_ref == "trk_demo_001"));

    let artist_detail: MusicArtistPage = client
        .get(srv.url("/api/hub/music/library/artists/art_midnight_signal"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(artist_detail.artist.id, "art_midnight_signal");
    assert!(!artist_detail.shelves.is_empty());

    // The song count in the artist list equals the songs on that artist's library page, also when
    // some of them come from a compilation.
    let listed: MusicLibraryPage<MusicArtistSummary> = client
        .get(srv.url("/api/hub/music/library/artists?limit=500"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!listed.items.is_empty());
    for artist in &listed.items {
        let page: MusicArtistPage = client
            .get(srv.url(&format!("/api/hub/music/library/artists/{}", artist.id)))
            .header("Cookie", &alex_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        let songs = page
            .shelves
            .iter()
            .flat_map(|shelf| &shelf.items)
            .filter(|item| matches!(item, MusicItem::Track(_) | MusicItem::Video(_)))
            .count();
        let expected = match songs {
            0 => None,
            1 => Some("1 song".to_string()),
            n => Some(format!("{n} songs")),
        };
        assert_eq!(artist.subtitle, expected, "song count of {}", artist.name);
    }

    // Clearing Get Info overrides with null/empty reverts sorting and genre back to defaults.
    let cleared: MusicTrack = client
        .patch(srv.url("/api/hub/music/tracks/trk_demo_001/info"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&json!({
            "title": null,
            "artist": "",
            "genre": null,
            "composer": null,
            "year": null
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(cleared.title, "The Aaaardvark Élan");
    assert_ne!(cleared.genre.as_deref(), Some("Custom Baroque Synth"));

    // Removing the last track of an album removes the album from Library -> Albums (404 on detail).
    let added_single: MusicAlbumPage = client
        .put(srv.url("/api/hub/music/library/albums/alb_04"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(added_single.tracks.len(), 2);
    // Sam does NOT have alb_04 -> 404 isolation!
    assert_eq!(
        client
            .get(srv.url("/api/hub/music/library/albums/alb_04"))
            .header("Cookie", &sam_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    for t in &added_single.tracks {
        assert_eq!(
            client
                .delete(srv.url(&format!("/api/hub/music/library/tracks/{}", t.track_ref)))
                .header("Cookie", &alex_cookie)
                .header("Origin", &srv.origin)
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
    assert_eq!(
        client
            .get(srv.url("/api/hub/music/library/albums/alb_04"))
            .header("Cookie", &alex_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Adding a `yt:` song this server has never stored mints a canonical `trk_` ref once.
    let fresh_ref = {
        let conn = srv.sqlite();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        let (track_id, video_id): (String, String) = conn
            .query_row(
                "SELECT s.track_id, s.video_id FROM music_track_sources s
                 JOIN music_tracks t ON t.id = s.track_id
                 WHERE s.kind = 'atv' AND t.unavailable_at IS NULL
                 ORDER BY s.video_id DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        conn.execute("DELETE FROM music_tracks WHERE id = ?1", [&track_id])
            .unwrap();
        format!("yt:{video_id}")
    };
    let minted_1: MusicTrack = client
        .put(srv.url(&format!("/api/hub/music/library/tracks/{fresh_ref}")))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&json!({ "title": "Title Sent By The Browser" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(minted_1.track_ref.starts_with("trk_"));
    // Song records are shared between users, so a title in the request is ignored.
    assert_ne!(minted_1.title, "Title Sent By The Browser");
    assert!(minted_1.state.in_library);
    let minted_2: MusicTrack = client
        .put(srv.url(&format!("/api/hub/music/library/tracks/{fresh_ref}")))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(minted_1.track_ref, minted_2.track_ref);
    // A video the catalogue does not know is refused and leaves no record behind.
    let unknown = client
        .put(srv.url("/api/hub/music/library/tracks/yt:MintTest001"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&json!({ "title": "Title Sent By The Browser" }))
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);
    let leftovers: i64 = srv
        .sqlite()
        .query_row(
            "SELECT COUNT(*) FROM music_track_sources WHERE video_id = 'MintTest001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(leftovers, 0);
    // Unknown `trk_` ref returns 404; invalid ref returns 400.
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/library/tracks/trk_doesnotexist"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/library/tracks/invalid_ref"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    let export: MusicLibraryExportPayload = client
        .get(srv.url("/api/hub/music/library/export"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(export.schema_version, 1);
    assert!(!export.songs.is_empty());
    assert!(!export.playlists.is_empty());
    assert!(export
        .playlists
        .iter()
        .any(|p| p.playlist.kind == MusicPlaylistKind::Favorites));
}

// =============================================================================================
// 2. Keyset cursor stability under live mutations (inserts & deletes before cursor)
// =============================================================================================

#[tokio::test]
async fn keyset_cursors_stay_correct_while_list_mutates() {
    let srv = spawn_server(true).await;
    let client = http();
    let (cookie, alex) = login(&srv, "alex", "demo").await;

    // Fetch full baseline order for Title ASC.
    let baseline: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?sort=title&dir=asc&limit=500"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(baseline.items.len() >= 15);
    let baseline_ids: Vec<String> = baseline.items.iter().map(|t| t.track_ref.clone()).collect();

    // Fetch page 1 (limit 5).
    let page1: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?sort=title&dir=asc&limit=5"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page1.items.len(), 5);
    let cursor1 = page1.next_cursor.clone().expect("expected next_cursor");
    assert_eq!(
        page1
            .items
            .iter()
            .map(|t| t.track_ref.as_str())
            .collect::<Vec<_>>(),
        baseline_ids[0..5]
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
    );

    // Mutate BEFORE the cursor: delete item[1] from page 1 AND insert a new track sorting at "0_aaa" ("AAA First")!
    let del_resp = client
        .delete(srv.url(&format!(
            "/api/hub/music/library/tracks/{}",
            page1.items[1].track_ref
        )))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    {
        let mut conn = srv.sqlite();
        let tx = conn.transaction().unwrap();
        let new_tid = mchub_server::music::store::resolve_or_mint_track(
            &tx,
            &TrackMintInput {
                preferred_id: Some("trk_cursor_before".to_string()),
                title: "Aaa Inserted Before Cursor".to_string(),
                sources: vec![TrackSourceInput {
                    video_id: "CurInsBef01".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(120_000),
                    is_primary: true,
                }],
                ..Default::default()
            },
        )
        .unwrap();
        tx.execute(
            "INSERT INTO music_library_tracks (user_id, track_id, added_at) VALUES (?1, ?2, ?3)",
            params![&alex.user.id, &new_tid, now_iso()],
        )
        .unwrap();
        tx.commit().unwrap();
    }

    // Fetch page 2 using cursor1 -> MUST start cleanly at baseline_ids[5] (ZERO duplicates, ZERO skips!).
    let mut collected: Vec<String> = page1.items.iter().map(|t| t.track_ref.clone()).collect();
    let mut cur = Some(cursor1);
    while let Some(c) = cur {
        let p: MusicLibraryPage<MusicTrack> = client
            .get(srv.url(&format!(
                "/api/hub/music/library/songs?sort=title&dir=asc&limit=5&cursor={}",
                urlencoding::encode(&c)
            )))
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        for item in &p.items {
            collected.push(item.track_ref.clone());
        }
        cur = p.next_cursor;
    }
    assert_eq!(
        collected, baseline_ids,
        "keyset pagination must neither skip nor duplicate rows after inserts/deletes before cursor"
    );

    // Mismatched sort/dir or corrupt cursor returns 400.
    let bad_sort = client
        .get(srv.url(&format!(
            "/api/hub/music/library/songs?sort=plays&dir=desc&cursor={}",
            urlencoding::encode(page1.next_cursor.as_deref().unwrap())
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(bad_sort.status(), StatusCode::BAD_REQUEST);

    let corrupt = client
        .get(srv.url("/api/hub/music/library/songs?cursor=not-valid-base64!!!"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(corrupt.status(), StatusCode::BAD_REQUEST);
}

// =============================================================================================
// 3. 20,000-song performance benchmark (real timing printed & asserted)
// =============================================================================================

#[tokio::test]
async fn library_20000_songs_stays_fast() {
    let srv = spawn_server(true).await;
    let client = http();
    let (cookie, alex) = login(&srv, "alex", "demo").await;

    // Seed 20,000 songs into Alex's library in a single transaction.
    let seed_start = Instant::now();
    {
        let mut conn = srv.sqlite();
        let tx = conn.transaction().unwrap();
        tx.execute(
            "DELETE FROM music_library_tracks WHERE user_id = ?1",
            params![&alex.user.id],
        )
        .unwrap();
        let mut t_stmt = tx
            .prepare(
                "INSERT INTO music_tracks (id, title, sort_title, sort_artist, album_id, disc_no, track_no,
                     duration_ms, explicit, year, genre, composer, art_url, unavailable_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, NULL, 1, ?5, ?6, 0, ?7, ?8, NULL, NULL, NULL, ?9, ?9)",
            )
            .unwrap();
        let mut lt_stmt = tx
            .prepare(
                "INSERT INTO music_library_tracks (user_id, track_id, added_at) VALUES (?1, ?2, ?3)",
            )
            .unwrap();
        let mut u_stmt = tx
            .prepare(
                "INSERT INTO music_track_user (user_id, track_id, favorite, rating, hidden, play_count, last_played_at)
                 VALUES (?1, ?2, ?3, ?4, 0, ?5, ?6)",
            )
            .unwrap();

        let letters = b"abcdefghijklmnopqrstuvwxyz0123456789";
        let genres = [
            "Synthwave",
            "Jazz",
            "Rock",
            "Ambient",
            "Classical",
            "Electronic",
        ];
        let base_time = Utc::now();
        for i in 0..20_000usize {
            let tid = format!("trk_perf_{i:05}");
            let c1 = letters[i % letters.len()] as char;
            let c2 = letters[(i / letters.len()) % letters.len()] as char;
            let prefix = match i % 10 {
                0 => "The ",
                1 => "A ",
                _ => "",
            };
            let title = format!("{prefix}{c1}{c2} Song {i:05}");
            let sort_t = music_sort_key(&title);
            let sort_a = format!("{c2} artist {:03}", i % 500);
            let added_at = (base_time - ChronoDuration::seconds(i as i64))
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            let genre = genres[i % genres.len()];
            t_stmt
                .execute(params![
                    &tid,
                    &title,
                    &sort_t,
                    &sort_a,
                    (i % 20 + 1) as i64,
                    (150_000 + (i % 180) * 1_000) as i64,
                    (1990 + (i % 37)) as i64,
                    genre,
                    &added_at,
                ])
                .unwrap();
            lt_stmt
                .execute(params![&alex.user.id, &tid, &added_at])
                .unwrap();
            if i % 4 == 0 {
                u_stmt
                    .execute(params![
                        &alex.user.id,
                        &tid,
                        i64::from(i % 20 == 0),
                        Some(((i % 5) + 1) as i64),
                        (i % 250) as i64,
                        &added_at,
                    ])
                    .unwrap();
            }
        }
        // Add 5 Get Info overrides to exercise the two-stream merge path on 20,000 songs.
        for i in 0..5usize {
            tx.execute(
                "INSERT INTO music_track_user (user_id, track_id, title_override)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(user_id, track_id) DO UPDATE SET title_override = excluded.title_override",
                params![&alex.user.id, format!("trk_perf_{i:05}"), format!("The A! Override {i}")],
            )
            .unwrap();
        }
        drop(t_stmt);
        drop(lt_stmt);
        drop(u_stmt);
        tx.commit().unwrap();
    }
    let seed_ms = seed_start.elapsed().as_millis();

    // Query 1: Title ASC page 1 (100 rows + buckets + total == 20,000)
    let t0 = Instant::now();
    let p1: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?sort=title&dir=asc&limit=100"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let q_title_p1_ms = t0.elapsed().as_millis();
    assert_eq!(p1.total, 20_000);
    assert_eq!(p1.items.len(), 100);
    assert!(p1.next_cursor.is_some());
    assert_eq!(p1.items[0].title, "The A! Override 0");
    assert_eq!(p1.buckets.last().map(|(b, _)| b.as_str()), Some("#"));

    // Query 2: Next page via keyset cursor
    let t1 = Instant::now();
    let p2: MusicLibraryPage<MusicTrack> = client
        .get(srv.url(&format!(
            "/api/hub/music/library/songs?sort=title&dir=asc&limit=100&cursor={}",
            urlencoding::encode(p1.next_cursor.as_deref().unwrap())
        )))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let q_title_p2_ms = t1.elapsed().as_millis();
    assert_eq!(p2.items.len(), 100);
    assert_ne!(p1.items[99].track_ref, p2.items[0].track_ref);

    // Query 3: Jump to bucket M
    let t2 = Instant::now();
    let pm: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?sort=title&dir=asc&bucket=M&limit=100"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let q_bucket_m_ms = t2.elapsed().as_millis();
    assert!(!pm.items.is_empty());
    assert!(pm
        .items
        .iter()
        .all(|t| music_sort_key(&t.title).starts_with('m')));

    // Query 4: Recently Added DESC
    let t3 = Instant::now();
    let pr: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?sort=recently_added&dir=desc&limit=100"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let q_recent_ms = t3.elapsed().as_millis();
    assert_eq!(pr.items.len(), 100);

    // Query 5: Search across 20,000 songs
    let t4 = Instant::now();
    let ps: MusicLibraryPage<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs?q=override&limit=100"))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let q_search_ms = t4.elapsed().as_millis();
    assert_eq!(ps.total, 5);

    eprintln!(
        "[20k-bench] seed={seed_ms}ms title_p1={q_title_p1_ms}ms title_p2={q_title_p2_ms}ms bucket_m={q_bucket_m_ms}ms recent={q_recent_ms}ms search={q_search_ms}ms"
    );
    assert!(q_title_p1_ms < 1_000, "20k title_p1 took {q_title_p1_ms}ms");
    assert!(q_title_p2_ms < 1_000, "20k title_p2 took {q_title_p2_ms}ms");
    assert!(q_bucket_m_ms < 1_000, "20k bucket_m took {q_bucket_m_ms}ms");
    assert!(q_recent_ms < 1_000, "20k recent took {q_recent_ms}ms");
    assert!(q_search_ms < 1_000, "20k search took {q_search_ms}ms");
}

// =============================================================================================
// 4. Playlists: duplicates, item_ids, 409 optimistic revision, concurrent edits, 4-album cover,
//    built-in Favorite Songs, permissions (owner|editor|viewer) & WS isolation
// =============================================================================================

#[tokio::test]
async fn playlists_duplicates_409_concurrency_covers_favorites_permissions_and_ws() {
    let srv = spawn_server(true).await;
    let client = http();
    let (alex_cookie, _alex) = login(&srv, "alex", "demo").await;
    let (sam_cookie, sam) = login(&srv, "sam", "demo").await;
    let (admin_cookie, _admin) = login(&srv, "admin", "admin").await;

    let mut ws_alex = connect_ws(&srv, &alex_cookie).await;
    let mut ws_sam = connect_ws(&srv, &sam_cookie).await;
    let mut ws_admin = connect_ws(&srv, &admin_cookie).await;

    // 1. Built-in Favorite Songs playlist is always present and reflects favorites live.
    let pls: Vec<MusicPlaylistSummary> = client
        .get(srv.url("/api/hub/music/playlists"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let fav_pl = pls
        .iter()
        .find(|p| p.id == "favorites" && p.kind == MusicPlaylistKind::Favorites)
        .expect("built-in Favorite Songs playlist must be listed");
    assert!(fav_pl.track_count > 0);
    let fav_page: MusicPlaylistPage = client
        .get(srv.url("/api/hub/music/playlists/favorites"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fav_page.items.len(), fav_pl.track_count as usize);
    // Cannot delete or rename built-in Favorite Songs.
    let del_fav = client
        .delete(srv.url("/api/hub/music/playlists/favorites"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del_fav.status(), StatusCode::FORBIDDEN);

    // 2. Create playlist with tracks from 5 distinct albums + duplicate song!
    // Pick 1 track from each of 5 distinct albums.
    let album_tracks: Vec<(String, String)> = {
        let conn = srv.sqlite();
        let mut stmt = conn
            .prepare(
                "SELECT album_id, MIN(id) FROM music_tracks
                 WHERE album_id IS NOT NULL AND art_url IS NOT NULL
                 GROUP BY album_id ORDER BY album_id ASC LIMIT 5",
            )
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(album_tracks.len(), 5);

    let create_resp = client
        .post(srv.url("/api/hub/music/playlists"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreatePlaylistRequest {
            title: "Alex Private Mix".to_string(),
            description: "Duplicates and covers test".to_string(),
            kind: MusicPlaylistKind::User,
            folder_id: None,
            collaborative: false,
            rules: None,
            track_refs: vec![
                album_tracks[0].1.clone(),
                album_tracks[1].1.clone(),
                album_tracks[2].1.clone(),
                album_tracks[3].1.clone(),
                album_tracks[0].1.clone(), // Duplicate!
                album_tracks[4].1.clone(), // 5th distinct album (must be ignored by 4-album cover)
            ],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let created: MusicPlaylistSummary = create_resp.json().await.unwrap();
    assert_eq!(created.track_count, 6);
    assert_eq!(created.revision, 1);

    // Cover URL points to /cover mosaic of the first 4 distinct albums (5th ignored).
    let cover_url = created
        .art
        .as_ref()
        .expect("expected 4-album cover art")
        .url
        .clone();
    assert!(cover_url.starts_with(&format!("/api/hub/music/playlists/{}/cover", created.id)));
    let cover_resp = client
        .get(srv.url(&cover_url))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(cover_resp.status(), StatusCode::OK);
    let svg = cover_resp.text().await.unwrap();
    let expected_desc = format!(
        "<desc>{},{},{},{}</desc>",
        album_tracks[0].0, album_tracks[1].0, album_tracks[2].0, album_tracks[3].0
    );
    assert!(
        svg.contains(&expected_desc),
        "cover mosaic must use exact first 4 distinct albums, got: {svg}"
    );
    assert!(!svg.contains(&album_tracks[4].0));

    // The page gets the real artwork of those same four albums, in order, to draw the cover.
    let expected_arts: Vec<String> = {
        let conn = srv.sqlite();
        album_tracks[..4]
            .iter()
            .map(|(album_id, _)| {
                conn.query_row(
                    "SELECT art_url FROM music_albums WHERE id = ?1",
                    [album_id],
                    |r| r.get::<_, String>(0),
                )
                .unwrap()
            })
            .collect()
    };
    let got_arts: Vec<String> = created.cover_arts.iter().map(|a| a.url.clone()).collect();
    assert_eq!(got_arts, expected_arts);

    // WS isolation: Alex got MusicPlaylistChanged for private playlist; Sam and Admin did NOT!
    let ev_alex = drain_ws_events(&mut ws_alex, 250).await;
    let ev_sam = drain_ws_events(&mut ws_sam, 150).await;
    let ev_admin = drain_ws_events(&mut ws_admin, 150).await;
    assert!(ev_alex.iter().any(|e| matches!(
        e,
        WsServerEvent::MusicPlaylistChanged { playlist_id, .. } if playlist_id == &created.id
    )));
    assert!(!ev_sam.iter().any(|e| matches!(
        e,
        WsServerEvent::MusicPlaylistChanged { playlist_id, .. } if playlist_id == &created.id
    )));
    assert!(!ev_admin.iter().any(|e| matches!(
        e,
        WsServerEvent::MusicPlaylistChanged { playlist_id, .. } if playlist_id == &created.id
    )));

    // 3. Sam cannot probe Alex's private playlist (404 everywhere, including /cover).
    for (method, path, body) in [
        (
            "GET",
            format!("/api/hub/music/playlists/{}", created.id),
            None,
        ),
        (
            "GET",
            format!("/api/hub/music/playlists/{}/cover", created.id),
            None,
        ),
        (
            "PATCH",
            format!("/api/hub/music/playlists/{}", created.id),
            Some(json!({ "title": "Hacked" })),
        ),
        (
            "DELETE",
            format!("/api/hub/music/playlists/{}", created.id),
            None,
        ),
        (
            "POST",
            format!("/api/hub/music/playlists/{}/items", created.id),
            Some(json!({ "track_refs": ["trk_demo_001"] })),
        ),
        (
            "POST",
            format!("/api/hub/music/playlists/{}/reorder", created.id),
            Some(json!({ "item_ids": [], "revision": 1 })),
        ),
    ] {
        let req = match method {
            "GET" => client.get(srv.url(&path)),
            "PATCH" => client.patch(srv.url(&path)).header("Origin", &srv.origin),
            "DELETE" => client.delete(srv.url(&path)).header("Origin", &srv.origin),
            "POST" => client.post(srv.url(&path)).header("Origin", &srv.origin),
            _ => unreachable!(),
        }
        .header("Cookie", &sam_cookie);
        let req = if let Some(b) = body {
            req.json(&b)
        } else {
            req
        };
        let resp = req.send().await.unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "Sam must receive 404 on {method} {path}"
        );
    }

    // 4. Duplicate item_id delete removes ONLY the specified copy, and cursor pagination walks every item cleanly!
    let page: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", created.id)))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.items.len(), 6);
    assert_eq!(page.items[0].track.track_ref, page.items[4].track.track_ref);
    assert_ne!(page.items[0].item_id, page.items[4].item_id);

    // Keyset paginate playlist with limit=2 and confirm exact item_id sequence (including duplicates).
    let mut paged_item_ids: Vec<String> = Vec::new();
    let mut pl_cur: Option<String> = None;
    loop {
        let q = match pl_cur {
            Some(ref c) => format!("?limit=2&cursor={}", urlencoding::encode(c)),
            None => "?limit=2".to_string(),
        };
        let chunk: MusicPlaylistPage = client
            .get(srv.url(&format!("/api/hub/music/playlists/{}{q}", created.id)))
            .header("Cookie", &alex_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        paged_item_ids.extend(chunk.items.iter().map(|i| i.item_id.clone()));
        pl_cur = chunk.next_cursor;
        if pl_cur.is_none() {
            break;
        }
    }
    assert_eq!(
        paged_item_ids,
        page.items
            .iter()
            .map(|i| i.item_id.clone())
            .collect::<Vec<_>>()
    );

    let del_dup = client
        .delete(srv.url(&format!(
            "/api/hub/music/playlists/{}/items/{}",
            created.id, page.items[0].item_id
        )))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del_dup.status(), StatusCode::OK);

    let after_del: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", created.id)))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(after_del.items.len(), 5);
    assert_eq!(after_del.playlist.revision, 2);
    assert!(after_del
        .items
        .iter()
        .any(|i| i.item_id == page.items[4].item_id));

    // 5. Optimistic revision reorder + concurrent reorder race -> exactly one 200 and one 409!
    let rev = after_del.playlist.revision;
    let ids_a: Vec<String> = after_del
        .items
        .iter()
        .rev()
        .map(|i| i.item_id.clone())
        .collect();
    let mut ids_b = ids_a.clone();
    ids_b.swap(0, 1);

    let url_reorder = srv.url(&format!("/api/hub/music/playlists/{}/reorder", created.id));
    let (r1, r2) = tokio::join!(
        client
            .post(&url_reorder)
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPlaylistReorderRequest {
                item_ids: ids_a,
                revision: rev,
            })
            .send(),
        client
            .post(&url_reorder)
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPlaylistReorderRequest {
                item_ids: ids_b,
                revision: rev,
            })
            .send()
    );
    let statuses = [r1.unwrap().status(), r2.unwrap().status()];
    assert!(
        statuses.contains(&StatusCode::OK) && statuses.contains(&StatusCode::CONFLICT),
        "concurrent reorders at same revision must yield one 200 and one 409, got {statuses:?}"
    );

    // 6. Roles: collaborative playlist with viewer vs editor + WS fan-out to exact audience!
    let collab_patch = client
        .patch(srv.url(&format!("/api/hub/music/playlists/{}", created.id)))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicUpdatePlaylistRequest {
            collaborative: Some(true),
            ..Default::default()
        })
        .send()
        .await
        .unwrap();
    assert_eq!(collab_patch.status(), StatusCode::OK);

    // Add Sam as viewer first.
    {
        let conn = srv.sqlite();
        conn.execute(
            "INSERT INTO music_playlist_members (playlist_id, user_id, role, joined_at)
             VALUES (?1, ?2, 'viewer', ?3)",
            params![&created.id, &sam.user.id, now_iso()],
        )
        .unwrap();
    }
    // Viewer can GET (200), gets 403 on add items, PATCH, DELETE.
    assert_eq!(
        client
            .get(srv.url(&format!("/api/hub/music/playlists/{}", created.id)))
            .header("Cookie", &sam_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(srv.url(&format!("/api/hub/music/playlists/{}/items", created.id)))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPlaylistAddItemsRequest {
                track_refs: vec!["trk_demo_001".to_string()],
            })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Promote Sam to editor -> can add items (200), STILL 403 on PATCH/DELETE!
    {
        let conn = srv.sqlite();
        conn.execute(
            "UPDATE music_playlist_members SET role = 'editor' WHERE playlist_id = ?1 AND user_id = ?2",
            params![&created.id, &sam.user.id],
        )
        .unwrap();
    }
    let _ = drain_ws_events(&mut ws_alex, 80).await;
    let _ = drain_ws_events(&mut ws_sam, 80).await;
    let _ = drain_ws_events(&mut ws_admin, 80).await;

    let sam_add = client
        .post(srv.url(&format!("/api/hub/music/playlists/{}/items", created.id)))
        .header("Cookie", &sam_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicPlaylistAddItemsRequest {
            track_refs: vec!["trk_demo_002".to_string()],
        })
        .send()
        .await
        .unwrap();
    assert_eq!(sam_add.status(), StatusCode::OK);
    let sam_add_page: MusicPlaylistPage = sam_add.json().await.unwrap();
    assert_eq!(
        sam_add_page
            .items
            .last()
            .and_then(|i| i.added_by.as_ref())
            .map(|u| u.id.as_str()),
        Some(sam.user.id.as_str())
    );

    // BOTH Alex (owner) and Sam (editor) receive MusicPlaylistChanged; Admin (non-member) does NOT!
    let ev_alex = drain_ws_events(&mut ws_alex, 250).await;
    let ev_sam = drain_ws_events(&mut ws_sam, 250).await;
    let ev_admin = drain_ws_events(&mut ws_admin, 150).await;
    assert!(ev_alex.iter().any(|e| matches!(
        e,
        WsServerEvent::MusicPlaylistChanged { playlist_id, .. } if playlist_id == &created.id
    )));
    assert!(ev_sam.iter().any(|e| matches!(
        e,
        WsServerEvent::MusicPlaylistChanged { playlist_id, .. } if playlist_id == &created.id
    )));
    assert!(!ev_admin.iter().any(|e| matches!(
        e,
        WsServerEvent::MusicPlaylistChanged { playlist_id, .. } if playlist_id == &created.id
    )));

    // Editor still gets 403 on PATCH / DELETE.
    assert_eq!(
        client
            .patch(srv.url(&format!("/api/hub/music/playlists/{}", created.id)))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "title": "Not Allowed" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        client
            .delete(srv.url(&format!("/api/hub/music/playlists/{}", created.id)))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );

    // Owner disables collaborative -> Sam is no longer a member and the playlist is gone for Sam.
    assert_eq!(
        client
            .patch(srv.url(&format!("/api/hub/music/playlists/{}", created.id)))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "collaborative": false }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .post(srv.url(&format!("/api/hub/music/playlists/{}/items", created.id)))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPlaylistAddItemsRequest {
                track_refs: vec!["trk_demo_003".to_string()],
            })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Direct check on `require_playlist_role` seam (used by Library & Together for items/delete/share):
    // - Owner satisfies Viewer, Editor, and Owner.
    // - Editor satisfies Viewer and Editor, rejected with 403 for Owner (delete/share).
    // - Viewer satisfies Viewer only, rejected with 403 for Editor and Owner.
    // - Non-member rejected with 404 on every role.
    {
        let conn = srv.sqlite();
        conn.execute(
            "UPDATE music_playlists SET collaborative = 1 WHERE id = ?1",
            params![&created.id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_playlist_members (playlist_id, user_id, role, joined_at)
             VALUES (?1, ?2, 'editor', '2026-12-01T00:00:00Z')",
            params![&created.id, &sam.user.id],
        )
        .unwrap();
        assert_eq!(
            require_playlist_role(&conn, "demo-alex", &created.id, PlaylistRole::Owner).unwrap(),
            PlaylistRole::Owner
        );
        assert_eq!(
            require_playlist_role(&conn, &sam.user.id, &created.id, PlaylistRole::Editor).unwrap(),
            PlaylistRole::Editor
        );
        assert_eq!(
            require_playlist_role(&conn, &sam.user.id, &created.id, PlaylistRole::Owner)
                .unwrap_err()
                .status_code(),
            StatusCode::FORBIDDEN
        );
        conn.execute(
            "UPDATE music_playlist_members SET role = 'viewer' WHERE playlist_id = ?1 AND user_id = ?2",
            params![&created.id, &sam.user.id],
        )
        .unwrap();
        assert_eq!(
            require_playlist_role(&conn, &sam.user.id, &created.id, PlaylistRole::Viewer).unwrap(),
            PlaylistRole::Viewer
        );
        assert_eq!(
            require_playlist_role(&conn, &sam.user.id, &created.id, PlaylistRole::Editor)
                .unwrap_err()
                .status_code(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            require_playlist_role(&conn, &sam.user.id, &created.id, PlaylistRole::Owner)
                .unwrap_err()
                .status_code(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            require_playlist_role(&conn, "demo-admin", &created.id, PlaylistRole::Viewer)
                .unwrap_err()
                .status_code(),
            StatusCode::NOT_FOUND
        );
    }
}

// =============================================================================================
// 5. Nested folders (cycle-safe, depth cap, re-parent on delete) & 6 pins + isolation
// =============================================================================================

#[tokio::test]
async fn folders_cycle_detection_reparenting_and_pins_cap() {
    let srv = spawn_server(true).await;
    let client = http();
    let (alex_cookie, _alex) = login(&srv, "alex", "demo").await;
    let (sam_cookie, _sam) = login(&srv, "sam", "demo").await;

    // Create 3-level hierarchy: root -> mid -> leaf.
    let f_root: MusicPlaylistFolder = client
        .post(srv.url("/api/hub/music/folders"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreateFolderRequest {
            title: "Root".to_string(),
            parent_id: None,
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let f_mid: MusicPlaylistFolder = client
        .post(srv.url("/api/hub/music/folders"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreateFolderRequest {
            title: "Mid".to_string(),
            parent_id: Some(f_root.id.clone()),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let f_leaf: MusicPlaylistFolder = client
        .post(srv.url("/api/hub/music/folders"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreateFolderRequest {
            title: "Leaf".to_string(),
            parent_id: Some(f_mid.id.clone()),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Direct self-cycle -> 400.
    let self_cycle = client
        .patch(srv.url(&format!("/api/hub/music/folders/{}", f_root.id)))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicUpdateFolderRequest {
            parent_id: Some(Some(f_root.id.clone())),
            ..Default::default()
        })
        .send()
        .await
        .unwrap();
    assert_eq!(self_cycle.status(), StatusCode::BAD_REQUEST);

    // Indirect 3-node cycle (root -> leaf) -> 400.
    let indirect_cycle = client
        .patch(srv.url(&format!("/api/hub/music/folders/{}", f_root.id)))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicUpdateFolderRequest {
            parent_id: Some(Some(f_leaf.id.clone())),
            ..Default::default()
        })
        .send()
        .await
        .unwrap();
    assert_eq!(indirect_cycle.status(), StatusCode::BAD_REQUEST);

    // Sam cannot use or modify Alex's folder -> 404.
    assert_eq!(
        client
            .patch(srv.url(&format!("/api/hub/music/folders/{}", f_root.id)))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "title": "Stolen" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        client
            .post(srv.url("/api/hub/music/playlists"))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicCreatePlaylistRequest {
                title: "Cross-user Folder".to_string(),
                folder_id: Some(f_root.id.clone()),
                ..Default::default()
            })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Put a playlist inside f_mid, then delete f_mid -> both f_leaf and playlist re-parent to f_root!
    let pl_in_mid: MusicPlaylistSummary = client
        .post(srv.url("/api/hub/music/playlists"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreatePlaylistRequest {
            title: "Inside Mid".to_string(),
            folder_id: Some(f_mid.id.clone()),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pl_in_mid.folder_id.as_deref(), Some(f_mid.id.as_str()));

    assert_eq!(
        client
            .delete(srv.url(&format!("/api/hub/music/folders/{}", f_mid.id)))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let folders: Vec<MusicPlaylistFolder> = client
        .get(srv.url("/api/hub/music/folders"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let leaf_after = folders.iter().find(|f| f.id == f_leaf.id).unwrap();
    assert_eq!(leaf_after.parent_id.as_deref(), Some(f_root.id.as_str()));
    let pl_after: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", pl_in_mid.id)))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        pl_after.playlist.folder_id.as_deref(),
        Some(f_root.id.as_str())
    );

    // Pins: 6 pins succeed, 7 pins -> 400, pinning another user's private playlist -> 404.
    let six_pins = vec![
        MusicPinInput {
            kind: MusicPinKind::Playlist,
            target_id: "favorites".to_string(),
        },
        MusicPinInput {
            kind: MusicPinKind::Playlist,
            target_id: pl_in_mid.id.clone(),
        },
        MusicPinInput {
            kind: MusicPinKind::Album,
            target_id: "alb_01".to_string(),
        },
        MusicPinInput {
            kind: MusicPinKind::Album,
            target_id: "alb_03".to_string(),
        },
        MusicPinInput {
            kind: MusicPinKind::Artist,
            target_id: "art_midnight_signal".to_string(),
        },
        MusicPinInput {
            kind: MusicPinKind::Track,
            target_id: "trk_demo_001".to_string(),
        },
    ];
    let pin_resp = client
        .put(srv.url("/api/hub/music/pins"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicPinsUpdateRequest {
            pins: six_pins.clone(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(pin_resp.status(), StatusCode::OK);
    let saved_pins: Vec<MusicPin> = pin_resp.json().await.unwrap();
    assert_eq!(saved_pins.len(), 6);
    assert_eq!(saved_pins[0].title, "Favorite Songs");

    let mut seven_pins = six_pins;
    seven_pins.push(MusicPinInput {
        kind: MusicPinKind::Track,
        target_id: "trk_demo_002".to_string(),
    });
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/pins"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPinsUpdateRequest { pins: seven_pins })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );

    // Sam trying to pin Alex's private playlist -> 404.
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/pins"))
            .header("Cookie", &sam_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicPinsUpdateRequest {
                pins: vec![MusicPinInput {
                    kind: MusicPinKind::Playlist,
                    target_id: pl_in_mid.id,
                }],
            })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
}

// =============================================================================================
// 6. Smart playlists verified against an independent pure-Rust reference filter + SQLi + privacy
// =============================================================================================

#[derive(Clone, Debug)]
struct RefTrack {
    id: String,
    title: String,
    artist: String,
    album: String,
    genre: String,
    year: Option<i64>,
    added_at: String,
    last_played_at: Option<String>,
    play_count: i64,
    skip_count: i64,
    favorite: bool,
    rating: i64,
    explicit: bool,
    duration_ms: i64,
    playlists: HashSet<String>,
}

fn ref_eval_rule(t: &RefTrack, rule: &MusicSmartRule, now: chrono::DateTime<Utc>) -> bool {
    let val = rule.value.trim();
    let val_l = val.to_ascii_lowercase();
    let eval_text = |field: &str| match rule.op {
        MusicSmartOp::Contains => field.to_ascii_lowercase().contains(&val_l),
        MusicSmartOp::NotContains => !field.to_ascii_lowercase().contains(&val_l),
        MusicSmartOp::Is => field.trim().to_ascii_lowercase() == val_l,
        MusicSmartOp::IsNot => field.trim().to_ascii_lowercase() != val_l,
        _ => unreachable!(),
    };
    let eval_int = |v: i64| {
        let target: i64 = val.parse().unwrap();
        match rule.op {
            MusicSmartOp::Is => v == target,
            MusicSmartOp::IsNot => v != target,
            MusicSmartOp::Gt => v > target,
            MusicSmartOp::Lt => v < target,
            _ => unreachable!(),
        }
    };
    let eval_opt_int = |v: Option<i64>| {
        let target: i64 = val.parse().unwrap();
        match rule.op {
            MusicSmartOp::Is => v == Some(target),
            MusicSmartOp::IsNot => v != Some(target),
            MusicSmartOp::Gt => v.is_some_and(|x| x > target),
            MusicSmartOp::Lt => v.is_some_and(|x| x < target),
            _ => unreachable!(),
        }
    };
    let eval_bool = |b: bool| match rule.op {
        MusicSmartOp::IsTrue => b,
        MusicSmartOp::IsFalse => !b,
        MusicSmartOp::Is => b == matches!(val_l.as_str(), "1" | "true" | "yes"),
        MusicSmartOp::IsNot => b != matches!(val_l.as_str(), "1" | "true" | "yes"),
        _ => unreachable!(),
    };
    let eval_ts = |ts: Option<&str>| match rule.op {
        MusicSmartOp::InLastDays => {
            let days: i64 = val.parse().unwrap();
            let cutoff =
                (now - ChronoDuration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true);
            ts.is_some_and(|s| s >= cutoff.as_str())
        }
        MusicSmartOp::NotInLastDays => {
            let days: i64 = val.parse().unwrap();
            let cutoff =
                (now - ChronoDuration::days(days)).to_rfc3339_opts(SecondsFormat::Millis, true);
            ts.is_none_or(|s| s < cutoff.as_str())
        }
        MusicSmartOp::Gt => {
            let cutoff = chrono::DateTime::parse_from_rfc3339(val)
                .unwrap()
                .with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            ts.is_some_and(|s| s > cutoff.as_str())
        }
        MusicSmartOp::Lt => {
            let cutoff = chrono::DateTime::parse_from_rfc3339(val)
                .unwrap()
                .with_timezone(&Utc)
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            ts.is_some_and(|s| s < cutoff.as_str())
        }
        _ => unreachable!(),
    };

    match rule.field {
        MusicSmartField::Title => eval_text(&t.title),
        MusicSmartField::Artist => eval_text(&t.artist),
        MusicSmartField::Album => eval_text(&t.album),
        MusicSmartField::Genre => eval_text(&t.genre),
        MusicSmartField::Year => eval_opt_int(t.year),
        MusicSmartField::AddedAt => eval_ts(Some(&t.added_at)),
        MusicSmartField::LastPlayedAt => eval_ts(t.last_played_at.as_deref()),
        MusicSmartField::PlayCount => eval_int(t.play_count),
        MusicSmartField::SkipCount => eval_int(t.skip_count),
        MusicSmartField::Favorite => eval_bool(t.favorite),
        MusicSmartField::Rating => eval_int(t.rating),
        MusicSmartField::Explicit => eval_bool(t.explicit),
        MusicSmartField::DurationMs => eval_int(t.duration_ms),
        MusicSmartField::InPlaylist => {
            let in_pl = if val == "favorites" {
                t.favorite
            } else {
                t.playlists.contains(val)
            };
            match rule.op {
                MusicSmartOp::Is => in_pl,
                MusicSmartOp::IsNot => !in_pl,
                _ => unreachable!(),
            }
        }
    }
}

#[tokio::test]
async fn smart_rules_match_reference_filter_and_prevent_sqli_and_leaks() {
    let srv = spawn_server(true).await;
    let client = http();
    let (alex_cookie, alex) = login(&srv, "alex", "demo").await;
    let (sam_cookie, _sam) = login(&srv, "sam", "demo").await;

    // Load Alex's entire library into our independent Rust reference vector.
    let conn = srv.sqlite();
    let mut visible_pl_tracks: HashMap<String, HashSet<String>> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT mpi.track_id, mpi.playlist_id
                 FROM music_playlist_items mpi
                 JOIN music_playlists mp ON mp.id = mpi.playlist_id
                 WHERE mp.user_id = ?1
                    OR EXISTS(SELECT 1 FROM music_playlist_members m WHERE m.playlist_id = mp.id AND m.user_id = ?1)",
            )
            .unwrap();
        let rows = stmt
            .query_map(params![&alex.user.id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .unwrap();
        for row in rows {
            let (tid, pid) = row.unwrap();
            visible_pl_tracks.entry(tid).or_default().insert(pid);
        }
    }

    let ref_tracks: Vec<RefTrack> = {
        let mut stmt = conn
            .prepare(
                "SELECT t.id,
                        COALESCE(NULLIF(trim(u.title_override), ''), t.title),
                        COALESCE(NULLIF(trim(u.artist_override), ''),
                                 (SELECT group_concat(name, ', ' ORDER BY position ASC)
                                  FROM music_track_artists mta WHERE mta.track_id = t.id), ''),
                        COALESCE(NULLIF(trim(u.album_override), ''), a.title, ''),
                        COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, ''),
                        COALESCE(u.year_override, t.year),
                        lt.added_at,
                        u.last_played_at,
                        COALESCE(u.play_count, 0),
                        COALESCE(u.skip_count, 0),
                        COALESCE(u.favorite, 0),
                        COALESCE(u.rating, 0),
                        t.explicit,
                        COALESCE(t.duration_ms, 0)
                 FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 LEFT JOIN music_albums a ON a.id = t.album_id
                 LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id
                 WHERE lt.user_id = ?1",
            )
            .unwrap();
        stmt.query_map(params![&alex.user.id], |r| {
            let id: String = r.get(0)?;
            Ok(RefTrack {
                playlists: visible_pl_tracks.get(&id).cloned().unwrap_or_default(),
                id,
                title: r.get(1)?,
                artist: r.get(2)?,
                album: r.get(3)?,
                genre: r.get(4)?,
                year: r.get(5)?,
                added_at: r.get(6)?,
                last_played_at: r.get(7)?,
                play_count: r.get(8)?,
                skip_count: r.get(9)?,
                favorite: r.get::<_, i64>(10)? != 0,
                rating: r.get(11)?,
                explicit: r.get::<_, i64>(12)? != 0,
                duration_ms: r.get(13)?,
            })
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    assert!(!ref_tracks.is_empty());

    let alex_coding_pl = format!("pl_{}_coding", alex.user.id);
    let now = Utc::now();

    let rule_sets: Vec<MusicSmartRules> = vec![
        MusicSmartRules {
            match_all: true,
            rules: vec![
                MusicSmartRule {
                    field: MusicSmartField::Favorite,
                    op: MusicSmartOp::IsTrue,
                    value: "".into(),
                },
                MusicSmartRule {
                    field: MusicSmartField::Rating,
                    op: MusicSmartOp::Gt,
                    value: "3".into(),
                },
            ],
            limit: Some(100),
            sort: MusicSort::Plays,
            dir: SortDir::Desc,
            live: true,
        },
        MusicSmartRules {
            match_all: false,
            rules: vec![
                MusicSmartRule {
                    field: MusicSmartField::Genre,
                    op: MusicSmartOp::Is,
                    value: "synthwave".into(),
                },
                MusicSmartRule {
                    field: MusicSmartField::Explicit,
                    op: MusicSmartOp::IsTrue,
                    value: "".into(),
                },
            ],
            limit: Some(200),
            sort: MusicSort::Title,
            dir: SortDir::Asc,
            live: true,
        },
        MusicSmartRules {
            match_all: true,
            rules: vec![
                MusicSmartRule {
                    field: MusicSmartField::Artist,
                    op: MusicSmartOp::Contains,
                    value: "midnight".into(),
                },
                MusicSmartRule {
                    field: MusicSmartField::Year,
                    op: MusicSmartOp::Gt,
                    value: "2024".into(),
                },
                MusicSmartRule {
                    field: MusicSmartField::SkipCount,
                    op: MusicSmartOp::Lt,
                    value: "2".into(),
                },
            ],
            limit: Some(200),
            sort: MusicSort::Year,
            dir: SortDir::Desc,
            live: true,
        },
        MusicSmartRules {
            match_all: true,
            rules: vec![
                MusicSmartRule {
                    field: MusicSmartField::AddedAt,
                    op: MusicSmartOp::InLastDays,
                    value: "30".into(),
                },
                MusicSmartRule {
                    field: MusicSmartField::LastPlayedAt,
                    op: MusicSmartOp::NotInLastDays,
                    value: "1".into(),
                },
            ],
            limit: Some(200),
            sort: MusicSort::RecentlyAdded,
            dir: SortDir::Desc,
            live: true,
        },
        MusicSmartRules {
            match_all: true,
            rules: vec![
                MusicSmartRule {
                    field: MusicSmartField::DurationMs,
                    op: MusicSmartOp::Gt,
                    value: "26000".into(),
                },
                MusicSmartRule {
                    field: MusicSmartField::Title,
                    op: MusicSmartOp::NotContains,
                    value: "archive".into(),
                },
                MusicSmartRule {
                    field: MusicSmartField::Album,
                    op: MusicSmartOp::IsNot,
                    value: "Iron & Ember".into(),
                },
            ],
            limit: Some(200),
            sort: MusicSort::Duration,
            dir: SortDir::Desc,
            live: true,
        },
        MusicSmartRules {
            match_all: true,
            rules: vec![
                MusicSmartRule {
                    field: MusicSmartField::InPlaylist,
                    op: MusicSmartOp::Is,
                    value: alex_coding_pl.clone(),
                },
                MusicSmartRule {
                    field: MusicSmartField::PlayCount,
                    op: MusicSmartOp::Gt,
                    value: "0".into(),
                },
            ],
            limit: Some(200),
            sort: MusicSort::Title,
            dir: SortDir::Asc,
            live: true,
        },
        MusicSmartRules {
            match_all: true,
            rules: vec![MusicSmartRule {
                field: MusicSmartField::InPlaylist,
                op: MusicSmartOp::Is,
                value: "favorites".into(),
            }],
            limit: Some(200),
            sort: MusicSort::Title,
            dir: SortDir::Asc,
            live: true,
        },
    ];

    for (idx, rules) in rule_sets.iter().enumerate() {
        let (sql_tracks, sql_total) =
            evaluate_smart_playlist(&conn, &srv.state.crypto, &alex.user.id, rules, now).unwrap();
        let expected_ids: HashSet<String> = ref_tracks
            .iter()
            .filter(|t| {
                if rules.match_all {
                    rules.rules.iter().all(|r| ref_eval_rule(t, r, now))
                } else {
                    rules.rules.iter().any(|r| ref_eval_rule(t, r, now))
                }
            })
            .map(|t| t.id.clone())
            .collect();
        let got_ids: HashSet<String> = sql_tracks.iter().map(|t| t.track_ref.clone()).collect();
        assert_eq!(
            sql_total as usize,
            expected_ids.len(),
            "rule set #{idx} total mismatch"
        );
        assert_eq!(got_ids, expected_ids, "rule set #{idx} track set mismatch");
    }

    // Verify SQL injection payload is strictly bound as a parameter, never interpolated in SQL!
    let sqli_payload = "'; DROP TABLE music_tracks; --";
    let compiled = compile_smart_where(
        &alex.user.id,
        &MusicSmartRules {
            match_all: true,
            rules: vec![MusicSmartRule {
                field: MusicSmartField::Title,
                op: MusicSmartOp::Contains,
                value: sqli_payload.to_string(),
            }],
            ..Default::default()
        },
        now,
    )
    .unwrap();
    assert!(!compiled.where_sql.contains("DROP TABLE"));
    assert_eq!(compiled.params.len(), 2);

    // Privacy check: Sam referencing Alex's private playlist in InPlaylist returns 0 matches!
    let sam_probe: MusicLibraryPage<MusicTrack> = client
        .post(srv.url("/api/hub/music/smart/preview"))
        .header("Cookie", &sam_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicSmartRules {
            match_all: true,
            rules: vec![MusicSmartRule {
                field: MusicSmartField::InPlaylist,
                op: MusicSmartOp::Is,
                value: alex_coding_pl,
            }],
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(
        sam_probe.total, 0,
        "InPlaylist smart rule must never leak another user's private playlist"
    );

    // Live-updating smart playlist updates automatically when a track gets rated 5 + favorited!
    let smart_pl: MusicPlaylistSummary = client
        .post(srv.url("/api/hub/music/playlists"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreatePlaylistRequest {
            title: "Live 5-Star Synth".to_string(),
            kind: MusicPlaylistKind::Smart,
            rules: Some(MusicSmartRules {
                match_all: true,
                rules: vec![
                    MusicSmartRule {
                        field: MusicSmartField::Genre,
                        op: MusicSmartOp::Is,
                        value: "LiveTestGenre".into(),
                    },
                    MusicSmartRule {
                        field: MusicSmartField::Rating,
                        op: MusicSmartOp::Is,
                        value: "5".into(),
                    },
                ],
                limit: Some(50),
                sort: MusicSort::Title,
                dir: SortDir::Asc,
                live: true,
            }),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(smart_pl.track_count, 0);

    // Update trk_demo_001 genre + rating=5 -> smart playlist immediately has 1 track!
    assert_eq!(
        client
            .patch(srv.url("/api/hub/music/tracks/trk_demo_001/info"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "genre": "LiveTestGenre" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/tracks/trk_demo_001/rating"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicTrackRatingRequest { rating: Some(5) })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let live_page: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", smart_pl.id)))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(live_page.items.len(), 1);
    assert_eq!(live_page.items[0].track.track_ref, "trk_demo_001");

    // Non-live smart playlist (`live: false`) freezes a snapshot at creation time.
    let frozen_pl: MusicPlaylistSummary = client
        .post(srv.url("/api/hub/music/playlists"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreatePlaylistRequest {
            title: "Frozen Snapshot".to_string(),
            kind: MusicPlaylistKind::Smart,
            rules: Some(MusicSmartRules {
                match_all: true,
                rules: vec![
                    MusicSmartRule {
                        field: MusicSmartField::Genre,
                        op: MusicSmartOp::Is,
                        value: "LiveTestGenre".into(),
                    },
                    MusicSmartRule {
                        field: MusicSmartField::Explicit,
                        op: MusicSmartOp::IsFalse,
                        value: String::new(),
                    },
                ],
                limit: Some(50),
                sort: MusicSort::Title,
                dir: SortDir::Asc,
                live: false,
            }),
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(frozen_pl.track_count, 1);
    // Changing another track to LiveTestGenre does NOT alter the frozen snapshot.
    assert_eq!(
        client
            .patch(srv.url("/api/hub/music/tracks/trk_demo_002/info"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "genre": "LiveTestGenre" }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let frozen_page: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", frozen_pl.id)))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(frozen_page.items.len(), 1);
}

// =============================================================================================
// 7. Find Replacement (only broken songs; a source of another song moves only the caller)
// =============================================================================================

#[tokio::test]
async fn track_replace_repairs_broken_songs_and_never_touches_other_users() {
    let srv = spawn_server(true).await;
    let client = http();
    let (alex_cookie, alex) = login(&srv, "alex", "demo").await;
    let (sam_cookie, sam) = login(&srv, "sam", "demo").await;

    // Seed plays, rating, favorite, override, and playlist position on unavailable track trk_demo_042.
    {
        let conn = srv.sqlite();
        let now = now_iso();
        conn.execute(
            "INSERT INTO music_track_user (user_id, track_id, favorite, favorited_at, rating, play_count, skip_count, title_override)
             VALUES (?1, 'trk_demo_042', 1, ?2, 5, 17, 2, 'My Saved Unavailable Song')
             ON CONFLICT(user_id, track_id) DO UPDATE SET
                 favorite = 1, favorited_at = ?2, rating = 5, play_count = 17, skip_count = 2,
                 title_override = 'My Saved Unavailable Song'",
            params![&alex.user.id, &now],
        )
        .unwrap();
    }
    let pl: MusicPlaylistSummary = client
        .post(srv.url("/api/hub/music/playlists"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreatePlaylistRequest {
            title: "Replace Test".to_string(),
            track_refs: vec![
                "trk_demo_001".to_string(),
                "trk_demo_042".to_string(),
                "trk_demo_002".to_string(),
            ],
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let pl_before: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", pl.id)))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let middle_item_id = pl_before.items[1].item_id.clone();

    // Case A: Replace with fresh video_id -> clears unavailable, keeps rating/plays/override/position!
    let replaced: MusicTrack = client
        .post(srv.url("/api/hub/music/tracks/trk_demo_042/replace"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicTrackReplaceRequest {
            video_id: "NewFreshId1".to_string(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(replaced.track_ref, "trk_demo_042");
    assert_eq!(replaced.video_id.as_deref(), Some("NewFreshId1"));
    assert!(!replaced.state.unavailable);
    assert!(replaced.state.favorite);
    assert_eq!(replaced.state.rating, Some(5));
    assert_eq!(replaced.play_count, 17);
    assert_eq!(replaced.title, "My Saved Unavailable Song");

    let pl_mid: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", pl.id)))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pl_mid.items[1].item_id, middle_item_id);
    assert_eq!(pl_mid.items[1].track.track_ref, "trk_demo_042");

    // Once it plays again, nobody can point the shared song at something else.
    let healthy = client
        .post(srv.url("/api/hub/music/tracks/trk_demo_042/replace"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicTrackReplaceRequest {
            video_id: "HijackVid01".to_string(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(healthy.status(), StatusCode::CONFLICT);

    // Case B: the picked source belongs to another song. Alex moves to that song with everything
    // he has; the song itself and Sam's rows on both songs stay as they are.
    let other_tid = {
        let mut conn = srv.sqlite();
        let tx = conn.transaction().unwrap();
        let id = mchub_server::music::store::resolve_or_mint_track(
            &tx,
            &TrackMintInput {
                preferred_id: Some("trk_dup_source_1".to_string()),
                title: "Duplicate Counterpart".to_string(),
                sources: vec![TrackSourceInput {
                    video_id: "DupMergeId1".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(190_000),
                    is_primary: true,
                }],
                ..Default::default()
            },
        )
        .unwrap();
        tx.execute(
            "INSERT INTO music_track_user (user_id, track_id, play_count, skip_count) VALUES (?1, ?2, 9, 1)",
            params![&alex.user.id, &id],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO music_plays (user_id, track_id, played_at, ms_played, completed) VALUES (?1, ?2, ?3, 180000, 1)",
            params![&alex.user.id, &id, now_iso()],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO music_skips (user_id, track_id, skipped_at, ms_played) VALUES (?1, ?2, ?3, 4000)",
            params![&alex.user.id, &id, now_iso()],
        )
        .unwrap();
        for tid in [id.as_str(), "trk_demo_042"] {
            tx.execute(
                "INSERT INTO music_library_tracks (user_id, track_id, added_at) VALUES (?1, ?2, ?3)
                 ON CONFLICT DO NOTHING",
                params![&sam.user.id, tid, now_iso()],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO music_track_user (user_id, track_id, rating, play_count)
                 VALUES (?1, ?2, 3, 4)
                 ON CONFLICT(user_id, track_id) DO UPDATE SET rating = 3, play_count = 4",
                params![&sam.user.id, tid],
            )
            .unwrap();
        }
        tx.execute(
            "UPDATE music_tracks SET unavailable_at = ?1 WHERE id = 'trk_demo_042'",
            params![now_iso()],
        )
        .unwrap();
        tx.commit().unwrap();
        id
    };

    let merged: MusicTrack = client
        .post(srv.url("/api/hub/music/tracks/trk_demo_042/replace"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicTrackReplaceRequest {
            video_id: "DupMergeId1".to_string(),
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(merged.track_ref, other_tid);
    assert_eq!(merged.video_id.as_deref(), Some("DupMergeId1"));
    assert_eq!(
        merged.play_count, 26,
        "play counts of both songs add up for the caller"
    );
    assert_eq!(merged.state.rating, Some(5));
    assert_eq!(merged.title, "My Saved Unavailable Song");

    let pl_after: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", pl.id)))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(pl_after.items[1].item_id, middle_item_id);
    assert_eq!(pl_after.items[1].track.track_ref, other_tid);
    assert!(pl_after.playlist.revision > pl_mid.playlist.revision);
    {
        let conn = srv.sqlite();
        let count = |sql: &str, user: &str, track: &str| -> i64 {
            conn.query_row(sql, params![user, track], |r| r.get(0))
                .unwrap()
        };
        let own = "SELECT COUNT(*) FROM music_track_user WHERE user_id = ?1 AND track_id = ?2";
        assert_eq!(count(own, &alex.user.id, "trk_demo_042"), 0);
        assert_eq!(count(own, &alex.user.id, &other_tid), 1);
        for tid in ["trk_demo_042", other_tid.as_str()] {
            assert_eq!(
                count(
                    "SELECT COUNT(*) FROM music_library_tracks WHERE user_id = ?1 AND track_id = ?2",
                    &sam.user.id,
                    tid
                ),
                1,
                "Sam keeps {tid} in the library"
            );
            assert_eq!(
                count(
                    "SELECT rating * 100 + play_count FROM music_track_user
                     WHERE user_id = ?1 AND track_id = ?2",
                    &sam.user.id,
                    tid
                ),
                304,
                "Sam's rating and plays of {tid} stay"
            );
        }
        let title: String = conn
            .query_row(
                "SELECT title FROM music_tracks WHERE id = ?1",
                params![&other_tid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(title, "Duplicate Counterpart");
    }

    // Isolation: Sam cannot replace a track that is NOT in Sam's library or editable playlists!
    let private_tid = srv
        .state
        .music
        .store
        .resolve_or_mint(&TrackMintInput {
            preferred_id: Some("trk_alex_only_99".to_string()),
            title: "Alex Only Track".to_string(),
            sources: vec![TrackSourceInput {
                video_id: "AlexOnlyV01".to_string(),
                kind: TrackSourceKind::Atv,
                duration_ms: Some(180_000),
                is_primary: true,
            }],
            ..Default::default()
        })
        .unwrap();
    srv.sqlite()
        .execute(
            "UPDATE music_tracks SET unavailable_at = ?1 WHERE id = ?2",
            params![now_iso(), &private_tid],
        )
        .unwrap();
    assert_eq!(
        client
            .put(srv.url(&format!("/api/hub/music/library/tracks/{private_tid}")))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let sam_replace = client
        .post(srv.url(&format!("/api/hub/music/tracks/{private_tid}/replace")))
        .header("Cookie", &sam_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicTrackReplaceRequest {
            video_id: "SamHijack01".to_string(),
        })
        .send()
        .await
        .unwrap();
    assert_eq!(sam_replace.status(), StatusCode::FORBIDDEN);
}

// =============================================================================================
// 8. Background YouTube / YouTube Music playlist importer + URL parser + isolation
// =============================================================================================

#[tokio::test]
async fn playlist_importer_parses_links_runs_background_job_with_progress_and_isolates_users() {
    assert_eq!(
        parse_youtube_playlist_id("https://music.youtube.com/playlist?list=PL1234567890abcdef")
            .unwrap(),
        "PL1234567890abcdef"
    );
    assert_eq!(
        parse_youtube_playlist_id(
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=OLAK5uy_abc12345"
        )
        .unwrap(),
        "OLAK5uy_abc12345"
    );
    assert_eq!(
        parse_youtube_playlist_id("VLPL9876543210").unwrap(),
        "PL9876543210"
    );
    assert!(parse_youtube_playlist_id("https://evil.example/playlist?list=PL12345678").is_err());
    assert!(parse_youtube_playlist_id("WL").is_err());
    assert!(parse_youtube_playlist_id("LL").is_err());

    let srv = spawn_server(true).await;
    let client = http();
    let (alex_cookie, _alex) = login(&srv, "alex", "demo").await;
    let (sam_cookie, sam) = login(&srv, "sam", "demo").await;

    let start_resp = client
        .post(srv.url("/api/hub/music/playlists/import"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&MusicPlaylistImportRequest {
            url_or_id: "https://music.youtube.com/playlist?list=PLdemo_midnight_01".to_string(),
            title: Some("Imported Demo Mix".to_string()),
            folder_id: None,
        })
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status(), StatusCode::ACCEPTED);
    let initial_job: MusicPlaylistImportJob = start_resp.json().await.unwrap();
    assert_eq!(initial_job.source_playlist_id, "PLdemo_midnight_01");
    let target_pid = initial_job
        .playlist_id
        .clone()
        .expect("import job should include created playlist_id");

    // Sam gets 404 on Alex's import job!
    assert_eq!(
        client
            .get(srv.url(&format!(
                "/api/hub/music/playlists/import/{}",
                initial_job.job_id
            )))
            .header("Cookie", &sam_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );

    // Wait briefly for the local demo background job to complete.
    let mut final_job = initial_job.clone();
    for _ in 0..40 {
        final_job = client
            .get(srv.url(&format!(
                "/api/hub/music/playlists/import/{}",
                initial_job.job_id
            )))
            .header("Cookie", &alex_cookie)
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if final_job.status == MusicPlaylistImportStatus::Completed {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(final_job.status, MusicPlaylistImportStatus::Completed);
    assert!(final_job.imported_tracks >= 10);
    assert_eq!(final_job.pages_fetched, 1);

    // List endpoint shows Alex's job and NOT Sam's.
    let alex_jobs: Vec<MusicPlaylistImportJob> = client
        .get(srv.url("/api/hub/music/playlists/imports"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(alex_jobs.iter().any(|j| j.job_id == initial_job.job_id));
    let sam_jobs: Vec<MusicPlaylistImportJob> = client
        .get(srv.url("/api/hub/music/playlists/imports"))
        .header("Cookie", &sam_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(!sam_jobs.iter().any(|j| j.job_id == initial_job.job_id));

    // Imported playlist actually holds the imported tracks with custom title preserved.
    let imported_pl: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{target_pid}")))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(imported_pl.playlist.title, "Imported Demo Mix");
    assert_eq!(imported_pl.items.len(), final_job.imported_tracks as usize);

    // The page /music/playlist/{id} asks for YouTube Music's own playlists at the same address.
    let source_pl: MusicPlaylistPage = client
        .get(srv.url("/api/hub/music/playlists/PLdemo_midnight_01"))
        .header("Cookie", &sam_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(source_pl.playlist.source, MusicPlaylistSource::Ytm);
    assert!(!source_pl.playlist.can_edit);
    assert!(!source_pl.items.is_empty());
    let unknown = client
        .get(srv.url("/api/hub/music/playlists/pl_missing"))
        .header("Cookie", &sam_cookie)
        .send()
        .await
        .unwrap();
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    // Persisted imported playlists in SQLite (surviving restarts outside the in-memory registry)
    // are also surfaced by GET /playlists/imports so the YTM playlist page can detect them.
    {
        let conn = srv.sqlite();
        conn.execute(
            "INSERT INTO music_playlists (
                 id, user_id, kind, title, description, art_url, folder_id, rules_json,
                 source_playlist_id, collaborative, invite_code, revision, created_at, updated_at
             ) VALUES ('pl_persisted_ytm', ?1, 'user', 'Persisted YTM Copy', '', NULL, NULL, NULL,
                       'PLpersisted_prev_01', 0, NULL, 1, '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z')",
            params![&sam.user.id],
        )
        .unwrap();
    }
    let sam_persisted: Vec<MusicPlaylistImportJob> = client
        .get(srv.url("/api/hub/music/playlists/imports"))
        .header("Cookie", &sam_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(sam_persisted.iter().any(|j| {
        j.source_playlist_id == "PLpersisted_prev_01"
            && j.playlist_id.as_deref() == Some("pl_persisted_ytm")
            && j.status == MusicPlaylistImportStatus::Completed
    }));
}

// =============================================================================================
// 9. Prefs privacy defaults, clamping, WS sync, CSRF & input caps
// =============================================================================================

#[tokio::test]
async fn prefs_defaults_clamping_ws_sync_and_input_caps() {
    let srv = spawn_server(true).await;
    let client = http();
    let (alex_cookie, alex) = login(&srv, "alex", "demo").await;
    let (sam_cookie, _sam) = login(&srv, "sam", "demo").await;

    // Missing `share_listening` field in stored prefs_json must decode as `false` (opt-in privacy)!
    {
        let conn = srv.sqlite();
        conn.execute(
            "UPDATE music_prefs SET prefs_json = '{\"crossfade_ms\": 2000}' WHERE user_id = ?1",
            params![&alex.user.id],
        )
        .unwrap();
    }
    let env: MusicPrefsEnvelope = client
        .get(srv.url("/api/hub/music/prefs"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        !env.prefs.share_listening,
        "missing share_listening must default to false"
    );
    assert!(
        env.prefs.add_favorites_to_library,
        "missing add_favorites_to_library must default to true"
    );

    // PUT /prefs clamps out-of-range crossfade_ms and eq_bands, increments revision, broadcasts
    // MusicPrefsSynced ONLY to Alex, AND broadcasts MusicActivityChanged to other online
    // Music-enabled users (Sam, NOT Alex, NOT revoked users).
    let (admin_cookie, admin) = login(&srv, "admin", "admin").await;
    {
        let conn = srv.sqlite();
        conn.execute(
            "UPDATE users SET tube_enabled = 0 WHERE id = ?1",
            params![&admin.user.id],
        )
        .unwrap();
    }
    let mut ws_alex = connect_ws(&srv, &alex_cookie).await;
    let mut ws_sam = connect_ws(&srv, &sam_cookie).await;
    let mut ws_admin = connect_ws(&srv, &admin_cookie).await;
    let _ = drain_ws_events(&mut ws_alex, 80).await;
    let _ = drain_ws_events(&mut ws_sam, 80).await;
    let _ = drain_ws_events(&mut ws_admin, 80).await;

    let wild = MusicPrefs {
        crossfade_ms: 60_000,
        eq_bands: [500, -500, 0, 120, -120, 15, -15, 0, 0, 0],
        share_listening: true,
        ..Default::default()
    };
    let updated: MusicPrefsEnvelope = client
        .put(srv.url("/api/hub/music/prefs"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&wild)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(updated.prefs.crossfade_ms, 12_000);
    assert_eq!(updated.prefs.eq_bands[0], 120);
    assert_eq!(updated.prefs.eq_bands[1], -120);
    assert!(updated.prefs.share_listening);
    assert!(updated.revision > env.revision);

    let ev_alex = drain_ws_events(&mut ws_alex, 250).await;
    let ev_sam = drain_ws_events(&mut ws_sam, 250).await;
    let ev_admin = drain_ws_events(&mut ws_admin, 150).await;
    assert!(ev_alex.iter().any(|e| matches!(
        e,
        WsServerEvent::MusicPrefsSynced { revision, .. } if *revision == updated.revision
    )));
    assert!(
        !ev_alex
            .iter()
            .any(|e| matches!(e, WsServerEvent::MusicActivityChanged)),
        "sender must not receive MusicActivityChanged for own share_listening toggle"
    );
    assert!(!ev_sam
        .iter()
        .any(|e| matches!(e, WsServerEvent::MusicPrefsSynced { .. })));
    assert!(
        ev_sam
            .iter()
            .any(|e| matches!(e, WsServerEvent::MusicActivityChanged)),
        "other online Music-enabled user must receive MusicActivityChanged when share_listening changes"
    );
    assert!(
        !ev_admin
            .iter()
            .any(|e| matches!(e, WsServerEvent::MusicActivityChanged)),
        "user without Music access must not receive MusicActivityChanged"
    );

    // A device names only what it changes, so an old copy of the rest cannot come back with it.
    let partial: MusicPrefsEnvelope = client
        .put(srv.url("/api/hub/music/prefs"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .json(&json!({ "crossfade_ms": 5_000 }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(partial.prefs.crossfade_ms, 5_000);
    assert!(partial.prefs.share_listening);
    assert_eq!(partial.prefs.eq_bands[0], 120);
    drain_ws_events(&mut ws_sam, 100).await;

    // Updating prefs WITHOUT changing share_listening must NOT emit MusicActivityChanged.
    let unchanged_share = MusicPrefs {
        crossfade_ms: 4_000,
        share_listening: true,
        ..Default::default()
    };
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/prefs"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&unchanged_share)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let ev_sam_unchanged = drain_ws_events(&mut ws_sam, 200).await;
    assert!(
        !ev_sam_unchanged
            .iter()
            .any(|e| matches!(e, WsServerEvent::MusicActivityChanged)),
        "unchanged share_listening must not emit MusicActivityChanged"
    );

    // Toggling share_listening off (true -> false) MUST emit MusicActivityChanged to Sam.
    let turned_off = MusicPrefs {
        crossfade_ms: 4_000,
        share_listening: false,
        ..Default::default()
    };
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/prefs"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&turned_off)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let ev_sam_off = drain_ws_events(&mut ws_sam, 250).await;
    assert!(
        ev_sam_off
            .iter()
            .any(|e| matches!(e, WsServerEvent::MusicActivityChanged)),
        "turning share_listening off must notify online Music-enabled peers immediately"
    );

    // Input caps & validation gates
    // 1. Oversized prefs payload -> 413
    let huge = " ".repeat(40_000);
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/prefs"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .header("Content-Type", "application/json")
            .body(format!("{{\"eq_preset\":\"{huge}\"}}"))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::PAYLOAD_TOO_LARGE
    );
    // 2. Rating 0 and 6 -> 400
    for bad_rating in [0u8, 6u8] {
        assert_eq!(
            client
                .put(srv.url("/api/hub/music/tracks/trk_demo_001/rating"))
                .header("Cookie", &alex_cookie)
                .header("Origin", &srv.origin)
                .json(&MusicTrackRatingRequest {
                    rating: Some(bad_rating)
                })
                .send()
                .await
                .unwrap()
                .status(),
            StatusCode::BAD_REQUEST
        );
    }
    // 3. Get Info out-of-range year -> 400
    assert_eq!(
        client
            .patch(srv.url("/api/hub/music/tracks/trk_demo_001/info"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&json!({ "year": 999 }))
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    // 4. Smart playlist with > 50 rules or limit = 0 -> 400
    let too_many_rules = MusicSmartRules {
        match_all: true,
        rules: (0..51)
            .map(|_| MusicSmartRule {
                field: MusicSmartField::Favorite,
                op: MusicSmartOp::IsTrue,
                value: String::new(),
            })
            .collect(),
        limit: Some(10),
        ..Default::default()
    };
    assert_eq!(
        client
            .post(srv.url("/api/hub/music/smart/preview"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&too_many_rules)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        client
            .post(srv.url("/api/hub/music/smart/preview"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&MusicSmartRules {
                limit: Some(0),
                ..Default::default()
            })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::BAD_REQUEST
    );
    // 5. Missing Origin header on mutation -> 403 CSRF rejection!
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/tracks/trk_demo_001/favorite"))
            .header("Cookie", &alex_cookie)
            .json(&MusicTrackFavoriteRequest { favorite: true })
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
}

#[tokio::test]
async fn songs_queue_plays_1000_in_order_and_shuffles_across_5000_song_alphabet() {
    let srv = spawn_server(true).await;
    let (alex_cookie, sess) = login(&srv, "alex", "demo").await;
    let uid = sess.user.id.clone();

    // Seed 5,000 songs evenly across A..Z plus 1 unavailable and 1 explicit track.
    {
        let mut conn = srv.sqlite();
        let tx = conn.transaction().expect("begin tx");
        let ts = "2025-06-01T00:00:00.000Z";
        for i in 0..5_000usize {
            let letter = (b'A' + (i % 26) as u8) as char;
            let lower = letter.to_ascii_lowercase();
            let tid = format!("trk_5k_{i:04}");
            let title = format!("{letter} Song {i:04}");
            let sort_title = format!("{lower} song {i:04}");
            let explicit = i64::from(i == 4_999);
            let unavail: Option<&str> = if i == 0 { Some(ts) } else { None };
            tx.execute(
                "INSERT INTO music_tracks
                 (id, title, sort_title, sort_artist, duration_ms, explicit, year, genre,
                  unavailable_at, created_at, updated_at)
                 VALUES (?1, ?2, ?3, 'bulk artist', 180000, ?4, 2025, 'Bulk', ?5, ?6, ?6)",
                params![tid, title, sort_title, explicit, unavail, ts],
            )
            .expect("insert 5k track");
            tx.execute(
                "INSERT INTO music_library_tracks (user_id, track_id, added_at)
                 VALUES (?1, ?2, ?3)",
                params![uid, tid, ts],
            )
            .expect("insert 5k library row");
            if i == 100 {
                // Hidden song stays in library list & queue (same hidden rule as list).
                tx.execute(
                    "INSERT INTO music_track_user (user_id, track_id, hidden)
                     VALUES (?1, ?2, 1)",
                    params![uid, tid],
                )
                .expect("mark hidden");
            }
            if i % 500 == 1 {
                tx.execute(
                    "INSERT OR REPLACE INTO music_track_user (user_id, track_id, favorite, favorited_at)
                     VALUES (?1, ?2, 1, ?3)",
                    params![uid, tid, ts],
                )
                .expect("mark favorite");
            }
        }
        tx.commit().expect("commit 5k tracks");
    }

    let client = http();

    // 1. Ordered Play: returns 1,000 playable tracks in shown sort order (A..), zero unavailable.
    let ordered: Vec<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs/queue?sort=title&dir=asc"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(ordered.len(), 1_000);
    assert!(ordered.iter().all(|t| !t.state.unavailable));
    assert!(
        ordered[0].title.starts_with('A') || ordered[0].title.starts_with("Afterimage"),
        "expected ordered queue to start at A, got {}",
        ordered[0].title
    );

    // 2. Two independent Shuffles across the 5,000-song library:
    //    both return 1,000 unique songs spanning nearly the entire A-Z alphabet and differ from each other!
    let shuf1: Vec<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs/queue?sort=title&dir=asc&shuffle=1"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let shuf2: Vec<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs/queue?sort=title&dir=asc&shuffle=1"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(shuf1.len(), 1_000);
    assert_eq!(shuf2.len(), 1_000);
    assert!(shuf1.iter().all(|t| !t.state.unavailable));
    let ids1: Vec<&str> = shuf1.iter().map(|t| t.track_ref.as_str()).collect();
    let ids2: Vec<&str> = shuf2.iter().map(|t| t.track_ref.as_str()).collect();
    let unique1: HashSet<&str> = ids1.iter().copied().collect();
    assert_eq!(unique1.len(), 1_000, "shuffle must not duplicate songs");
    assert_ne!(ids1, ids2, "two shuffles over 5,000 songs must differ");
    let first_letters: HashSet<char> = shuf1
        .iter()
        .filter_map(|t| t.title.chars().next().map(|c| c.to_ascii_uppercase()))
        .filter(|c| c.is_ascii_alphabetic())
        .collect();
    assert!(
        first_letters.len() >= 24,
        "shuffle must draw across the whole alphabet, only saw {} letters: {:?}",
        first_letters.len(),
        first_letters
    );

    // 3. Bucket filter respected on Shuffle (only bucket 'M' songs returned).
    let bucket_m: Vec<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs/queue?sort=title&dir=asc&bucket=M&shuffle=1"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(bucket_m.len() >= 190);
    assert!(bucket_m
        .iter()
        .all(|t| music_sort_key(&t.title).starts_with('m')));

    // 4. Explicit preference respected when allow_explicit = false (filters explicit tracks).
    let prefs = MusicPrefs {
        allow_explicit: false,
        ..Default::default()
    };
    assert_eq!(
        client
            .put(srv.url("/api/hub/music/prefs"))
            .header("Cookie", &alex_cookie)
            .header("Origin", &srv.origin)
            .json(&prefs)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::OK
    );
    let clean_z: Vec<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs/queue?q=4999"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    // Only matching track is explicit -> fallback returns that single explicit track so player shows notice.
    assert_eq!(clean_z.len(), 1);
    assert!(clean_z[0].explicit);

    let clean_bulk: Vec<MusicTrack> = client
        .get(srv.url("/api/hub/music/library/songs/queue?genre=Bulk&shuffle=1"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(clean_bulk.len(), 1_000);
    assert!(
        clean_bulk.iter().all(|t| !t.explicit),
        "allow_explicit=false must exclude explicit songs when clean songs exist"
    );
}

#[tokio::test]
async fn many_new_songs_are_saved_from_the_page_and_removed_in_one_step() {
    let srv = spawn_server(false).await;
    let client = http();
    let cookie = {
        // A signed-in user without a media server behind it.
        let conn = srv.sqlite();
        let now = now_iso();
        conn.execute(
            "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES ('u_bulk', 'bulk', 'Bulk', 0, NULL, ?1, ?1)",
            params![&now],
        )
        .unwrap();
        let token = "bulk-test-token";
        conn.execute(
            "INSERT INTO sessions (token_hash, user_id, jf_token_enc, jf_device_id, created_at, expires_at)
             VALUES (?1, 'u_bulk', ?3, 'dev', ?2, '2099-01-01T00:00:00.000Z')",
            params![
                mchub_server::crypto::Crypto::hash_token(token),
                &now,
                srv.state.crypto.encrypt_str("bulk-media-token").unwrap()
            ],
        )
        .unwrap();
        format!("mchub_session={token}")
    };

    // Two hundred songs of a page somebody has just opened.
    let songs: Vec<mchub_youtube::music::RawTrack> = (0..200)
        .map(|i| {
            serde_json::from_value(json!({
                "video_id": format!("PageSong{i:03}"),
                "video_type": "atv",
                "title": format!("Page Song {i}"),
                "artists": [{ "name": "Page Artist" }],
                "thumbnails": [{ "url": "https://lh3.googleusercontent.com/c", "width": 60, "height": 60 }],
            }))
            .unwrap()
        })
        .collect();
    srv.state.tube.cache.note_seen_songs(&songs);
    let created = client
        .post(srv.url("/api/hub/music/playlists"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreatePlaylistRequest {
            title: "From a page".to_string(),
            track_refs: songs.iter().map(|s| format!("yt:{}", s.video_id)).collect(),
            ..Default::default()
        })
        .send()
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let playlist: MusicPlaylistSummary = created.json().await.unwrap();
    assert_eq!(playlist.track_count, 200);

    let page_url = srv.url(&format!(
        "/api/hub/music/playlists/{}?limit=200",
        playlist.id
    ));
    let load = || async {
        client
            .get(&page_url)
            .header("Cookie", &cookie)
            .send()
            .await
            .unwrap()
            .json::<MusicPlaylistPage>()
            .await
            .unwrap()
    };
    let page = load().await;
    assert_eq!(page.items[7].track.title, "Page Song 7");
    assert_eq!(page.items[7].track.artists[0].name, "Page Artist");

    let mut item_ids: Vec<String> = page.items[..150]
        .iter()
        .map(|i| i.item_id.clone())
        .collect();
    item_ids.push("pli_gone".to_string());
    let removed: serde_json::Value = client
        .post(srv.url(&format!(
            "/api/hub/music/playlists/{}/items/remove",
            playlist.id
        )))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&json!({ "item_ids": item_ids }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(removed["removed"], 150);
    assert_eq!(
        removed["revision"].as_i64(),
        Some(page.playlist.revision + 1),
        "one step, one revision"
    );
    assert_eq!(load().await.items.len(), 50);
}

#[tokio::test]
async fn adding_album_includes_songs_already_known_from_another_album_with_right_order() {
    let srv = spawn_server(true).await;
    let client = http();
    let (alex_cookie, alex) = login(&srv, "alex", "demo").await;

    // Fetch demo album alb_09 ("Neon Overpass") from catalogue to learn its real tracks.
    let catalog_alb: MusicAlbumPage = client
        .get(srv.url("/api/hub/music/albums/alb_09"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let expected_len = catalog_alb.tracks.len();
    assert!(
        expected_len >= 4,
        "alb_09 must have at least 4 tracks in demo catalog"
    );
    let shared_same_vid_trk = catalog_alb.tracks[1].clone(); // track #2 (same video_id case)
    let shared_diff_vid_trk = catalog_alb.tracks[2].clone(); // track #3 (different video_id case)

    // Remove alb_09 from local SQLite (as if the hub has not fetched alb_09 yet),
    // and pre-store track #2 under a single (same video_id) and track #3 under a compilation
    // (different video_id, same recording) with Alex's favorites & plays already on them.
    let (prior_single_tid, prior_comp_tid) = {
        let mut conn = srv.sqlite();
        let tx = conn.transaction().unwrap();
        let now = now_iso();
        tx.execute("DELETE FROM music_tracks WHERE album_id = 'alb_09'", [])
            .unwrap();
        tx.execute("DELETE FROM music_albums WHERE id = 'alb_09'", [])
            .unwrap();

        let mut single_in = TrackMintInput::from_track(&shared_same_vid_trk);
        single_in.track_ref = shared_same_vid_trk
            .video_id
            .as_ref()
            .map(|v| format!("yt:{v}"));
        single_in.album = Some(mchub_models::MusicAlbumRef {
            id: Some("alb_prior_single".to_string()),
            name: format!("{} - Single", shared_same_vid_trk.title),
        });
        single_in.album_kind = Some(MusicAlbumKind::Single);
        single_in.disc_no = Some(1);
        single_in.track_no = Some(1);
        let single_tid =
            mchub_server::music::store::resolve_or_mint_track(&tx, &single_in).unwrap();

        let mut comp_in = TrackMintInput::from_track(&shared_diff_vid_trk);
        comp_in.track_ref = Some("yt:CompAltVid9".to_string());
        comp_in.sources = vec![TrackSourceInput {
            video_id: "CompAltVid9".to_string(),
            kind: TrackSourceKind::Atv,
            duration_ms: shared_diff_vid_trk.duration_ms,
            is_primary: true,
        }];
        comp_in.album = Some(mchub_models::MusicAlbumRef {
            id: Some("alb_prior_comp".to_string()),
            name: "Hits Compilation".to_string(),
        });
        comp_in.album_kind = Some(MusicAlbumKind::Compilation);
        comp_in.is_compilation = true;
        comp_in.disc_no = Some(2);
        comp_in.track_no = Some(9);
        let comp_tid = mchub_server::music::store::resolve_or_mint_track(&tx, &comp_in).unwrap();

        for (tid, aid, plays) in [
            (&single_tid, "alb_prior_single", 5i64),
            (&comp_tid, "alb_prior_comp", 9i64),
        ] {
            tx.execute(
                "INSERT OR IGNORE INTO music_library_albums (user_id, album_id, added_at) VALUES (?1, ?2, ?3)",
                params![&alex.user.id, aid, &now],
            )
            .unwrap();
            tx.execute(
                "INSERT OR IGNORE INTO music_library_tracks (user_id, track_id, added_at) VALUES (?1, ?2, ?3)",
                params![&alex.user.id, tid, &now],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO music_track_user (user_id, track_id, favorite, play_count) VALUES (?1, ?2, 1, ?3)",
                params![&alex.user.id, tid, plays],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        (single_tid, comp_tid)
    };

    // Now Alex adds alb_09 to their library.
    let add_resp = client
        .put(srv.url("/api/hub/music/library/albums/alb_09"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(add_resp.status(), StatusCode::OK);
    let added: MusicAlbumPage = add_resp.json().await.unwrap();

    // Every song of alb_09 must be present, in order, with alb_09 as album and the right track_no.
    assert_eq!(
        added.tracks.len(),
        expected_len,
        "adding album must include songs already known from a single or compilation"
    );
    assert!(!added.complete_available);
    assert_eq!(added.album.library_track_count, Some(expected_len as u32));
    for (idx, trk) in added.tracks.iter().enumerate() {
        assert_eq!(
            trk.album.as_ref().and_then(|a| a.id.as_deref()),
            Some("alb_09"),
            "track {} in alb_09 view must show alb_09 as its album",
            idx + 1
        );
        assert_eq!(
            trk.track_no,
            Some((idx + 1) as u16),
            "track {} in alb_09 view must keep alb_09 track number",
            idx + 1
        );
    }

    // Both previously known songs kept their canonical trk_ id, favorite mark, and play counts.
    assert_eq!(added.tracks[1].track_ref, prior_single_tid);
    assert!(added.tracks[1].state.favorite);
    assert_eq!(added.tracks[1].play_count, 5);

    assert_eq!(added.tracks[2].track_ref, prior_comp_tid);
    assert!(added.tracks[2].state.favorite);
    assert_eq!(added.tracks[2].play_count, 9);

    // And the earlier single view STILL shows its own album & track number (1)!
    let single_page: MusicAlbumPage = client
        .get(srv.url("/api/hub/music/library/albums/alb_prior_single"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(single_page.tracks.len(), 1);
    assert_eq!(single_page.tracks[0].track_ref, prior_single_tid);
    assert_eq!(
        single_page.tracks[0]
            .album
            .as_ref()
            .and_then(|a| a.id.as_deref()),
        Some("alb_prior_single")
    );
    assert_eq!(single_page.tracks[0].track_no, Some(1));

    // Removing the single removes it from Library -> Albums without punching a hole in alb_09!
    let del_single = client
        .delete(srv.url("/api/hub/music/library/albums/alb_prior_single"))
        .header("Cookie", &alex_cookie)
        .header("Origin", &srv.origin)
        .send()
        .await
        .unwrap();
    assert_eq!(del_single.status(), StatusCode::OK);
    assert_eq!(
        client
            .get(srv.url("/api/hub/music/library/albums/alb_prior_single"))
            .header("Cookie", &alex_cookie)
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::NOT_FOUND
    );
    let alb_after_single_del: MusicAlbumPage = client
        .get(srv.url("/api/hub/music/library/albums/alb_09"))
        .header("Cookie", &alex_cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(alb_after_single_del.tracks.len(), expected_len);
    assert_eq!(alb_after_single_del.tracks[1].track_ref, prior_single_tid);
}

#[tokio::test]
async fn startup_automatically_repairs_preexisting_duplicate_songs_without_data_loss() {
    // 1. Create a pre-populated SQLite database with duplicate songs before starting AppState.
    let temp = tempfile::tempdir().expect("tempdir");
    let data_dir = temp.path().join("data");
    let dist_dir = temp.path().join("dist");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&dist_dir).unwrap();
    std::fs::write(dist_dir.join("index.html"), "<!doctype html><html></html>").unwrap();

    let db_path = data_dir.join("mchub.sqlite");
    {
        let _db = mchub_server::db::Db::open(&db_path).expect("open db");
        let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA busy_timeout = 5000;")
            .unwrap();
        let now = now_iso();
        conn.execute(
            "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES ('u_rep', 'repuser', 'Rep User', 0, NULL, ?1, ?1)",
            params![&now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_albums (id, title, sort_title, kind, is_compilation, primary_artist, sort_artist, updated_at)
             VALUES ('alb_r1', 'Single Release', 'single release', 'single', 0, 'Neon Tide', 'neon tide', ?1),
                    ('alb_r2', 'Full Album', 'full album', 'album', 0, 'Neon Tide', 'neon tide', ?1)",
            params![&now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_tracks (id, title, sort_title, sort_artist, album_id, disc_no, track_no, duration_ms, explicit, created_at, updated_at)
             VALUES ('trk_dup_1', 'Starlight', 'starlight', 'neon tide', 'alb_r1', 1, 1, 200000, 0, '2026-01-01T00:00:00.000Z', ?1),
                    ('trk_dup_2', 'Starlight (Official Music Video)', 'starlight (official music video)', 'neon tide', 'alb_r2', 1, 3, 201000, 0, '2026-01-02T00:00:00.000Z', ?1)",
            params![&now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_track_artists (track_id, position, artist_id, name, role)
             VALUES ('trk_dup_1', 0, NULL, 'Neon Tide', 'primary'),
                    ('trk_dup_2', 0, NULL, 'Neon Tide', 'primary')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_track_sources (video_id, track_id, kind, duration_ms, is_primary, checked_at)
             VALUES ('StarVid0001', 'trk_dup_1', 'atv', 200000, 1, ?1),
                    ('StarVid0002', 'trk_dup_2', 'omv', 201000, 1, ?1)",
            params![&now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_library_tracks (user_id, track_id, added_at)
             VALUES ('u_rep', 'trk_dup_1', ?1), ('u_rep', 'trk_dup_2', ?1)",
            params![&now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_track_user (user_id, track_id, favorite, rating, play_count)
             VALUES ('u_rep', 'trk_dup_1', 1, NULL, 4), ('u_rep', 'trk_dup_2', 0, 5, 6)",
            [],
        )
        .unwrap();
    }

    // 2. Starting AppState must automatically repair the duplicates on startup.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = Config::default_for_tests(addr, data_dir, dist_dir);
    config.public_origin = Some(format!("http://{addr}"));
    config.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    config.demo_mode = false;
    config.music.enabled = true;

    let _state = AppState::new(config).expect("init AppState with preexisting duplicates");
    let conn = rusqlite::Connection::open(&db_path).expect("open raw sqlite");
    let track_count: i64 = conn
        .query_row("SELECT COUNT(*) FROM music_tracks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(
        track_count, 1,
        "startup repair must merge duplicates into one track"
    );
    let (fav, rating, plays): (i64, Option<i64>, i64) = conn
        .query_row(
            "SELECT favorite, rating, play_count FROM music_track_user WHERE user_id = 'u_rep'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!((fav, rating, plays), (1, Some(5), 10));
}

#[tokio::test]
async fn same_recording_across_playlist_library_and_favorites_shares_one_canonical_song() {
    let srv = spawn_server(false).await;
    let client = http();

    let cookie = {
        let conn = srv.sqlite();
        let now = now_iso();
        conn.execute(
            "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES ('u_dedup', 'dedupuser', 'Dedup User', 0, NULL, ?1, ?1)",
            params![&now],
        )
        .unwrap();
        let token = "dedup-test-token";
        conn.execute(
            "INSERT INTO sessions (token_hash, user_id, jf_token_enc, jf_device_id, created_at, expires_at)
             VALUES (?1, 'u_dedup', ?3, 'dev', ?2, '2099-01-01T00:00:00.000Z')",
            params![
                mchub_server::crypto::Crypto::hash_token(token),
                &now,
                srv.state.crypto.encrypt_str("dedup-media-token").unwrap()
            ],
        )
        .unwrap();
        format!("mchub_session={token}")
    };

    let seen_songs: Vec<mchub_youtube::music::RawTrack> = vec![
        serde_json::from_value(json!({
            "video_id": "SameRecAtv1",
            "video_type": "atv",
            "title": "Echoes in Amber",
            "artists": [{ "id": "UCechoArtist0000000001", "name": "Glass Meridian" }],
            "duration_ms": 214000,
            "explicit": false,
            "thumbnails": [{ "url": "https://lh3.googleusercontent.com/c", "width": 60, "height": 60 }],
        }))
        .unwrap(),
        serde_json::from_value(json!({
            "video_id": "SameRecOmv2",
            "video_type": "omv",
            "title": "Glass Meridian - Echoes in Amber (Official Music Video)",
            "artists": [{ "name": "Glass Meridian - Topic" }],
            "duration_ms": 216000,
            "explicit": false,
            "thumbnails": [{ "url": "https://lh3.googleusercontent.com/c", "width": 60, "height": 60 }],
        }))
        .unwrap(),
        serde_json::from_value(json!({
            "video_id": "SameRecLiv3",
            "video_type": "omv",
            "title": "Echoes in Amber (Live)",
            "artists": [{ "id": "UCechoArtist0000000001", "name": "Glass Meridian" }],
            "duration_ms": 214000,
            "explicit": false,
            "thumbnails": [{ "url": "https://lh3.googleusercontent.com/c", "width": 60, "height": 60 }],
        }))
        .unwrap(),
    ];
    srv.state.tube.cache.note_seen_songs(&seen_songs);

    let created: MusicPlaylistSummary = client
        .post(srv.url("/api/hub/music/playlists"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&MusicCreatePlaylistRequest {
            title: "Dedup Check".to_string(),
            track_refs: vec![
                "yt:SameRecAtv1".to_string(),
                "yt:SameRecOmv2".to_string(),
                "yt:SameRecLiv3".to_string(),
            ],
            ..Default::default()
        })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let page: MusicPlaylistPage = client
        .get(srv.url(&format!("/api/hub/music/playlists/{}", created.id)))
        .header("Cookie", &cookie)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(page.items.len(), 3);
    assert_eq!(
        page.items[0].track.track_ref, page.items[1].track.track_ref,
        "ATV and OMV of the same recording must resolve to one canonical track_ref"
    );
    assert_ne!(
        page.items[0].track.track_ref, page.items[2].track.track_ref,
        "live recording must stay separate"
    );

    let fav_trk: MusicTrack = client
        .put(srv.url("/api/hub/music/tracks/yt:SameRecOmv2/favorite"))
        .header("Cookie", &cookie)
        .header("Origin", &srv.origin)
        .json(&MusicTrackFavoriteRequest { favorite: true })
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(fav_trk.track_ref, page.items[0].track.track_ref);
    assert!(fav_trk.state.favorite);
}
