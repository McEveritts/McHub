use super::*;
use crate::config::Config;
use crate::music::demo as music_demo;
use crate::music::store::{TrackMintInput, TrackSourceInput, TrackSourceKind};
use axum::body::Body;
use axum::http::{header, Request};
use chrono::TimeZone;
use std::sync::Mutex;
use tempfile::TempDir;
use tower::ServiceExt;

struct TestEnv {
    _dir: TempDir,
    db: Db,
    cache: TubeCache,
    crypto: Crypto,
}

impl TestEnv {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
        let cache = TubeCache::open(dir.path()).expect("open cache");
        let crypto = Crypto::from_config(dir.path(), Some("0123456789abcdef0123456789abcdef"))
            .expect("crypto");
        Self {
            _dir: dir,
            db,
            cache,
            crypto,
        }
    }

    fn add_user(&self, id: &str, username: &str, display_name: &str) {
        let conn = self.db.conn().unwrap();
        let now = "2026-01-01T00:00:00.000Z";
        conn.execute(
            "INSERT OR IGNORE INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES (?1, ?2, ?3, 0, NULL, ?4, ?4)",
            params![id, username, display_name, now],
        )
        .unwrap();
    }

    #[allow(clippy::too_many_arguments)]
    fn mint_track(
        &self,
        id: &str,
        vid: &str,
        title: &str,
        artist_id: &str,
        artist_name: &str,
        album_id: &str,
        album_title: &str,
        genre: &str,
        year: u16,
        duration_ms: u64,
        explicit: bool,
    ) {
        let store = store::MusicStore::new(self.db.clone());
        store
            .resolve_or_mint(&TrackMintInput {
                preferred_id: Some(id.to_string()),
                title: title.to_string(),
                artists: vec![MusicArtistRef {
                    id: Some(artist_id.to_string()),
                    name: artist_name.to_string(),
                }],
                album: Some(MusicAlbumRef {
                    id: Some(album_id.to_string()),
                    name: album_title.to_string(),
                }),
                duration_ms: Some(duration_ms),
                explicit,
                year: Some(year),
                genre: Some(genre.to_string()),
                sources: vec![TrackSourceInput {
                    video_id: vid.to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(duration_ms),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .expect("mint track");
    }

    fn record_play(
        &self,
        user_id: &str,
        track_id: &str,
        played_at: &str,
        ms_played: u64,
        completed: bool,
    ) -> i64 {
        self.record_play_with_source(
            user_id,
            track_id,
            played_at,
            ms_played,
            completed,
            Some("album"),
            Some("alb_test"),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn record_play_with_source(
        &self,
        user_id: &str,
        track_id: &str,
        played_at: &str,
        ms_played: u64,
        completed: bool,
        source_kind: Option<&str>,
        source_id: Option<&str>,
    ) -> i64 {
        let conn = self.db.conn().unwrap();
        conn.execute(
            "INSERT INTO music_plays (user_id, track_id, played_at, ms_played, completed, source_kind, source_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                user_id,
                track_id,
                played_at,
                ms_played as i64,
                i64::from(completed),
                source_kind,
                source_id,
            ],
        )
        .unwrap();
        let id = conn.last_insert_rowid();
        if completed || ms_played >= 30_000 {
            conn.execute(
                "INSERT INTO music_track_user (user_id, track_id, play_count, last_played_at)
                 VALUES (?1, ?2, 1, ?3)
                 ON CONFLICT(user_id, track_id) DO UPDATE SET
                     play_count = music_track_user.play_count + 1,
                     last_played_at = MAX(COALESCE(music_track_user.last_played_at, ''), excluded.last_played_at)",
                params![user_id, track_id, played_at],
            )
            .unwrap();
        }
        id
    }

    fn record_skip(
        &self,
        user_id: &str,
        track_id: &str,
        skipped_at: &str,
        ms_played: u64,
        client_play_id: Option<&str>,
    ) {
        let conn = self.db.conn().unwrap();
        conn.execute(
            "INSERT INTO music_skips (user_id, track_id, skipped_at, ms_played, source_kind, source_id, client_play_id)
             VALUES (?1, ?2, ?3, ?4, 'album', 'alb_test', ?5)",
            params![user_id, track_id, skipped_at, ms_played as i64, client_play_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_track_user (user_id, track_id, skip_count)
             VALUES (?1, ?2, 1)
             ON CONFLICT(user_id, track_id) DO UPDATE SET
                 skip_count = music_track_user.skip_count + 1",
            params![user_id, track_id],
        )
        .unwrap();
    }

    fn set_prefs(&self, user_id: &str, prefs: &MusicPrefs) {
        let conn = self.db.conn().unwrap();
        let json = serde_json::to_string(prefs).unwrap();
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        conn.execute(
            "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at)
             VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(user_id) DO UPDATE SET
                 prefs_json = excluded.prefs_json,
                 revision = music_prefs.revision + 1,
                 updated_at = excluded.updated_at",
            params![user_id, json, now],
        )
        .unwrap();
    }

    fn set_track_state(
        &self,
        user_id: &str,
        track_id: &str,
        favorite: bool,
        rating: Option<u8>,
        hidden: bool,
        skip_count: u64,
    ) {
        let conn = self.db.conn().unwrap();
        conn.execute(
            "INSERT INTO music_track_user (user_id, track_id, favorite, rating, hidden, skip_count)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(user_id, track_id) DO UPDATE SET
                 favorite = excluded.favorite,
                 rating = excluded.rating,
                 hidden = excluded.hidden,
                 skip_count = excluded.skip_count",
            params![
                user_id,
                track_id,
                i64::from(favorite),
                rating.map(i64::from),
                i64::from(hidden),
                skip_count as i64,
            ],
        )
        .unwrap();
    }
}

#[derive(Clone, Default)]
struct SpyCall {
    kind: &'static str,
    key: String,
    lane: Option<Lane>,
}

#[derive(Clone)]
struct MockUpstream {
    calls: Arc<Mutex<Vec<SpyCall>>>,
    delay: Duration,
    gate: Option<watch::Receiver<bool>>,
    radio_response: Vec<MusicTrack>,
    artist_tracks: Vec<MusicTrack>,
    artist_related: Vec<MusicItem>,
    artist_pages: HashMap<String, mchub_models::MusicArtistPage>,
    reject_unknown_artists: bool,
    charts_response: Option<MusicChartsPage>,
    moods_response: Option<MusicShelfPage>,
    mood_details: HashMap<String, MusicShelfPage>,
    playlists: HashMap<String, MusicPlaylistPage>,
    search_artists_response: Vec<MusicArtistSummary>,
    throttle_after_artist_calls: Option<usize>,
}

impl MockUpstream {
    fn new(radio_response: Vec<MusicTrack>) -> Self {
        Self {
            calls: Arc::new(Mutex::new(Vec::new())),
            delay: Duration::ZERO,
            gate: None,
            radio_response,
            artist_tracks: Vec::new(),
            artist_related: Vec::new(),
            artist_pages: HashMap::new(),
            reject_unknown_artists: false,
            charts_response: None,
            moods_response: None,
            mood_details: HashMap::new(),
            playlists: HashMap::new(),
            search_artists_response: Vec::new(),
            throttle_after_artist_calls: None,
        }
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }

    fn calls_of(&self, kind: &str) -> Vec<(String, Option<Lane>)> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| c.kind == kind)
            .map(|c| (c.key.clone(), c.lane))
            .collect()
    }

    async fn wait_delay_or_gate(&self) {
        if let Some(mut rx) = self.gate.clone() {
            while !*rx.borrow() {
                if rx.changed().await.is_err() {
                    break;
                }
            }
        }
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
    }

    fn all_background(&self) -> bool {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .all(|c| c.lane == Some(Lane::Background) && !c.kind.is_empty() && !c.key.is_empty())
    }
}

impl PersonalUpstream for MockUpstream {
    async fn radio_tracks(
        &self,
        seed_ref: &str,
        cursor: Option<&str>,
        lane: Lane,
    ) -> ApiResult<MusicRadioPage> {
        self.calls.lock().unwrap().push(SpyCall {
            kind: "radio",
            key: format!("{seed_ref}:{}", cursor.unwrap_or("first")),
            lane: Some(lane),
        });
        self.wait_delay_or_gate().await;
        Ok(MusicRadioPage {
            tracks: self.radio_response.clone(),
            next_cursor: Some("yt_next_1".to_string()),
        })
    }

    async fn artist_page(
        &self,
        artist_id: &str,
        lane: Lane,
    ) -> ApiResult<mchub_models::MusicArtistPage> {
        let artist_call_num = {
            let mut guard = self.calls.lock().unwrap();
            guard.push(SpyCall {
                kind: "artist",
                key: artist_id.to_string(),
                lane: Some(lane),
            });
            guard.iter().filter(|c| c.kind == "artist").count()
        };
        self.wait_delay_or_gate().await;
        if let Some(limit) = self.throttle_after_artist_calls {
            if artist_call_num > limit {
                return Err(ApiError::ServiceUnavailable(
                    "YouTube is rate-limited".into(),
                ));
            }
        }
        if let Some(custom) = self.artist_pages.get(artist_id) {
            return Ok(custom.clone());
        }
        if self.reject_unknown_artists {
            return Err(ApiError::NotFound(format!("Artist {artist_id} not found")));
        }
        let mut shelves = Vec::new();
        if !self.artist_tracks.is_empty() {
            shelves.push(MusicShelf {
                id: "top_songs".into(),
                title: "Top Songs".into(),
                style: MusicShelfStyle::SongRows,
                items: self
                    .artist_tracks
                    .iter()
                    .cloned()
                    .map(MusicItem::Track)
                    .collect(),
                ..Default::default()
            });
        }
        if !self.artist_related.is_empty() {
            shelves.push(MusicShelf {
                id: "similar".into(),
                title: "Similar Artists".into(),
                style: MusicShelfStyle::Cards,
                items: self.artist_related.clone(),
                ..Default::default()
            });
        }
        Ok(mchub_models::MusicArtistPage {
            artist: MusicArtistSummary {
                id: artist_id.to_string(),
                name: format!("Artist {artist_id}"),
                ..Default::default()
            },
            shelves,
            ..Default::default()
        })
    }

    async fn charts_page(
        &self,
        _user_id: &str,
        country: Option<&str>,
        lane: Lane,
    ) -> ApiResult<MusicChartsPage> {
        self.calls.lock().unwrap().push(SpyCall {
            kind: "charts",
            key: country.unwrap_or("default").to_string(),
            lane: Some(lane),
        });
        self.wait_delay_or_gate().await;
        self.charts_response
            .clone()
            .ok_or_else(|| ApiError::NotFound("no charts mock".into()))
    }

    async fn moods_page(&self, lane: Lane) -> ApiResult<MusicShelfPage> {
        self.calls.lock().unwrap().push(SpyCall {
            kind: "moods",
            key: "moods".to_string(),
            lane: Some(lane),
        });
        self.wait_delay_or_gate().await;
        self.moods_response
            .clone()
            .ok_or_else(|| ApiError::NotFound("no moods mock".into()))
    }

    async fn mood_detail_page(&self, token: &str, lane: Lane) -> ApiResult<MusicShelfPage> {
        self.calls.lock().unwrap().push(SpyCall {
            kind: "mood_detail",
            key: token.to_string(),
            lane: Some(lane),
        });
        self.wait_delay_or_gate().await;
        self.mood_details
            .get(token)
            .cloned()
            .ok_or_else(|| ApiError::NotFound(format!("no mood detail {token}")))
    }

    async fn ytm_playlist_page(
        &self,
        playlist_id: &str,
        _cursor: Option<&str>,
        lane: Lane,
    ) -> ApiResult<MusicPlaylistPage> {
        self.calls.lock().unwrap().push(SpyCall {
            kind: "playlist",
            key: playlist_id.to_string(),
            lane: Some(lane),
        });
        self.wait_delay_or_gate().await;
        self.playlists
            .get(playlist_id)
            .cloned()
            .ok_or_else(|| ApiError::NotFound(format!("no playlist {playlist_id}")))
    }

    async fn search_artists(
        &self,
        _user_id: &str,
        query: &str,
        lane: Lane,
    ) -> ApiResult<Vec<MusicArtistSummary>> {
        self.calls.lock().unwrap().push(SpyCall {
            kind: "search_artists",
            key: query.to_string(),
            lane: Some(lane),
        });
        if !self.delay.is_zero() {
            tokio::time::sleep(self.delay).await;
        }
        let needle = query.trim().to_ascii_lowercase();
        Ok(self
            .search_artists_response
            .iter()
            .filter(|a| needle.is_empty() || a.name.to_ascii_lowercase().contains(&needle))
            .cloned()
            .collect())
    }
}

#[allow(clippy::too_many_arguments)]
async fn build_for_you_page(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &MockUpstream,
    user_id: &str,
    demo_mode: bool,
    throttled: bool,
    now: DateTime<Utc>,
) -> ApiResult<MusicForYouPage> {
    let coord = Arc::new(PersonalRefreshCoordinator::new());
    let (_tx, rx) = watch::channel(false);
    let up = Arc::new(upstream.clone());
    let (page, spawned) = for_you_page_with(
        db,
        cache,
        crypto,
        &coord,
        Arc::clone(&up),
        user_id,
        demo_mode,
        move || throttled,
        rx.clone(),
        |_| {},
        |_| {},
        now,
    )
    .await?;
    let (added_m, added_p) = spawned.join_all().await;
    if added_m > 0 || added_p > 0 {
        let (refreshed, _) = for_you_page_with(
            db,
            cache,
            crypto,
            &coord,
            up,
            user_id,
            demo_mode,
            move || throttled,
            rx,
            |_| {},
            |_| {},
            now,
        )
        .await?;
        return Ok(refreshed);
    }
    Ok(page)
}

#[allow(clippy::too_many_arguments)]
async fn build_mix_detail(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &MockUpstream,
    user_id: &str,
    kind: MixKind,
    demo_mode: bool,
    throttled: bool,
    now: DateTime<Utc>,
) -> ApiResult<MusicPlaylistPage> {
    let coord = Arc::new(PersonalRefreshCoordinator::new());
    let (_tx, rx) = watch::channel(false);
    let up = Arc::new(upstream.clone());
    let (page, spawned) = mix_detail_with(
        db,
        cache,
        crypto,
        &coord,
        Arc::clone(&up),
        user_id,
        kind,
        demo_mode,
        move || throttled,
        rx.clone(),
        |_| {},
        |_| {},
        now,
    )
    .await?;
    let (added_m, added_p) = spawned.join_all().await;
    if added_m > 0 || added_p > 0 {
        let (refreshed, _) = mix_detail_with(
            db,
            cache,
            crypto,
            &coord,
            up,
            user_id,
            kind,
            demo_mode,
            move || throttled,
            rx,
            |_| {},
            |_| {},
            now,
        )
        .await?;
        return Ok(refreshed);
    }
    Ok(page)
}

fn fixed_utc(y: i32, m: u32, d: u32, hh: u32, mm: u32, ss: u32) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(y, m, d, hh, mm, ss).unwrap()
}

/// No album of Top Picks comes back in a "More Like" shelf, and no other artist fills one.
fn assert_more_like_is_new(page: &MusicForYouPage) {
    let albums = |items: &[MusicItem]| -> HashSet<String> {
        items
            .iter()
            .filter_map(|i| match i {
                MusicItem::Album(a) => Some(a.id.clone()),
                MusicItem::Track(t) => t.album.as_ref().and_then(|a| a.id.clone()),
                _ => None,
            })
            .collect()
    };
    let top = albums(&page.top_picks);
    for shelf in &page.more_like {
        let repeated: Vec<_> = albums(&shelf.items).intersection(&top).cloned().collect();
        assert!(repeated.is_empty(), "{} repeats {repeated:?}", shelf.title);
        let mut songs_per_artist: HashMap<String, usize> = HashMap::new();
        for item in &shelf.items {
            let MusicItem::Track(t) = item else { continue };
            if let Some(artist) = t.artists.first() {
                *songs_per_artist.entry(artist.name.clone()).or_default() += 1;
            }
        }
        assert!(
            songs_per_artist.values().all(|n| *n <= 2),
            "{} is full of one artist: {songs_per_artist:?}",
            shelf.title
        );
    }
}

#[test]
fn neighbouring_mixes_show_different_covers() {
    let song = |album: &str| MusicTrack {
        album: Some(MusicAlbumRef {
            id: Some(album.into()),
            name: album.into(),
        }),
        art: Some(MusicArt {
            url: format!("https://img.example/{album}.jpg"),
            ..Default::default()
        }),
        ..Default::default()
    };
    let songs = [song("a"), song("a"), song("b")];
    let mut taken = HashSet::new();
    let mut cover =
        |kind, songs: &[MusicTrack]| mix_art(kind, songs, false, &mut taken).unwrap().url;
    assert!(cover(MixKind::Favorites, &songs).ends_with("/a.jpg"));
    assert!(cover(MixKind::HeavyRotation, &songs).ends_with("/b.jpg"));
    // Nothing else left: the first cover again rather than none.
    assert!(cover(MixKind::NewMusic, &songs).ends_with("/a.jpg"));
}

fn seed_small_catalog(env: &TestEnv) {
    let specs = [
        (
            "trk_0001",
            "vidTrack001",
            "Neon Drift",
            "art_a",
            "The Midnight Signal",
            "alb_a1",
            "Coastline",
            "Synthwave",
            2026u16,
            210_000u64,
            false,
        ),
        (
            "trk_0002",
            "vidTrack002",
            "Signal Flare",
            "art_a",
            "The Midnight Signal",
            "alb_a1",
            "Coastline",
            "Synthwave",
            2026,
            200_000,
            false,
        ),
        (
            "trk_0003",
            "vidTrack003",
            "Harbor Rain",
            "art_b",
            "A Quiet Harbor",
            "alb_b1",
            "Still Water",
            "Ambient",
            2025,
            240_000,
            false,
        ),
        (
            "trk_0004",
            "vidTrack004",
            "Lo-Fi Fog",
            "art_b",
            "A Quiet Harbor",
            "alb_b1",
            "Still Water",
            "Lo-Fi",
            2025,
            190_000,
            false,
        ),
        (
            "trk_0005",
            "vidTrack005",
            "Nocturne 9",
            "art_c",
            "Élan Noir",
            "alb_c1",
            "Velvet",
            "Classical",
            2024,
            260_000,
            false,
        ),
        (
            "trk_0006",
            "vidTrack006",
            "Midnight Pulse",
            "art_d",
            "Synth Garden",
            "alb_d1",
            "Afterglow",
            "Synthwave",
            2026,
            180_000,
            false,
        ),
        (
            "trk_0007",
            "vidTrack007",
            "Explicit Heat",
            "art_e",
            "404 Orchestra",
            "alb_e1",
            "Static",
            "Hip-Hop",
            2026,
            195_000,
            true,
        ),
        (
            "trk_0008",
            "vidTrack008",
            "Solar Groove",
            "art_f",
            "Velvet Funk",
            "alb_f1",
            "Daybreak",
            "Funk",
            2026,
            205_000,
            false,
        ),
    ];
    for (id, vid, title, aid, aname, albid, albname, genre, yr, dur, exp) in specs {
        env.mint_track(
            id, vid, title, aid, aname, albid, albname, genre, yr, dur, exp,
        );
    }
}

#[tokio::test]
async fn deterministic_per_user_day_and_week_and_suppresses_hidden_and_skipped() {
    let env = TestEnv::new();
    env.add_user("u_alice", "alice", "Alice");
    seed_small_catalog(&env);

    let day1 = fixed_utc(2026, 12, 22, 14, 0, 0);
    let day1_later = fixed_utc(2026, 12, 22, 21, 30, 0);
    let day2_same_week = fixed_utc(2026, 12, 23, 10, 0, 0);
    let next_week = fixed_utc(2026, 12, 29, 10, 0, 0);

    // Seed rich listening for Alice.
    for d in 1..=6 {
        let ts = format!("2026-12-{:02}T12:00:00.000Z", 15 + d);
        env.record_play("u_alice", "trk_0001", &ts, 210_000, true);
        env.record_play("u_alice", "trk_0002", &ts, 200_000, true);
        env.record_play("u_alice", "trk_0003", &ts, 240_000, true);
    }
    // Mark trk_0002 as hidden!
    env.set_track_state("u_alice", "trk_0002", false, None, true, 0);
    // Record a recent skip (4 seconds, incomplete) on trk_0003 AFTER its Dec 21 play!
    env.record_play(
        "u_alice",
        "trk_0003",
        "2026-12-21T18:00:00.000Z",
        4_000,
        false,
    );
    // Record a dated 5s skip in `music_skips` on trk_0004 (held back within 7d, returns after).
    env.record_skip(
        "u_alice",
        "trk_0004",
        "2026-12-21T19:00:00.000Z",
        5_000,
        Some("skip-trk4-1"),
    );
    // Favorite trk_0001.
    env.set_track_state("u_alice", "trk_0001", true, Some(5), false, 0);

    let upstream = MockUpstream::new(vec![MusicTrack {
        track_ref: "yt:RadioExt001".to_string(),
        video_id: Some("RadioExt001".to_string()),
        title: "Distant Glow".to_string(),
        artists: vec![MusicArtistRef {
            id: Some("art_ext".to_string()),
            name: "External Echo".to_string(),
        }],
        duration_ms: Some(190_000),
        genre: Some("Synthwave".to_string()),
        ..Default::default()
    }]);

    let page_a = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_alice",
        false,
        false,
        day1,
    )
    .await
    .unwrap();
    let page_b = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_alice",
        false,
        false,
        day1_later,
    )
    .await
    .unwrap();

    // Same day -> identical top picks, recently played, heavy rotation, and mix counts.
    assert_eq!(page_a.top_picks, page_b.top_picks);
    assert_eq!(page_a.recently_played, page_b.recently_played);
    assert_eq!(page_a.heavy_rotation, page_b.heavy_rotation);
    assert_eq!(page_a.more_like, page_b.more_like);

    // Favorites Mix is identical on two different days within the same ISO week.
    let fav_d1 = build_mix_detail(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_alice",
        MixKind::Favorites,
        false,
        false,
        day1,
    )
    .await
    .unwrap();
    let fav_d2 = build_mix_detail(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_alice",
        MixKind::Favorites,
        false,
        false,
        day2_same_week,
    )
    .await
    .unwrap();
    let refs_d1: Vec<&str> = fav_d1
        .items
        .iter()
        .map(|i| i.track.track_ref.as_str())
        .collect();
    let refs_d2: Vec<&str> = fav_d2
        .items
        .iter()
        .map(|i| i.track.track_ref.as_str())
        .collect();
    assert_eq!(
        refs_d1, refs_d2,
        "weekly mix must stay deterministic within the same ISO week"
    );

    // Neither hidden trk_0002 nor recently skipped trk_0003 may appear in ANY mix or personal station!
    for kind in ALL_MIX_KINDS {
        let mix = build_mix_detail(
            &env.db,
            &env.cache,
            &env.crypto,
            &upstream,
            "u_alice",
            kind,
            false,
            false,
            day1,
        )
        .await
        .unwrap();
        let ids: Vec<&str> = mix
            .items
            .iter()
            .map(|i| i.track.track_ref.as_str())
            .collect();
        assert!(
            !ids.contains(&"trk_0002"),
            "hidden track leaked into {:?}",
            kind
        );
        assert!(
            !ids.contains(&"trk_0003"),
            "recently skipped track leaked into {:?}",
            kind
        );
        assert!(
            !ids.contains(&"trk_0004"),
            "recently skipped music_skips track leaked into {:?}",
            kind
        );
    }

    let personal_stn = build_station_tracks(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_alice",
        "personal",
        None,
        false,
        day1,
    )
    .await
    .unwrap();
    let stn_ids: Vec<&str> = personal_stn
        .tracks
        .iter()
        .map(|t| t.track_ref.as_str())
        .collect();
    assert!(!stn_ids.contains(&"trk_0002"));
    assert!(!stn_ids.contains(&"trk_0003"));
    assert!(!stn_ids.contains(&"trk_0004"));

    // Once >7 days pass (next_week = Dec 29 10:00Z, skip was Dec 21 18:00Z -> 7d 16h ago),
    // trk_0003 becomes eligible again while hidden trk_0002 stays excluded forever!
    let fav_next_week = build_mix_detail(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_alice",
        MixKind::Favorites,
        false,
        false,
        next_week,
    )
    .await
    .unwrap();
    let nw_ids: Vec<&str> = fav_next_week
        .items
        .iter()
        .map(|i| i.track.track_ref.as_str())
        .collect();
    assert!(
        !nw_ids.contains(&"trk_0002"),
        "hidden track must stay excluded"
    );
    assert!(
        nw_ids.contains(&"trk_0003"),
        "old skip (>7d) should become eligible again"
    );
    // Dated music_skips skip on trk_0004 also expires after 7 days (check personal station / discovery).
    let stn_next_week = build_station_tracks(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_alice",
        "personal",
        None,
        false,
        next_week,
    )
    .await
    .unwrap();
    let stn_nw_ids: Vec<&str> = stn_next_week
        .tracks
        .iter()
        .map(|t| t.track_ref.as_str())
        .collect();
    assert!(
        !stn_nw_ids.contains(&"trk_0002"),
        "hidden track must stay excluded from station"
    );
    assert!(
        stn_nw_ids.contains(&"trk_0004"),
        "dated music_skips track (>7d) should return after skip window"
    );

    // Completing trk_0003 on day1 (after the Dec 21 skip) clears its recent-skip suppression immediately!
    env.record_play(
        "u_alice",
        "trk_0003",
        "2026-12-22T12:00:00.000Z",
        240_000,
        true,
    );
    let fav_after_complete = build_mix_detail(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_alice",
        MixKind::Favorites,
        false,
        false,
        day1,
    )
    .await
    .unwrap();
    assert!(
        fav_after_complete
            .items
            .iter()
            .any(|i| i.track.track_ref == "trk_0003"),
        "completing a track after an earlier skip should restore eligibility"
    );
}

#[tokio::test]
async fn zero_little_and_lots_of_history_behave_sensibly() {
    let env = TestEnv::new();
    env.add_user("u_zero", "zero", "Zero User");
    env.add_user("u_little", "little", "Little User");
    env.add_user("u_lots", "lots", "Power Listener");
    let now = fixed_utc(2026, 12, 22, 16, 0, 0);
    let upstream = MockUpstream::new(Vec::new());

    // 1. Truly empty DB + zero history: must not error, onboarding needed, empty plays/stations still work.
    let empty_for_you = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_zero",
        false,
        false,
        now,
    )
    .await
    .unwrap();
    assert!(empty_for_you.onboarding_needed);
    assert!(empty_for_you.recently_played.is_empty());
    assert!(empty_for_you.heavy_rotation.is_empty());
    assert_eq!(empty_for_you.stations.len(), 1);
    assert_eq!(empty_for_you.stations[0].id, "personal");

    let empty_stn = build_station_tracks(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_zero",
        "personal",
        None,
        false,
        now,
    )
    .await
    .unwrap();
    assert!(empty_stn.tracks.is_empty());
    assert!(empty_stn.next_cursor.is_none());

    // Seed shared catalog now.
    seed_small_catalog(&env);

    // 2. Little history (2 plays).
    env.record_play(
        "u_little",
        "trk_0001",
        "2026-12-22T15:00:00.000Z",
        210_000,
        true,
    );
    env.record_play(
        "u_little",
        "trk_0003",
        "2026-12-21T15:00:00.000Z",
        240_000,
        true,
    );
    let little_fy = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_little",
        false,
        false,
        now,
    )
    .await
    .unwrap();
    assert_eq!(little_fy.recently_played.len(), 2);
    assert!(!little_fy.top_picks.is_empty());
    assert!(little_fy
        .mixes
        .iter()
        .any(|m| m.slug == "favorites" && m.track_count > 0));
    assert!(little_fy
        .mixes
        .iter()
        .any(|m| m.slug == "discovery" && m.track_count > 0));

    // 3. Lots of history (40 plays across tracks & artists).
    let ids = [
        "trk_0001", "trk_0002", "trk_0003", "trk_0004", "trk_0005", "trk_0006",
    ];
    for i in 0..40usize {
        let ts = (now - ChronoDuration::hours((i as i64) * 6 + 1))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        env.record_play("u_lots", ids[i % ids.len()], &ts, 200_000, true);
    }
    let lots_fy = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_lots",
        false,
        false,
        now,
    )
    .await
    .unwrap();
    // Consecutive tracks from the same album (trk_0001+trk_0002 -> alb_a1, trk_0003+trk_0004 -> alb_b1)
    // collapse into single Album cards while standalone tracks remain Track cards.
    assert_eq!(lots_fy.recently_played.len(), 4);
    assert!(matches!(
        &lots_fy.recently_played[0],
        MusicItem::Album(a) if a.id == "alb_a1"
    ));
    assert!(matches!(
        &lots_fy.recently_played[1],
        MusicItem::Album(a) if a.id == "alb_b1"
    ));
    assert!(matches!(
        &lots_fy.recently_played[2],
        MusicItem::Track(t) if t.track_ref == "trk_0005"
    ));
    assert!(matches!(
        &lots_fy.recently_played[3],
        MusicItem::Track(t) if t.track_ref == "trk_0006"
    ));
    assert!(!lots_fy.heavy_rotation.is_empty());
    // All eight albums of this small catalogue can already be in Top Picks.
    assert_more_like_is_new(&lots_fy);
    // With no mood playlists loaded in MockUpstream, the 4 core personal mixes are shown
    // and mood mixes without YTM mood playlists are hidden.
    assert_eq!(lots_fy.mixes.len(), 4);
}

#[tokio::test]
async fn upstream_budget_caps_daily_calls_uses_background_lane_and_stops_when_throttled() {
    let env = TestEnv::new();
    env.add_user("u_budget", "budget", "Budget");
    seed_small_catalog(&env);
    let now = fixed_utc(2026, 12, 22, 12, 0, 0);
    for tid in [
        "trk_0001", "trk_0002", "trk_0003", "trk_0004", "trk_0005", "trk_0006",
    ] {
        env.record_play("u_budget", tid, "2026-12-22T10:00:00.000Z", 200_000, true);
    }

    let spy = MockUpstream::new(vec![MusicTrack {
        track_ref: "yt:MockRad0001".to_string(),
        video_id: Some("MockRad0001".to_string()),
        title: "Mock Radio Song".to_string(),
        artists: vec![MusicArtistRef {
            id: Some("art_mock".to_string()),
            name: "Mock Artist".to_string(),
        }],
        duration_ms: Some(180_000),
        ..Default::default()
    }]);

    // 1. When YouTube is throttled, ZERO upstream calls may be made!
    let _ = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &spy,
        "u_budget",
        false,
        true, // throttled!
        now,
    )
    .await
    .unwrap();
    let _ = build_station_tracks(
        &env.db,
        &env.cache,
        &env.crypto,
        &spy,
        "u_budget",
        "track:trk_0001",
        None,
        true, // throttled!
        now,
    )
    .await
    .unwrap();
    assert_eq!(
        spy.call_count(),
        0,
        "must make ZERO upstream calls when throttled"
    );

    // 2. When NOT throttled, hammer For You and all mixes on the same day: background
    //    personalization calls stay strictly on Lane::Background within daily budget.
    for _ in 0..3 {
        let _ = build_for_you_page(
            &env.db,
            &env.cache,
            &env.crypto,
            &spy,
            "u_budget",
            false,
            false,
            now,
        )
        .await
        .unwrap();
    }
    for kind in ALL_MIX_KINDS {
        let _ = build_mix_detail(
            &env.db,
            &env.cache,
            &env.crypto,
            &spy,
            "u_budget",
            kind,
            false,
            false,
            now,
        )
        .await
        .unwrap();
    }

    let per_user_calls = spy.calls_of("radio").len() + spy.calls_of("artist").len();
    assert!(
        per_user_calls > 0,
        "should make background calls when unthrottled"
    );
    assert!(
        per_user_calls <= MAX_DAILY_UPSTREAM_CALLS_PER_USER as usize,
        "exceeded per-user daily upstream cap: {per_user_calls} > {MAX_DAILY_UPSTREAM_CALLS_PER_USER}"
    );
    assert!(
        spy.calls_of("moods").len() <= 1,
        "moods directory should be shared & cached across requests"
    );
    assert!(
        spy.all_background(),
        "every background personalization call must use Lane::Background"
    );

    // 3. Verify cached radio is NOT stored in mchub.sqlite, only in tube-cache.sqlite (`music_kv_cache`).
    assert!(
        env.cache.count_music_kv(now.timestamp()).unwrap() > 0,
        "cached entries must live in music_kv_cache"
    );
    let conn = env.db.conn().unwrap();
    let minted_mock: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM music_track_sources WHERE video_id = 'MockRad0001'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(minted_mock, 0, "reads must NEVER mint rows in music_tracks");

    // 4. Exhausting User A's daily budget must NOT exhaust User B's daily budget!
    env.add_user("u_budget_b", "budget_b", "Budget B");
    env.record_play(
        "u_budget_b",
        "trk_0008",
        "2026-12-22T11:00:00.000Z",
        205_000,
        true,
    );
    let calls_before_b = spy.call_count();
    let _ = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &spy,
        "u_budget_b",
        false,
        false,
        now,
    )
    .await
    .unwrap();
    assert!(
        spy.call_count() > calls_before_b,
        "User B must have an independent daily upstream budget"
    );

    // 5. Next day refreshes User A's daily budget cleanly.
    let tomorrow = now + ChronoDuration::days(1);
    let calls_before_tomorrow = spy.call_count();
    let _ = build_station_tracks(
        &env.db,
        &env.cache,
        &env.crypto,
        &spy,
        "u_budget",
        "track:trk_0006",
        Some("p1"),
        false,
        tomorrow,
    )
    .await
    .unwrap();
    assert!(
        spy.call_count() > calls_before_tomorrow,
        "daily budget must reset on a new day"
    );
}

#[tokio::test]
async fn two_users_never_influence_each_other_except_in_friends() {
    let env = TestEnv::new();
    env.add_user("u_a", "alice", "Alice");
    env.add_user("u_b", "bob", "Bob");
    seed_small_catalog(&env);
    let now = fixed_utc(2026, 12, 22, 18, 0, 0);

    // Give Alice a baseline history and saved station.
    for i in 0..8 {
        let ts =
            (now - ChronoDuration::hours(i * 5 + 2)).to_rfc3339_opts(SecondsFormat::Millis, true);
        env.record_play("u_a", "trk_0001", &ts, 210_000, true);
        env.record_play("u_a", "trk_0003", &ts, 240_000, true);
    }
    let (_, _) = create_station_sync(
        &env.db,
        &env.crypto,
        "u_a",
        false,
        &MusicCreateStationRequest {
            seed_kind: "artist".into(),
            seed_id: "art_a".into(),
            title: None,
        },
        now,
    )
    .unwrap();

    let upstream = MockUpstream::new(Vec::new());

    let snapshot_alice = || async {
        let fy = build_for_you_page(
            &env.db,
            &env.cache,
            &env.crypto,
            &upstream,
            "u_a",
            false,
            true,
            now,
        )
        .await
        .unwrap();
        let mut mixes = Vec::new();
        for k in ALL_MIX_KINDS {
            mixes.push(
                build_mix_detail(
                    &env.db,
                    &env.cache,
                    &env.crypto,
                    &upstream,
                    "u_a",
                    k,
                    false,
                    true,
                    now,
                )
                .await
                .unwrap(),
            );
        }
        let stn = build_station_tracks(
            &env.db,
            &env.cache,
            &env.crypto,
            &upstream,
            "u_a",
            "personal",
            None,
            true,
            now,
        )
        .await
        .unwrap();
        let conn = env.db.conn().unwrap();
        let hist = get_history_sync(&conn, &env.crypto, "u_a", None, 50, None).unwrap();
        let rep = build_replay_sync(&conn, &env.crypto, "u_a", Some("2026"), 0, now).unwrap();
        (fy, mixes, stn, hist, rep)
    };

    let (fy_before, mixes_before, stn_before, hist_before, rep_before) = snapshot_alice().await;
    assert!(fy_before.friends_listening.is_empty());

    // Now Bob goes wild: plays, favorites, hides Alice's favorite track, skips, creates stations, completes onboarding!
    for i in 0..30 {
        let ts = (now - ChronoDuration::minutes(i * 15 + 3))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        env.record_play("u_b", "trk_0008", &ts, 205_000, true);
    }
    env.set_track_state("u_b", "trk_0001", false, Some(1), true, 12);
    env.set_track_state("u_b", "trk_0008", true, Some(5), false, 0);
    let _ = create_station_sync(
        &env.db,
        &env.crypto,
        "u_b",
        false,
        &MusicCreateStationRequest {
            seed_kind: "track".into(),
            seed_id: "trk_0008".into(),
            title: Some("Bob's Jams".into()),
        },
        now,
    )
    .unwrap();

    let (fy_after, mixes_after, stn_after, hist_after, rep_after) = snapshot_alice().await;

    // Bob has NOT opted in (`share_listening` defaults to false), so `friends_listening`
    // and the Friends Mix remain empty.
    assert!(fy_after.friends_listening.is_empty());
    {
        let conn = env.db.conn().unwrap();
        let friends_mix_empty =
            crate::music::social::load_friends_playlist(&conn, &env.crypto, "u_a")
                .expect("friends mix before opt-in");
        assert!(friends_mix_empty.items.is_empty());
    }

    // EVERY field for Alice must be byte-for-byte identical — Bob has zero influence!
    assert_eq!(fy_before, fy_after);
    assert_eq!(mixes_before, mixes_after);
    assert_eq!(stn_before, stn_after);
    assert_eq!(hist_before, hist_after);
    assert_eq!(rep_before, rep_after);

    // Now record a current play for Bob and opt him in (`share_listening = true`).
    // `friends_listening` and `load_friends_playlist` must populate for Alice while her
    // personal shelves stay untouched.
    let recent_ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    env.record_play("u_b", "trk_0008", &recent_ts, 205_000, true);
    env.set_prefs(
        "u_b",
        &MusicPrefs {
            share_listening: true,
            ..MusicPrefs::default()
        },
    );
    env.db
        .conn()
        .unwrap()
        .execute(
            "UPDATE music_tracks SET art_url = 'https://lh3.googleusercontent.com/cover', explicit = 1
             WHERE id = 'trk_0008'",
            [],
        )
        .unwrap();
    {
        // The page may only load covers from this server, so the address must be a signed one.
        let conn = env.db.conn().unwrap();
        let seen = crate::music::social::load_friends_activity(&conn, &env.crypto, "u_a").unwrap();
        let art = seen[0].track.art.as_ref().expect("cover");
        assert!(crate::tube::is_safe_local_img_url(&art.url), "{}", art.url);
    }
    env.set_prefs(
        "u_a",
        &MusicPrefs {
            allow_explicit: false,
            ..MusicPrefs::default()
        },
    );
    {
        let conn = env.db.conn().unwrap();
        let seen = crate::music::social::load_friends_activity(&conn, &env.crypto, "u_a").unwrap();
        assert!(seen.is_empty(), "explicit songs are off for Alice");
    }
    env.set_prefs("u_a", &MusicPrefs::default());
    env.db
        .conn()
        .unwrap()
        .execute(
            "UPDATE music_tracks SET art_url = NULL, explicit = 0 WHERE id = 'trk_0008'",
            [],
        )
        .unwrap();
    let (fy_opted_in, _, _, _, _) = snapshot_alice().await;
    assert_eq!(fy_opted_in.friends_listening.len(), 1);
    assert_eq!(fy_opted_in.friends_listening[0].user.id, "u_b");
    assert_eq!(fy_opted_in.friends_listening[0].track.track_ref, "trk_0008");
    assert_eq!(fy_opted_in.top_picks, fy_before.top_picks);
    assert_eq!(fy_opted_in.recently_played, fy_before.recently_played);
    assert_eq!(fy_opted_in.heavy_rotation, fy_before.heavy_rotation);
    assert_eq!(fy_opted_in.mixes, fy_before.mixes);
    assert_eq!(fy_opted_in.stations, fy_before.stations);
    assert_eq!(fy_opted_in.more_like, fy_before.more_like);
    {
        let conn = env.db.conn().unwrap();
        let friends_mix_in = crate::music::social::load_friends_playlist(&conn, &env.crypto, "u_a")
            .expect("friends mix after opt-in");
        assert!(friends_mix_in
            .items
            .iter()
            .any(|item| item.track.track_ref == "trk_0008"));
    }

    // Bob opts back out (`share_listening = false`) -> empty again immediately on read.
    env.set_prefs(
        "u_b",
        &MusicPrefs {
            share_listening: false,
            ..MusicPrefs::default()
        },
    );
    let (fy_opted_out, _, _, _, _) = snapshot_alice().await;
    assert!(fy_opted_out.friends_listening.is_empty());
    assert_eq!(fy_before, fy_opted_out);
    {
        let conn = env.db.conn().unwrap();
        let friends_mix_out =
            crate::music::social::load_friends_playlist(&conn, &env.crypto, "u_a")
                .expect("friends mix after opt-out");
        assert!(friends_mix_out.items.is_empty());
    }
}

#[test]
fn replay_handles_timezones_streaks_milestones_and_not_enough_data() {
    let env = TestEnv::new();
    env.add_user("u_tz", "tzuser", "TZ User");
    seed_small_catalog(&env);

    // Play at 2026-12-31T23:30:00Z:
    // - In UTC (0): 2026-12-31 -> belongs to 2026 / 2026-12
    // - In Tokyo (+540 = UTC+9): 2027-01-01 08:30 -> belongs to 2027 / 2027-01!
    env.record_play(
        "u_tz",
        "trk_0001",
        "2026-12-31T23:30:00.000Z",
        210_000,
        true,
    );

    // Play at 2026-01-01T02:00:00Z:
    // - In UTC (0): 2026-01-01 -> belongs to 2026 / 2026-01
    // - In New York (-300 = UTC-5): 2025-12-31 21:00 -> belongs to 2025 / 2025-12!
    env.record_play(
        "u_tz",
        "trk_0003",
        "2026-01-01T02:00:00.000Z",
        240_000,
        true,
    );

    let now = fixed_utc(2027, 1, 1, 10, 0, 0);
    let conn = env.db.conn().unwrap();

    // Check UTC: both plays are in 2026, 0 in 2027, 0 in 2025.
    let rep_utc_2026 = build_replay_sync(&conn, &env.crypto, "u_tz", Some("2026"), 0, now).unwrap();
    assert_eq!(rep_utc_2026.plays, 2);
    // Sparse period (< 5 plays) must report `not_enough_data`!
    assert!(rep_utc_2026
        .milestones
        .iter()
        .any(|m| m.id == "not_enough_data"));

    let rep_utc_2027 = build_replay_sync(&conn, &env.crypto, "u_tz", Some("2027"), 0, now).unwrap();
    assert_eq!(rep_utc_2027.plays, 0);
    assert!(rep_utc_2027
        .milestones
        .iter()
        .any(|m| m.id == "not_enough_data"));

    // Check Tokyo (UTC+9 = +540): Dec 31 23:30Z shifts into 2027-01!
    let rep_tokyo_2027_01 =
        build_replay_sync(&conn, &env.crypto, "u_tz", Some("2027-01"), 540, now).unwrap();
    assert_eq!(rep_tokyo_2027_01.plays, 1);
    assert_eq!(rep_tokyo_2027_01.songs[0].item.track_ref, "trk_0001");
    assert!(rep_tokyo_2027_01
        .available_periods
        .contains(&"2027-01".to_string()));

    // Check New York (UTC-5 = -300): Jan 1 02:00Z shifts into 2025-12!
    let rep_ny_2025_12 =
        build_replay_sync(&conn, &env.crypto, "u_tz", Some("2025-12"), -300, now).unwrap();
    assert_eq!(rep_ny_2025_12.plays, 1);
    assert_eq!(rep_ny_2025_12.songs[0].item.track_ref, "trk_0003");
    assert!(rep_ny_2025_12
        .available_periods
        .contains(&"2025".to_string()));
    assert!(rep_ny_2025_12
        .available_periods
        .contains(&"2025-12".to_string()));

    // Build a 4-day consecutive streak in UTC+9 across midnight boundaries + 26 plays across 5 artists.
    // Plays at 16:00Z on Dec 10, 11, 12, 13 = Dec 11, 12, 13, 14 01:00 JST!
    let tracks_5 = ["trk_0001", "trk_0003", "trk_0005", "trk_0006", "trk_0008"];
    for day_offset in 0..4i64 {
        let ts = format!("2026-12-{:02}T16:00:00.000Z", 10 + day_offset);
        // Same artist (art_a -> trk_0001) on all 4 days for artist streak!
        env.record_play("u_tz", "trk_0001", &ts, 210_000, true);
        for (j, tid) in tracks_5.iter().enumerate() {
            let ts2 = format!(
                "2026-12-{:02}T16:{:02}:00.000Z",
                10 + day_offset,
                10 + j * 5
            );
            env.record_play("u_tz", tid, &ts2, 200_000, true);
        }
    }
    // Add an incomplete 3-second skip that must NOT count toward Replay plays!
    env.record_play("u_tz", "trk_0002", "2026-12-12T17:00:00.000Z", 3_000, false);

    let now_dec14_jst = fixed_utc(2026, 12, 13, 20, 0, 0); // 2026-12-14 05:00 JST
    let rep_jst = build_replay_sync(
        &conn,
        &env.crypto,
        "u_tz",
        Some("2026-12"),
        540,
        now_dec14_jst,
    )
    .unwrap();

    assert_eq!(rep_jst.plays, 24); // 4 days * (1 + 5) plays; Dec 31 23:30Z is in 2027-01 JST, skip excluded!
    assert!(!rep_jst.milestones.iter().any(|m| m.id == "not_enough_data"));
    let longest = rep_jst
        .milestones
        .iter()
        .find(|m| m.id == "streak_longest")
        .expect("longest streak milestone");
    assert!(longest.title.contains("4-Day"), "got {}", longest.title);
    assert!(
        longest.detail.contains("Dec 11–14, 2026") && longest.detail.contains("December 2026"),
        "expected readable JST local dates without raw ISO, got {}",
        longest.detail
    );
    assert!(
        !longest.detail.contains("2026-12-11") && !longest.detail.contains(" to "),
        "raw ISO date range must not appear in streak copy: {}",
        longest.detail
    );
    // Verify date span helper covers same-month, cross-month, cross-year, and single-day cleanly.
    assert_eq!(
        format_readable_date_span(
            NaiveDate::from_ymd_opt(2026, 2, 8).unwrap(),
            NaiveDate::from_ymd_opt(2026, 2, 10).unwrap(),
        ),
        "Feb 8–10, 2026"
    );
    assert_eq!(
        format_readable_date_span(
            NaiveDate::from_ymd_opt(2026, 2, 27).unwrap(),
            NaiveDate::from_ymd_opt(2026, 3, 3).unwrap(),
        ),
        "Feb 27 – Mar 3, 2026"
    );
    assert_eq!(
        format_readable_date_span(
            NaiveDate::from_ymd_opt(2025, 12, 30).unwrap(),
            NaiveDate::from_ymd_opt(2026, 1, 2).unwrap(),
        ),
        "Dec 30, 2025 – Jan 2, 2026"
    );
    assert_eq!(
        format_readable_date_span(
            NaiveDate::from_ymd_opt(2026, 2, 8).unwrap(),
            NaiveDate::from_ymd_opt(2026, 2, 8).unwrap(),
        ),
        "Feb 8, 2026"
    );
    let active = rep_jst
        .milestones
        .iter()
        .find(|m| m.id == "streak_current")
        .expect("active streak milestone");
    assert!(active.title.contains("4-Day"), "got {}", active.title);
    let artist_st = rep_jst
        .milestones
        .iter()
        .find(|m| m.id == "streak_artist")
        .expect("artist streak milestone");
    assert!(artist_st.title.contains("4-Day"), "got {}", artist_st.title);
    assert!(artist_st.detail.contains("The Midnight Signal"));
    // There is no "1 Hour Listened" (`minutes_60`) milestone; ~80 min must NOT emit it.
    assert!(
        !rep_jst
            .milestones
            .iter()
            .any(|m| m.id == "minutes_60" || m.title.contains("1 Hour")),
        "1 Hour Listened milestone must not be emitted: {:?}",
        rep_jst.milestones
    );
    assert!(rep_jst.milestones.iter().any(|m| m.id == "artists_5"));

    // Crossing 5 hours (300+ minutes) unlocks the first time milestone ("5 Hours Listened").
    for k in 0..80i64 {
        let ts = format!(
            "2026-12-13T{:02}:{:02}:00.000Z",
            (k / 60) as u32,
            (k % 60) as u32
        );
        env.record_play("u_tz", "trk_0001", &ts, 210_000, true);
    }
    let rep_jst_5h = build_replay_sync(
        &conn,
        &env.crypto,
        "u_tz",
        Some("2026-12"),
        540,
        now_dec14_jst,
    )
    .unwrap();
    let five_h = rep_jst_5h
        .milestones
        .iter()
        .find(|m| m.id == "minutes_300")
        .expect("5 Hours Listened milestone should unlock at 300+ minutes");
    assert_eq!(five_h.title, "5 Hours Listened");
    assert!(five_h.detail.contains("December 2026"));

    // Invalid period and out-of-range timezone must fail with 400.
    assert!(build_replay_sync(&conn, &env.crypto, "u_tz", Some("2026-13"), 0, now).is_err());
    assert!(build_replay_sync(&conn, &env.crypto, "u_tz", Some("bad"), 0, now).is_err());
    assert!(build_replay_sync(&conn, &env.crypto, "u_tz", Some("2026"), 999, now).is_err());
}

#[test]
fn onboarding_prefills_official_tube_artists_skips_and_never_shows_again() {
    let env = TestEnv::new();
    env.add_user("u_onb", "onb", "New Listener");
    env.add_user("u_skip", "skipper", "Skipper");
    seed_small_catalog(&env);
    let now = fixed_utc(2026, 12, 22, 12, 0, 0);

    // Subscribe u_onb to 3 YouTube channels:
    // 1) UC_OFFICIAL_ARTIST_01 -> marked `Artist` in tube_channel_kinds (MUST be prefilled!)
    // 2) UC_GAMING_CHANNEL_02  -> marked `Other` in tube_channel_kinds (must NOT be prefilled!)
    // 3) UC_UNCHECKED_CH_03    -> not classified yet (must NOT be prefilled!)
    {
        let conn = env.db.conn().unwrap();
        for (cid, cname) in [
            ("UC_OFFICIAL_ARTIST_01", "Starlight Quartet"),
            ("UC_GAMING_CHANNEL_02", "Retro Game Lab"),
            ("UC_UNCHECKED_CH_03", "Mystery Channel"),
        ] {
            conn.execute(
                "INSERT INTO tube_subscriptions (user_id, channel_id, channel_name, verified, notify, created_at)
                 VALUES ('u_onb', ?1, ?2, 1, 0, '2026-12-01T00:00:00Z')",
                params![cid, cname],
            )
            .unwrap();
        }
    }
    env.cache
        .record_channel_kind(
            "UC_OFFICIAL_ARTIST_01",
            TubeImportKind::Artist,
            now.timestamp(),
        )
        .unwrap();
    env.cache
        .record_channel_kind(
            "UC_GAMING_CHANNEL_02",
            TubeImportKind::Other,
            now.timestamp(),
        )
        .unwrap();

    let conn = env.db.conn().unwrap();
    let resp = onboarding_artists_sync(&conn, &env.cache, &env.crypto, "u_onb", false).unwrap();
    assert!(!resp.already_done);
    let prefilled: Vec<&MusicOnboardingArtist> = resp
        .candidates
        .iter()
        .filter(|c| c.from_tube_subscription)
        .collect();
    assert_eq!(prefilled.len(), 1);
    assert_eq!(prefilled[0].artist.id, "UC_OFFICIAL_ARTIST_01");
    assert_eq!(prefilled[0].artist.name, "Starlight Quartet");
    assert!(prefilled[0].preselected);
    assert!(!resp
        .candidates
        .iter()
        .any(|c| c.artist.id == "UC_GAMING_CHANNEL_02"));
    assert!(!resp
        .candidates
        .iter()
        .any(|c| c.artist.id == "UC_UNCHECKED_CH_03"));

    // Submit onboarding selecting the Tube official artist + a catalog artist.
    let outcome = submit_onboarding_sync(
        &env.db,
        &env.cache,
        &env.crypto,
        "u_onb",
        false,
        &MusicOnboardingSubmitRequest {
            artist_ids: vec!["UC_OFFICIAL_ARTIST_01".into(), "art_a".into()],
            skipped: false,
        },
        now,
    )
    .unwrap();
    assert!(outcome.response.already_done);
    assert!(outcome.library_revision.is_some());

    // Verify artist was materialized in music_artists, added to library & favorited, and onboarding stays done.
    let after = onboarding_artists_sync(&conn, &env.cache, &env.crypto, "u_onb", false).unwrap();
    assert!(after.already_done);
    let picked = after
        .candidates
        .iter()
        .find(|c| c.artist.id == "UC_OFFICIAL_ARTIST_01")
        .expect("picked artist present");
    assert!(picked.artist.in_library);
    assert!(picked.artist.favorite);

    // Skipping onboarding marks `onboarding_done = true` without adding any artists.
    let skip_out = submit_onboarding_sync(
        &env.db,
        &env.cache,
        &env.crypto,
        "u_skip",
        false,
        &MusicOnboardingSubmitRequest {
            artist_ids: vec!["art_a".into()], // ignored when skipped = true
            skipped: true,
        },
        now,
    )
    .unwrap();
    assert!(skip_out.response.already_done);
    assert!(skip_out.library_revision.is_none());
    let skip_lib_cnt: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM music_library_artists WHERE user_id = 'u_skip'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(skip_lib_cnt, 0);
}

#[test]
fn history_search_finds_songs_from_long_ago() {
    let env = TestEnv::new();
    env.add_user("u_long", "long", "Long Listener");
    seed_small_catalog(&env);
    let old = env.record_play(
        "u_long",
        "trk_0003",
        "2026-01-01T10:00:00.000Z",
        240_000,
        true,
    );
    let start = Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0).unwrap();
    for i in 0..2_500 {
        let at =
            (start + ChronoDuration::minutes(4 * i)).to_rfc3339_opts(SecondsFormat::Millis, true);
        env.record_play("u_long", "trk_0001", &at, 210_000, true);
    }
    let conn = env.db.conn().unwrap();
    let title: String = conn
        .query_row(
            "SELECT title FROM music_tracks WHERE id = 'trk_0003'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let found = get_history_sync(&conn, &env.crypto, "u_long", None, 50, Some(&title)).unwrap();
    assert_eq!(found.items.len(), 1);
    assert_eq!(found.items[0].id, old);
    assert!(found.next_cursor.is_none());
}

#[test]
fn history_pagination_delete_one_and_clear_enforce_user_ownership() {
    let env = TestEnv::new();
    env.add_user("u_1", "one", "User One");
    env.add_user("u_2", "two", "User Two");
    seed_small_catalog(&env);

    let id1 = env.record_play("u_1", "trk_0001", "2026-12-20T10:00:00.000Z", 210_000, true);
    let id2 = env.record_play("u_1", "trk_0003", "2026-12-21T10:00:00.000Z", 240_000, true);
    let id3 = env.record_play("u_1", "trk_0005", "2026-12-22T10:00:00.000Z", 260_000, true);
    env.set_track_state("u_1", "trk_0001", true, Some(5), false, 0);
    let other_id = env.record_play("u_2", "trk_0006", "2026-12-22T11:00:00.000Z", 180_000, true);

    let conn = env.db.conn().unwrap();
    let page1 = get_history_sync(&conn, &env.crypto, "u_1", None, 2, None).unwrap();
    assert_eq!(page1.items.len(), 2);
    assert_eq!(page1.items[0].id, id3);
    assert_eq!(page1.items[1].id, id2);
    assert!(page1.next_cursor.is_some());

    let page2 = get_history_sync(
        &conn,
        &env.crypto,
        "u_1",
        page1.next_cursor.as_deref(),
        2,
        None,
    )
    .unwrap();
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.items[0].id, id1);
    assert!(page2.next_cursor.is_none());

    // Search filter `q` matches artist/title cleanly.
    let filtered = get_history_sync(&conn, &env.crypto, "u_1", None, 10, Some("harbor")).unwrap();
    assert_eq!(filtered.items.len(), 1);
    assert_eq!(filtered.items[0].id, id2);

    // User 1 CANNOT delete User 2's history entry.
    assert!(delete_history_item_sync(&env.db, "u_1", other_id).is_err());

    // Delete one entry for User 1.
    delete_history_item_sync(&env.db, "u_1", id2).unwrap();
    let after_one = get_history_sync(&conn, &env.crypto, "u_1", None, 10, None).unwrap();
    assert_eq!(after_one.items.len(), 2);
    assert!(!after_one.items.iter().any(|e| e.id == id2));

    // Clear all history for User 1: preserves favorite/rating, does NOT touch User 2!
    let cleared = clear_history_sync(&env.db, "u_1").unwrap();
    assert_eq!(cleared.0, 2);
    let after_clear = get_history_sync(&conn, &env.crypto, "u_1", None, 10, None).unwrap();
    assert!(after_clear.items.is_empty());

    let u2_hist = get_history_sync(&conn, &env.crypto, "u_2", None, 10, None).unwrap();
    assert_eq!(u2_hist.items.len(), 1);
    assert_eq!(u2_hist.items[0].id, other_id);

    let (fav, rating): (i64, Option<i64>) = conn
        .query_row(
            "SELECT favorite, rating FROM music_track_user WHERE user_id = 'u_1' AND track_id = 'trk_0001'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(fav, 1, "clear history must preserve favorites");
    assert_eq!(rating, Some(5), "clear history must preserve ratings");
}

#[tokio::test]
async fn stations_crud_and_endless_pagination_enforce_ownership_and_explicit_pref() {
    let env = TestEnv::new();
    env.add_user("u_st1", "st1", "Alex Rivera");
    env.add_user("u_st2", "st2", "Sam Chen");
    seed_small_catalog(&env);
    let now = fixed_utc(2026, 12, 22, 12, 0, 0);

    // Disable explicit content for u_st1!
    {
        let conn = env.db.conn().unwrap();
        let prefs = MusicPrefs {
            allow_explicit: false,
            ..Default::default()
        };
        conn.execute(
            "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at)
             VALUES ('u_st1', ?1, 1, '2026-12-22T00:00:00Z')",
            params![serde_json::to_string(&prefs).unwrap()],
        )
        .unwrap();
    }

    // Create artist and track stations.
    let (created, art_stn) = create_station_sync(
        &env.db,
        &env.crypto,
        "u_st1",
        false,
        &MusicCreateStationRequest {
            seed_kind: "artist".into(),
            seed_id: "art_a".into(),
            title: None,
        },
        now,
    )
    .unwrap();
    assert!(created);
    assert_eq!(art_stn.title, "The Midnight Signal Station");

    // Creating the same seed again deduplicates cleanly.
    let (created_again, same_stn) = create_station_sync(
        &env.db,
        &env.crypto,
        "u_st1",
        false,
        &MusicCreateStationRequest {
            seed_kind: "artist".into(),
            seed_id: "art_a".into(),
            title: None,
        },
        now,
    )
    .unwrap();
    assert!(!created_again);
    assert_eq!(same_stn.id, art_stn.id);

    // Personal station cannot be deleted; other user cannot delete u_st1's station.
    assert!(delete_station_sync(&env.db, "u_st1", "personal").is_err());
    assert!(delete_station_sync(&env.db, "u_st2", &art_stn.id).is_err());

    // Endless pagination: page 0 -> page 1 -> page 2, never emitting explicit trk_0007!
    let upstream = MockUpstream::new(Vec::new());
    let mut cursor: Option<String> = None;
    for page_idx in 0..3 {
        let page = build_station_tracks(
            &env.db,
            &env.cache,
            &env.crypto,
            &upstream,
            "u_st1",
            &art_stn.id,
            cursor.as_deref(),
            true,
            now,
        )
        .await
        .unwrap();
        assert!(!page.tracks.is_empty(), "page {page_idx} must have tracks");
        assert!(
            page.tracks.iter().all(|t| !t.explicit),
            "allow_explicit=false must filter explicit tracks on page {page_idx}"
        );
        assert!(page.next_cursor.is_some(), "station must stay endless");
        cursor = page.next_cursor;
    }

    // Delete station succeeds for owner and subsequent tracks call returns 404.
    delete_station_sync(&env.db, "u_st1", &art_stn.id).unwrap();
    assert!(build_station_tracks(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_st1",
        &art_stn.id,
        None,
        true,
        now,
    )
    .await
    .is_err());
}

#[tokio::test]
async fn real_personal_routes_work_end_to_end_over_seeded_demo_database() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let dist_dir = dir.path().join("dist");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&dist_dir).unwrap();
    std::fs::write(dist_dir.join("index.html"), "<html></html>").unwrap();

    let mut cfg = Config::default_for_tests("127.0.0.1:0".parse().unwrap(), data_dir, dist_dir);
    cfg.public_origin = Some("http://127.0.0.1".to_string());
    cfg.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    cfg.demo_mode = true;
    cfg.music.enabled = true;

    let state = AppState::new(cfg).unwrap();
    // Ensure demo DB is seeded (AppState::new seeds it when demo_mode=true).
    music_demo::seed_demo_music_db(&state.db).unwrap();
    let app = crate::build_router(Arc::clone(&state));

    // Login as `sam` (whose demo onboarding_done is false).
    let login_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/hub/auth/login")
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::ORIGIN, "http://127.0.0.1")
                .body(Body::from(r#"{"username":"sam","password":"demo"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(login_resp.status(), StatusCode::OK);
    let cookie = login_resp
        .headers()
        .get_all(header::SET_COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .filter_map(|s| s.split(';').next())
        .find(|s| s.starts_with("mchub_session="))
        .unwrap()
        .to_string();

    // 1. GET /api/hub/music/for-you (real personal code against demo SQLite + catalog seams!).
    // Deserializes directly into `MusicForYouPage` to guard `MusicItem` wire round-trips.
    let fy_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/for-you")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fy_resp.status(), StatusCode::OK);
    let fy_bytes = axum::body::to_bytes(fy_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let fy: MusicForYouPage = serde_json::from_slice(&fy_bytes).unwrap();
    assert!(
        fy.onboarding_needed,
        "sam starts with onboarding_done=false"
    );
    assert!(!fy.top_picks.is_empty());
    assert!(!fy.recently_played.is_empty());
    assert!(!fy.heavy_rotation.is_empty());
    assert!(
        fy.mixes.len() >= 4,
        "first non-blocking /for-you immediately returns core personal mixes"
    );
    // Wait briefly for the single-flight background demo mood refresh task to finish, then
    // verify the next /for-you immediately returns all 8 mixes from the warm shared cache!
    for _ in 0..100 {
        if !state.music.personal.is_mood_refresh_active() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let fy2_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/for-you")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(fy2_resp.status(), StatusCode::OK);
    let fy2_bytes = axum::body::to_bytes(fy2_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let fy2: MusicForYouPage = serde_json::from_slice(&fy2_bytes).unwrap();
    assert_eq!(fy2.mixes.len(), ALL_MIX_KINDS.len());
    assert!(fy.stations.iter().any(|s| s.id == "personal"));
    assert!(!fy.more_like.is_empty());
    // Demo users demo-alex and demo-admin are seeded with share_listening=true.
    assert!(
        !fy.friends_listening.is_empty(),
        "opted-in demo friends should appear in friends_listening"
    );
    assert!(
        fy.friends_listening.iter().all(|a| a.user.id != "demo-sam"),
        "viewer must never appear in their own friends_listening"
    );

    // 1b. GET /api/hub/music/mixes/friends delegates to social::load_friends_playlist.
    let friends_mix_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/mixes/friends")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(friends_mix_resp.status(), StatusCode::OK);
    let fm_bytes = axum::body::to_bytes(friends_mix_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let fm: MusicPlaylistPage = serde_json::from_slice(&fm_bytes).unwrap();
    assert_eq!(fm.playlist.id, "mix:friends");
    assert!(!fm.items.is_empty());

    // 2. GET /api/hub/music/mixes/new_music & 404 on unknown slug.
    let mix_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/mixes/new_music")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(mix_resp.status(), StatusCode::OK);
    let mix_bytes = axum::body::to_bytes(mix_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let mix: MusicPlaylistPage = serde_json::from_slice(&mix_bytes).unwrap();
    assert!(!mix.items.is_empty());
    assert_eq!(mix.playlist.title, "New Music Mix");

    let bad_mix = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/mixes/does_not_exist")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_mix.status(), StatusCode::NOT_FOUND);

    // 3. POST /api/hub/music/stations -> GET tracks -> DELETE station.
    let create_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/hub/music/stations")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"seed_kind":"artist","seed_id":"art_elan_noir"}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(create_resp.status(), StatusCode::CREATED);
    let stn_bytes = axum::body::to_bytes(create_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let stn: MusicStation = serde_json::from_slice(&stn_bytes).unwrap();

    let tracks_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/api/hub/music/stations/{}/tracks", stn.id))
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(tracks_resp.status(), StatusCode::OK);
    let trk_bytes = axum::body::to_bytes(tracks_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let radio_page: MusicRadioPage = serde_json::from_slice(&trk_bytes).unwrap();
    assert!(!radio_page.tracks.is_empty());
    assert!(radio_page.next_cursor.is_some());

    let del_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/hub/music/stations/{}", stn.id))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_resp.status(), StatusCode::OK);

    // 4. GET /api/hub/music/replay with tz_offset_min.
    let rep_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/replay?tz_offset_min=-300")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(rep_resp.status(), StatusCode::OK);
    let rep_bytes = axum::body::to_bytes(rep_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let replay: MusicReplay = serde_json::from_slice(&rep_bytes).unwrap();
    assert!(replay.plays > 0);
    assert!(!replay.songs.is_empty());
    assert!(!replay.albums.is_empty());
    assert!(!replay.artists.is_empty());

    // 5. POST /api/hub/music/onboarding -> flips onboarding_needed to false!
    let onb_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/hub/music/onboarding")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(
                    r#"{"artist_ids":["art_midnight_signal"],"skipped":false}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(onb_resp.status(), StatusCode::OK);
    let onb_bytes = axum::body::to_bytes(onb_resp.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let onb: MusicOnboardingArtistsResponse = serde_json::from_slice(&onb_bytes).unwrap();
    assert!(onb.already_done);

    // Verify For You now has onboarding_needed == false!
    let fy2_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/for-you")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let fy2_bytes = axum::body::to_bytes(fy2_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let fy2: MusicForYouPage = serde_json::from_slice(&fy2_bytes).unwrap();
    assert!(!fy2.onboarding_needed);

    // 6. GET /history -> DELETE /history/{id} -> DELETE /history.
    let h_resp = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/history?limit=10")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(h_resp.status(), StatusCode::OK);
    let h_bytes = axum::body::to_bytes(h_resp.into_body(), 2 * 1024 * 1024)
        .await
        .unwrap();
    let hist: MusicPlayHistoryPage = serde_json::from_slice(&h_bytes).unwrap();
    assert_eq!(hist.items.len(), 10);
    assert!(hist.next_cursor.is_some());
    let first_id = hist.items[0].id;

    let del_h1 = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri(format!("/api/hub/music/history/{first_id}"))
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(del_h1.status(), StatusCode::OK);

    let clear_h = app
        .clone()
        .oneshot(
            Request::builder()
                .method("DELETE")
                .uri("/api/hub/music/history")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "http://127.0.0.1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(clear_h.status(), StatusCode::OK);

    let h_after = app
        .oneshot(
            Request::builder()
                .uri("/api/hub/music/history")
                .header(header::COOKIE, &cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let ha_bytes = axum::body::to_bytes(h_after.into_body(), 1024 * 1024)
        .await
        .unwrap();
    let hist_after: MusicPlayHistoryPage = serde_json::from_slice(&ha_bytes).unwrap();
    assert!(hist_after.items.is_empty());
}

#[tokio::test]
async fn non_demo_mode_runs_real_personal_routes_and_enforces_csrf_origin() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("data");
    let dist_dir = dir.path().join("dist");
    std::fs::create_dir_all(&data_dir).unwrap();
    std::fs::create_dir_all(&dist_dir).unwrap();
    std::fs::write(dist_dir.join("index.html"), "<html></html>").unwrap();

    let mut cfg = Config::default_for_tests("127.0.0.1:0".parse().unwrap(), data_dir, dist_dir);
    cfg.public_origin = Some("http://127.0.0.1".to_string());
    cfg.session_secret = Some("0123456789abcdef0123456789abcdef".to_string());
    cfg.demo_mode = false;
    cfg.music.enabled = true;

    let state = AppState::new(cfg).unwrap();
    // Seed a real user & session directly into SQLite (no Jellyfin required).
    let now_s = "2026-12-22T12:00:00.000Z";
    let exp_s = "2099-01-01T00:00:00.000Z";
    let raw_token = "live-test-session-token-personal";
    let token_hash = Crypto::hash_token(raw_token);
    {
        let conn = state.db.conn().unwrap();
        conn.execute(
            "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES ('u_live', 'liveuser', 'Live Listener', 0, NULL, ?1, ?1)",
            params![now_s],
        )
        .unwrap();
        let enc = state.crypto.encrypt_str("jf-dummy-token").unwrap();
        conn.execute(
            "INSERT INTO sessions (token_hash, user_id, jf_token_enc, jf_device_id, expires_at, created_at, last_seen_at)
             VALUES (?1, 'u_live', ?2, 'dev_live', ?3, ?4, ?4)",
            params![&token_hash, enc, exp_s, now_s],
        )
        .unwrap();
    }
    let app = crate::build_router(Arc::clone(&state));
    let cookie = format!("mchub_session={raw_token}");

    // Every personal GET route works with 200 OK in non-demo mode (never 501), even when catalog stubs return 501!
    for path in [
        "/api/hub/music/for-you",
        "/api/hub/music/mixes/favorites",
        "/api/hub/music/stations",
        "/api/hub/music/stations/personal/tracks",
        "/api/hub/music/history",
        "/api/hub/music/replay",
        "/api/hub/music/onboarding/artists",
    ] {
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(path)
                    .header(header::COOKIE, &cookie)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::OK,
            "{path} must return 200 OK in non-demo mode"
        );
    }

    // Cross-origin CSRF protection must reject POST /onboarding without matching Origin!
    let bad_csrf = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/hub/music/onboarding")
                .header(header::COOKIE, &cookie)
                .header(header::ORIGIN, "https://evil.example")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"artist_ids":[],"skipped":true}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(bad_csrf.status(), StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn skip_window_holds_back_then_releases_after_seven_days_and_never_blocks_favorites() {
    let env = TestEnv::new();
    env.add_user("u_skip", "skipper", "Skipper");
    seed_small_catalog(&env);

    let skip_time = fixed_utc(2026, 12, 10, 12, 0, 0);
    let skip_iso = skip_time.to_rfc3339_opts(SecondsFormat::Millis, true);
    let during_window_early = skip_time + ChronoDuration::hours(2);
    let during_window_edge =
        skip_time + ChronoDuration::days(RECENT_SKIP_WINDOW_DAYS) - ChronoDuration::minutes(5);
    let after_window =
        skip_time + ChronoDuration::days(RECENT_SKIP_WINDOW_DAYS) + ChronoDuration::minutes(5);

    // Give the user listening history on trk_0001 (favorite), trk_0003 (control), and trk_0004 (skipped).
    for d in 1..=4 {
        let ts = (skip_time - ChronoDuration::days(d)).to_rfc3339_opts(SecondsFormat::Millis, true);
        env.record_play("u_skip", "trk_0001", &ts, 210_000, true);
        env.record_play("u_skip", "trk_0003", &ts, 240_000, true);
        env.record_play("u_skip", "trk_0004", &ts, 190_000, true);
    }
    // Favorite trk_0001, then skip BOTH trk_0001 and trk_0004 at 5 seconds!
    env.set_track_state("u_skip", "trk_0001", true, Some(5), false, 0);
    env.record_skip("u_skip", "trk_0001", &skip_iso, 5_000, Some("skip-fav-1"));
    env.record_skip("u_skip", "trk_0004", &skip_iso, 5_000, Some("skip-norm-1"));

    let upstream = MockUpstream::new(Vec::new());

    // 1. Inside the 7-day window (2 hours later and 6d 23h 55m later):
    //    - Non-favorite trk_0004 is held back everywhere.
    //    - Favorited trk_0001 is NEVER held back.
    for check_now in [during_window_early, during_window_edge] {
        for kind in ALL_MIX_KINDS {
            let mix = build_mix_detail(
                &env.db,
                &env.cache,
                &env.crypto,
                &upstream,
                "u_skip",
                kind,
                false,
                false,
                check_now,
            )
            .await
            .unwrap();
            let ids: Vec<&str> = mix
                .items
                .iter()
                .map(|i| i.track.track_ref.as_str())
                .collect();
            assert!(
                !ids.contains(&"trk_0004"),
                "skipped non-favorite track must be held back during window in {kind:?}"
            );
        }
        let fav_mix = build_mix_detail(
            &env.db,
            &env.cache,
            &env.crypto,
            &upstream,
            "u_skip",
            MixKind::Favorites,
            false,
            false,
            check_now,
        )
        .await
        .unwrap();
        assert!(
            fav_mix
                .items
                .iter()
                .any(|i| i.track.track_ref == "trk_0001"),
            "favorited track must NEVER be held back even after a 5s skip"
        );
        let stn = build_station_tracks(
            &env.db,
            &env.cache,
            &env.crypto,
            &upstream,
            "u_skip",
            "personal",
            None,
            false,
            check_now,
        )
        .await
        .unwrap();
        assert!(!stn.tracks.iter().any(|t| t.track_ref == "trk_0004"));
        assert!(stn.tracks.iter().any(|t| t.track_ref == "trk_0001"));
    }

    // 2. Move clock past 7 days (no sleeping): trk_0004 is allowed again, while its old skip
    //    gently lowers its affinity relative to unskipped twin trk_0003 without blocking it.
    let fav_after = build_mix_detail(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_skip",
        MixKind::Favorites,
        false,
        false,
        after_window,
    )
    .await
    .unwrap();
    assert!(
        fav_after
            .items
            .iter()
            .any(|i| i.track.track_ref == "trk_0004"),
        "5s skipped track must return once the 7-day window has passed"
    );
    {
        let conn = env.db.conn().unwrap();
        let profile_after = load_user_profile(&conn, &env.crypto, "u_skip", after_window).unwrap();
        assert!(!profile_after.recently_skipped.contains("trk_0004"));
        let aff_control = profile_after
            .track_affinity
            .get("trk_0003")
            .copied()
            .unwrap_or(0);
        let aff_old_skip = profile_after
            .track_affinity
            .get("trk_0004")
            .copied()
            .unwrap_or(0);
        assert!(
            aff_old_skip < aff_control && aff_old_skip > 0,
            "old skip should gently lower affinity without zeroing or blocking ({aff_old_skip} vs {aff_control})"
        );
    }
}

#[tokio::test]
async fn discovery_pool_covers_full_alphabet_for_5000_tracks_and_rotates_by_user_and_week() {
    let env = TestEnv::new();
    env.add_user("u_pool_a", "poola", "Pool Alice");
    env.add_user("u_pool_b", "poolb", "Pool Bob");

    // Bulk-insert 5,000 tracks evenly distributed across all 26 letters A..=Z (with genre = NULL)
    // plus one liked Z-artist and one co-featured adjacent Z-artist.
    let now_iso = "2026-12-01T00:00:00.000Z";
    {
        let mut conn = env.db.conn().unwrap();
        let tx = conn.transaction().unwrap();
        for c in b'a'..=b'z' {
            let ch = c as char;
            let aid = format!("art_alpha_{ch}");
            let aname = format!("Artist {}", ch.to_ascii_uppercase());
            let albid = format!("alb_alpha_{ch}");
            let albname = format!("Album {}", ch.to_ascii_uppercase());
            tx.execute(
                "INSERT INTO music_artists (id, name, sort_name, updated_at) VALUES (?1, ?2, ?3, ?4)",
                params![aid, aname, aname.to_ascii_lowercase(), now_iso],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO music_albums (id, title, sort_title, year, primary_artist, sort_artist, updated_at) VALUES (?1, ?2, ?3, 2026, ?4, ?5, ?6)",
                params![albid, albname, albname.to_ascii_lowercase(), aname, aname.to_ascii_lowercase(), now_iso],
            )
            .unwrap();
        }
        // Late-alphabet liked artist & adjacent collaborating artist.
        tx.execute(
            "INSERT INTO music_artists (id, name, sort_name, updated_at) VALUES ('art_z_fav', 'Zeta Favorite', 'zeta favorite', ?1)",
            params![now_iso],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO music_artists (id, name, sort_name, updated_at) VALUES ('art_z_adj', 'Zebra Collaborator', 'zebra collaborator', ?1)",
            params![now_iso],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO music_albums (id, title, sort_title, year, primary_artist, sort_artist, updated_at) VALUES ('alb_z_fav', 'Zeta Skies', 'zeta skies', 2026, 'Zeta Favorite', 'zeta favorite', ?1)",
            params![now_iso],
        )
        .unwrap();
        tx.execute(
            "INSERT INTO music_albums (id, title, sort_title, year, primary_artist, sort_artist, updated_at) VALUES ('alb_z_adj', 'Zebra Echoes', 'zebra echoes', 2026, 'Zebra Collaborator', 'zebra collaborator', ?1)",
            params![now_iso],
        )
        .unwrap();

        {
            let mut track_stmt = tx
                .prepare(
                    "INSERT INTO music_tracks (id, title, sort_title, album_id, duration_ms, explicit, year, genre, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, 200000, 0, 2026, NULL, ?5, ?5)",
                )
                .unwrap();
            let mut ta_stmt = tx
                .prepare(
                    "INSERT INTO music_track_artists (track_id, artist_id, position, name) VALUES (?1, ?2, ?3, ?4)",
                )
                .unwrap();
            let mut src_stmt = tx
                .prepare(
                    "INSERT INTO music_track_sources (track_id, video_id, kind, duration_ms, is_primary, checked_at)
                     VALUES (?1, ?2, 'atv', 200000, 1, ?3)",
                )
                .unwrap();

            // 4,994 alphabetical catalog tracks across A..=Z + 6 late-alphabet Z-fav/Z-adj tracks = 5,000 exact!
            for i in 0..4_994usize {
                let letter = (b'a' + (i % 26) as u8) as char;
                let tid = format!("trk_cat_{i:04}");
                let title = format!("{} Song {i:04}", letter.to_ascii_uppercase());
                let sort_title = title.to_ascii_lowercase();
                let albid = format!("alb_alpha_{letter}");
                let aid = format!("art_alpha_{letter}");
                let aname = format!("Artist {}", letter.to_ascii_uppercase());
                let vid = format!("VidCat{i:05}");
                track_stmt
                    .execute(params![&tid, &title, &sort_title, &albid, now_iso])
                    .unwrap();
                ta_stmt.execute(params![&tid, &aid, 0i64, &aname]).unwrap();
                src_stmt.execute(params![&tid, &vid, now_iso]).unwrap();
            }

            // 3 tracks by art_z_fav (first one co-features art_z_adj to establish adjacency).
            for i in 0..3usize {
                let tid = format!("trk_zfav_{i}");
                let title = format!("Zeta Track {i}");
                let sort_title = title.to_ascii_lowercase();
                let vid = format!("VidZFa{i:05}");
                track_stmt
                    .execute(params![&tid, &title, &sort_title, "alb_z_fav", now_iso])
                    .unwrap();
                ta_stmt
                    .execute(params![&tid, "art_z_fav", 0i64, "Zeta Favorite"])
                    .unwrap();
                if i == 0 {
                    ta_stmt
                        .execute(params![&tid, "art_z_adj", 1i64, "Zebra Collaborator"])
                        .unwrap();
                }
                src_stmt.execute(params![&tid, &vid, now_iso]).unwrap();
            }
            // 3 solo tracks by adjacent artist art_z_adj.
            for i in 0..3usize {
                let tid = format!("trk_zadj_{i}");
                let title = format!("Zebra Track {i}");
                let sort_title = title.to_ascii_lowercase();
                let vid = format!("VidZAd{i:05}");
                track_stmt
                    .execute(params![&tid, &title, &sort_title, "alb_z_adj", now_iso])
                    .unwrap();
                ta_stmt
                    .execute(params![&tid, "art_z_adj", 0i64, "Zebra Collaborator"])
                    .unwrap();
                src_stmt.execute(params![&tid, &vid, now_iso]).unwrap();
            }
        }
        tx.commit().unwrap();
    }

    // Alice plays one track from art_z_fav -> art_z_fav is liked and art_z_adj is adjacent!
    env.record_play(
        "u_pool_a",
        "trk_zfav_0",
        "2026-12-20T12:00:00.000Z",
        200_000,
        true,
    );

    let conn = env.db.conn().unwrap();
    let total_tracks: i64 = conn
        .query_row("SELECT COUNT(*) FROM music_tracks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(total_tracks, 5_000);

    let week1_mon = fixed_utc(2026, 12, 21, 9, 0, 0);
    let week1_thu = fixed_utc(2026, 12, 24, 18, 0, 0);
    let week2_mon = fixed_utc(2026, 12, 28, 9, 0, 0);

    let seed_tracks_a = vec!["trk_zfav_0".to_string()];
    let empty_tracks: Vec<String> = Vec::new();
    let empty_artists: HashSet<String> = HashSet::new();

    let started = std::time::Instant::now();
    let (pref_a, adj_a) =
        load_preferred_and_adjacent_artists(&conn, "u_pool_a", &seed_tracks_a, &empty_artists)
            .unwrap();
    let pool_a_w1_mon = load_discovery_pool_track_ids(
        &conn,
        "u_pool_a",
        &pref_a,
        &adj_a,
        week1_mon,
        CATALOG_SCAN_CAP,
    )
    .unwrap();
    let elapsed = started.elapsed();
    eprintln!(
        "[amendment-d benchmark] discovery_pool (5000 tracks, limit={}): {:.2?}",
        CATALOG_SCAN_CAP, elapsed
    );

    let pool_a_w1_thu = load_discovery_pool_track_ids(
        &conn,
        "u_pool_a",
        &pref_a,
        &adj_a,
        week1_thu,
        CATALOG_SCAN_CAP,
    )
    .unwrap();
    let (pref_b, adj_b) =
        load_preferred_and_adjacent_artists(&conn, "u_pool_b", &empty_tracks, &empty_artists)
            .unwrap();
    let pool_b_w1 = load_discovery_pool_track_ids(
        &conn,
        "u_pool_b",
        &pref_b,
        &adj_b,
        week1_mon,
        CATALOG_SCAN_CAP,
    )
    .unwrap();
    let pool_a_w2 = load_discovery_pool_track_ids(
        &conn,
        "u_pool_a",
        &pref_a,
        &adj_a,
        week2_mon,
        CATALOG_SCAN_CAP,
    )
    .unwrap();

    // Exact size limit respected, all IDs unique.
    assert_eq!(pool_a_w1_mon.len(), CATALOG_SCAN_CAP);
    assert_eq!(
        pool_a_w1_mon.iter().collect::<HashSet<_>>().len(),
        CATALOG_SCAN_CAP
    );

    // Preferred & adjacent late-alphabet artists are prioritized first!
    assert!(
        pool_a_w1_mon.iter().any(|id| id == "trk_zfav_1"),
        "liked late-alphabet artist tracks must be included in discovery pool"
    );
    assert!(
        pool_a_w1_mon.iter().any(|id| id == "trk_zadj_0"),
        "adjacent collaborating late-alphabet artist tracks must be included in discovery pool"
    );

    // Check alphabet coverage across all 26 starting letters A..=Z!
    let mut letters_covered: HashSet<char> = HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT sort_title FROM music_tracks WHERE id = ?1")
            .unwrap();
        for tid in &pool_a_w1_mon {
            let st: String = stmt.query_row(params![tid], |r| r.get(0)).unwrap();
            if let Some(ch) = st.chars().next() {
                letters_covered.insert(ch);
            }
        }
    }
    for ch in 'a'..='z' {
        assert!(
            letters_covered.contains(&ch),
            "discovery pool across 5,000 tracks must cover letter '{ch}' (got {} letters)",
            letters_covered.len()
        );
    }

    // Stable within the same user + ISO week.
    assert_eq!(
        pool_a_w1_mon, pool_a_w1_thu,
        "discovery pool must be identical across days in the same user + week"
    );
    // Differs for another user in the same week.
    assert_ne!(
        pool_a_w1_mon, pool_b_w1,
        "discovery pool must differ between different users in the same week"
    );
    // Differs for the same user in the next ISO week.
    assert_ne!(
        pool_a_w1_mon, pool_a_w2,
        "discovery pool must rotate for the same user in the next ISO week"
    );
}

#[tokio::test]
async fn all_mixes_more_like_and_stations_work_with_genre_none() {
    let env = TestEnv::new();
    env.add_user("u_nogenre", "nogenre", "No Genre Listener");

    // Mint 24 diverse tracks across 6 artists, then explicitly wipe every genre to NULL.
    let catalog_specs = [
        (
            "trk_ng01",
            "VidG0000001",
            "Dawn Horizon",
            "art_g1",
            "Aurora Drift",
            "alb_g1",
            "First Light",
            2026u16,
            175_000u64,
            false,
        ),
        (
            "trk_ng02",
            "VidG0000002",
            "Velvet Tide",
            "art_g1",
            "Aurora Drift",
            "alb_g1",
            "First Light",
            2026,
            260_000,
            false,
        ),
        (
            "trk_ng03",
            "VidG0000003",
            "Pulse Runner",
            "art_g1",
            "Aurora Drift",
            "alb_g1",
            "First Light",
            2026,
            155_000,
            false,
        ),
        (
            "trk_ng04",
            "VidG0000004",
            "Quiet Study",
            "art_g1",
            "Aurora Drift",
            "alb_g1",
            "First Light",
            2026,
            310_000,
            false,
        ),
        (
            "trk_ng05",
            "VidG0000005",
            "Midnight Lantern",
            "art_g2",
            "Harbor Glass",
            "alb_g2",
            "After Hours",
            2025,
            295_000,
            false,
        ),
        (
            "trk_ng06",
            "VidG0000006",
            "Slow Current",
            "art_g2",
            "Harbor Glass",
            "alb_g2",
            "After Hours",
            2025,
            330_000,
            false,
        ),
        (
            "trk_ng07",
            "VidG0000007",
            "Deep Focus",
            "art_g2",
            "Harbor Glass",
            "alb_g2",
            "After Hours",
            2025,
            275_000,
            false,
        ),
        (
            "trk_ng08",
            "VidG0000008",
            "Starlight Walk",
            "art_g2",
            "Harbor Glass",
            "alb_g2",
            "After Hours",
            2025,
            240_000,
            false,
        ),
        (
            "trk_ng09",
            "VidG0000009",
            "High Voltage",
            "art_g3",
            "Kinetic Club",
            "alb_g3",
            "Overdrive",
            2026,
            148_000,
            true,
        ),
        (
            "trk_ng10",
            "VidG0000010",
            "Turbo Sprint",
            "art_g3",
            "Kinetic Club",
            "alb_g3",
            "Overdrive",
            2026,
            162_000,
            false,
        ),
        (
            "trk_ng11",
            "VidG0000011",
            "Neon Kick",
            "art_g3",
            "Kinetic Club",
            "alb_g3",
            "Overdrive",
            2026,
            170_000,
            true,
        ),
        (
            "trk_ng12",
            "VidG0000012",
            "Voltage Drop",
            "art_g3",
            "Kinetic Club",
            "alb_g3",
            "Overdrive",
            2026,
            158_000,
            false,
        ),
        (
            "trk_ng13",
            "VidG0000013",
            "Amber Echo",
            "art_g4",
            "Solstice Pair",
            "alb_g4",
            "Twin Moons",
            2025,
            220_000,
            false,
        ),
        (
            "trk_ng14",
            "VidG0000014",
            "Copper Sky",
            "art_g4",
            "Solstice Pair",
            "alb_g4",
            "Twin Moons",
            2025,
            235_000,
            false,
        ),
        (
            "trk_ng15",
            "VidG0000015",
            "Dusk Sketch",
            "art_g4",
            "Solstice Pair",
            "alb_g4",
            "Twin Moons",
            2025,
            285_000,
            false,
        ),
        (
            "trk_ng16",
            "VidG0000016",
            "Morning Spark",
            "art_g4",
            "Solstice Pair",
            "alb_g4",
            "Twin Moons",
            2025,
            165_000,
            false,
        ),
        (
            "trk_ng17",
            "VidG0000017",
            "Cedar Room",
            "art_g5",
            "Moss & Tape",
            "alb_g5",
            "Analog Notes",
            2024,
            305_000,
            false,
        ),
        (
            "trk_ng18",
            "VidG0000018",
            "Rain on Glass",
            "art_g5",
            "Moss & Tape",
            "alb_g5",
            "Analog Notes",
            2024,
            290_000,
            false,
        ),
        (
            "trk_ng19",
            "VidG0000019",
            "Paper Moon",
            "art_g5",
            "Moss & Tape",
            "alb_g5",
            "Analog Notes",
            2024,
            250_000,
            false,
        ),
        (
            "trk_ng20",
            "VidG0000020",
            "Warm Tape",
            "art_g5",
            "Moss & Tape",
            "alb_g5",
            "Analog Notes",
            2024,
            320_000,
            false,
        ),
        (
            "trk_ng21",
            "VidG0000021",
            "City Rush",
            "art_g6",
            "Metro Brass",
            "alb_g6",
            "Transit",
            2026,
            160_000,
            false,
        ),
        (
            "trk_ng22",
            "VidG0000022",
            "Subway Groove",
            "art_g6",
            "Metro Brass",
            "alb_g6",
            "Transit",
            2026,
            178_000,
            false,
        ),
        (
            "trk_ng23",
            "VidG0000023",
            "Late Platform",
            "art_g6",
            "Metro Brass",
            "alb_g6",
            "Transit",
            2026,
            265_000,
            false,
        ),
        (
            "trk_ng24",
            "VidG0000024",
            "Final Train",
            "art_g6",
            "Metro Brass",
            "alb_g6",
            "Transit",
            2026,
            215_000,
            false,
        ),
    ];
    for (id, vid, title, aid, aname, albid, albname, yr, dur, exp) in catalog_specs {
        env.mint_track(
            id, vid, title, aid, aname, albid, albname, "Ignored", yr, dur, exp,
        );
    }
    // More albums than Top Picks holds, so that More Like has something of its own.
    for i in 0..12u32 {
        env.mint_track(
            &format!("trk_more{i:02}"),
            &format!("VidM{i:07}"),
            &format!("Side Street {i}"),
            &format!("art_more{i:02}"),
            &format!("Corner Band {i}"),
            &format!("alb_more{i:02}"),
            &format!("Around the Block {i}"),
            "Ignored",
            2024,
            200_000,
            false,
        );
    }
    {
        let conn = env.db.conn().unwrap();
        // Wipe ALL genres to NULL to match real live tracks!
        conn.execute("UPDATE music_tracks SET genre = NULL", [])
            .unwrap();
        let non_null_genres: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM music_tracks WHERE genre IS NOT NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(non_null_genres, 0, "every track must have genre = None");
        // Add a collaboration between art_g1 and art_g4 on trk_ng01, and a user playlist linking art_g1 + art_g2 + art_g5.
        conn.execute(
            "INSERT INTO music_track_artists (track_id, artist_id, position, name)
             VALUES ('trk_ng01', 'art_g4', 1, 'Solstice Pair')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_playlists (id, user_id, kind, title, created_at, updated_at)
             VALUES ('pl_ng_1', 'u_nogenre', 'user', 'My Mix', '2026-12-01T00:00:00.000Z', '2026-12-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
             VALUES ('pli_1', 'pl_ng_1', 'trk_ng01', 0, 'u_nogenre', '2026-12-01T00:00:00.000Z'),
                    ('pli_2', 'pl_ng_1', 'trk_ng05', 1, 'u_nogenre', '2026-12-01T00:00:00.000Z'),
                    ('pli_3', 'pl_ng_1', 'trk_ng17', 2, 'u_nogenre', '2026-12-01T00:00:00.000Z')",
            [],
        )
        .unwrap();
    }

    let now = fixed_utc(2026, 12, 22, 16, 0, 0);
    // Seed varied daytime + late-night listening sessions across art_g1, art_g2, art_g3, art_g5.
    for day in 16..=21 {
        // Daytime session: art_g1 + art_g3
        env.record_play(
            "u_nogenre",
            "trk_ng01",
            &format!("2026-12-{day:02}T10:00:00.000Z"),
            175_000,
            true,
        );
        env.record_play(
            "u_nogenre",
            "trk_ng03",
            &format!("2026-12-{day:02}T10:04:00.000Z"),
            155_000,
            true,
        );
        env.record_play(
            "u_nogenre",
            "trk_ng09",
            &format!("2026-12-{day:02}T10:08:00.000Z"),
            148_000,
            true,
        );
        env.record_play(
            "u_nogenre",
            "trk_ng10",
            &format!("2026-12-{day:02}T10:12:00.000Z"),
            162_000,
            true,
        );
        // Late-night session: art_g2 + art_g5
        env.record_play(
            "u_nogenre",
            "trk_ng05",
            &format!("2026-12-{day:02}T23:10:00.000Z"),
            295_000,
            true,
        );
        env.record_play(
            "u_nogenre",
            "trk_ng06",
            &format!("2026-12-{day:02}T23:16:00.000Z"),
            330_000,
            true,
        );
        env.record_play(
            "u_nogenre",
            "trk_ng17",
            &format!("2026-12-{day:02}T23:24:00.000Z"),
            305_000,
            true,
        );
        env.record_play(
            "u_nogenre",
            "trk_ng18",
            &format!("2026-12-{day:02}T23:32:00.000Z"),
            290_000,
            true,
        );
    }
    env.set_track_state("u_nogenre", "trk_ng01", true, Some(5), false, 0);
    env.set_track_state("u_nogenre", "trk_ng05", true, Some(5), false, 0);

    let mut upstream = MockUpstream::new(Vec::new());
    // Wire YouTube Music mood categories & mood playlists with genre=None tracks so all 4
    // mood mixes run through the real mood-playlist path.
    upstream.moods_response = Some(MusicShelfPage {
        title: Some("Moods & Genres".into()),
        shelves: vec![MusicShelf {
            id: "moods_0".into(),
            title: "Moods & moments".into(),
            style: MusicShelfStyle::Chips,
            items: vec![
                MusicItem::Mood(MusicMood {
                    id: "m_chill".into(),
                    title: "Chill".into(),
                    token: mchub_models::MusicSectionToken("tok_chill".into()),
                    ..Default::default()
                }),
                MusicItem::Mood(MusicMood {
                    id: "m_focus".into(),
                    title: "Focus".into(),
                    token: mchub_models::MusicSectionToken("tok_focus".into()),
                    ..Default::default()
                }),
                MusicItem::Mood(MusicMood {
                    id: "m_energize".into(),
                    title: "Energize".into(),
                    token: mchub_models::MusicSectionToken("tok_energize".into()),
                    ..Default::default()
                }),
                MusicItem::Mood(MusicMood {
                    id: "m_sleep".into(),
                    title: "Sleep".into(),
                    token: mchub_models::MusicSectionToken("tok_sleep".into()),
                    ..Default::default()
                }),
            ],
            ..Default::default()
        }],
        next_cursor: None,
    });
    let load_ng_tracks = |ids: &[&str]| -> Vec<MusicPlaylistItem> {
        let conn = env.db.conn().unwrap();
        let id_vec: Vec<String> = ids.iter().map(|s| (*s).to_string()).collect();
        let loaded = load_tracks_batch(&conn, &env.crypto, "u_nogenre", &id_vec).unwrap();
        ids.iter()
            .enumerate()
            .filter_map(|(i, id)| {
                loaded.get(*id).cloned().map(|t| MusicPlaylistItem {
                    item_id: format!("pl_{id}_{i}"),
                    track: t,
                    added_by: None,
                    added_at: None,
                })
            })
            .collect()
    };
    for (tok, pl_id, tids) in [
        (
            "tok_chill",
            "VLRDCLAK_CHILL_NG",
            &[
                "trk_ng02", "trk_ng06", "trk_ng13", "trk_ng14", "trk_ng18", "trk_ng19",
            ][..],
        ),
        (
            "tok_focus",
            "VLRDCLAK_FOCUS_NG",
            &[
                "trk_ng04", "trk_ng07", "trk_ng15", "trk_ng17", "trk_ng20", "trk_ng24",
            ][..],
        ),
        (
            "tok_energize",
            "VLRDCLAK_ENERGY_NG",
            &[
                "trk_ng01", "trk_ng03", "trk_ng09", "trk_ng10", "trk_ng11", "trk_ng12", "trk_ng21",
            ][..],
        ),
        (
            "tok_sleep",
            "VLRDCLAK_SLEEP_NG",
            &[
                "trk_ng05", "trk_ng06", "trk_ng08", "trk_ng17", "trk_ng18", "trk_ng23",
            ][..],
        ),
    ] {
        upstream.mood_details.insert(
            tok.to_string(),
            MusicShelfPage {
                title: Some(tok.to_string()),
                shelves: vec![MusicShelf {
                    id: format!("sh_{tok}"),
                    title: "Featured playlists".into(),
                    style: MusicShelfStyle::Cards,
                    items: vec![MusicItem::Playlist(MusicPlaylistSummary {
                        id: pl_id.to_string(),
                        title: format!("Playlist {tok}"),
                        ..Default::default()
                    })],
                    ..Default::default()
                }],
                next_cursor: None,
            },
        );
        upstream.playlists.insert(
            pl_id.to_string(),
            MusicPlaylistPage {
                playlist: MusicPlaylistSummary {
                    id: pl_id.to_string(),
                    title: format!("Playlist {tok}"),
                    ..Default::default()
                },
                items: load_ng_tracks(tids),
                next_cursor: None,
                rules: None,
            },
        );
    }

    // 1. For You page produces populated Top Picks, Heavy Rotation, and More Like shelves with genre = None!
    let for_you = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_nogenre",
        false,
        false,
        now,
    )
    .await
    .unwrap();
    assert!(
        !for_you.top_picks.is_empty(),
        "top_picks should populate with genre=None"
    );
    assert!(
        !for_you.heavy_rotation.is_empty(),
        "heavy_rotation should populate with genre=None"
    );
    assert!(
        !for_you.more_like.is_empty(),
        "More Like shelves must populate with genre=None"
    );
    assert_more_like_is_new(&for_you);
    for shelf in &for_you.more_like {
        assert!(
            !shelf.items.is_empty(),
            "More Like shelf '{}' must not be empty",
            shelf.title
        );
    }

    // 2. ALL 8 mixes produce sensible non-empty tracklists, and the 4 mood mixes are meaningfully distinct!
    let mut mood_orders: HashMap<MixKind, Vec<String>> = HashMap::new();
    for kind in ALL_MIX_KINDS {
        let mix = build_mix_detail(
            &env.db,
            &env.cache,
            &env.crypto,
            &upstream,
            "u_nogenre",
            kind,
            false,
            false,
            now,
        )
        .await
        .unwrap();
        assert!(
            mix.items.len() >= 4,
            "mix {kind:?} should return sensible results with genre=None (got {})",
            mix.items.len()
        );
        for item in &mix.items {
            assert!(
                item.track.genre.is_none(),
                "test fixture invariant violated: genre must be None"
            );
        }
        if matches!(
            kind,
            MixKind::Chill | MixKind::Focus | MixKind::Energy | MixKind::LateNight
        ) {
            mood_orders.insert(
                kind,
                mix.items
                    .iter()
                    .map(|i| i.track.track_ref.clone())
                    .collect(),
            );
        }
    }
    let moods = [
        MixKind::Chill,
        MixKind::Focus,
        MixKind::Energy,
        MixKind::LateNight,
    ];
    for i in 0..moods.len() {
        for j in (i + 1)..moods.len() {
            assert_ne!(
                mood_orders[&moods[i]], mood_orders[&moods[j]],
                "mood mixes {:?} and {:?} must be differentiated even with genre=None",
                moods[i], moods[j]
            );
        }
    }
    // LateNight should surface tracks actually played late at night in its top 5!
    let late_top5 =
        &mood_orders[&MixKind::LateNight][..5.min(mood_orders[&MixKind::LateNight].len())];
    assert!(
        late_top5.iter().any(|id| matches!(
            id.as_str(),
            "trk_ng05" | "trk_ng06" | "trk_ng17" | "trk_ng18"
        )),
        "LateNight mix should prioritize late-night listening history even with genre=None: {late_top5:?}"
    );
    // Focus should avoid explicit tracks in its top 5!
    let focus_top5 = &mood_orders[&MixKind::Focus][..5.min(mood_orders[&MixKind::Focus].len())];
    assert!(
        !focus_top5
            .iter()
            .any(|id| matches!(id.as_str(), "trk_ng09" | "trk_ng11")),
        "Focus mix should deprioritize explicit tracks even with genre=None: {focus_top5:?}"
    );

    // 3. Personal, Artist, and Track stations all produce sensible non-empty tracklists with genre = None!
    for seed in ["personal", "artist:art_g1", "track:trk_ng01"] {
        let stn = build_station_tracks(
            &env.db,
            &env.cache,
            &env.crypto,
            &upstream,
            "u_nogenre",
            seed,
            None,
            false,
            now,
        )
        .await
        .unwrap();
        assert!(
            stn.tracks.len() >= 5,
            "station '{seed}' should return sensible tracks with genre=None (got {})",
            stn.tracks.len()
        );
        for t in &stn.tracks {
            assert!(t.genre.is_none());
        }
    }
}

#[tokio::test]
async fn clear_history_and_account_deletion_leave_no_music_skips() {
    let env = TestEnv::new();
    env.add_user("u_clear", "clearme", "Clear Me");
    env.add_user("u_delete", "deleteme", "Delete Me");
    env.add_user("u_keep", "keepme", "Keep Me");
    seed_small_catalog(&env);

    for uid in ["u_clear", "u_delete", "u_keep"] {
        env.record_play(uid, "trk_0001", "2026-12-20T12:00:00.000Z", 210_000, true);
        env.record_skip(
            uid,
            "trk_0003",
            "2026-12-21T12:00:00.000Z",
            5_000,
            Some(&format!("skip-{uid}-1")),
        );
        env.record_skip(
            uid,
            "trk_0004",
            "2026-12-21T13:00:00.000Z",
            6_000,
            Some(&format!("skip-{uid}-2")),
        );
    }

    let count_skips = |uid: &str| -> i64 {
        let conn = env.db.conn().unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM music_skips WHERE user_id = ?1",
            params![uid],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(count_skips("u_clear"), 2);
    assert_eq!(count_skips("u_delete"), 2);
    assert_eq!(count_skips("u_keep"), 2);

    // 1. Clear history removes all music_skips + music_plays and resets skip_count for u_clear only.
    clear_history_sync(&env.db, "u_clear").unwrap();
    assert_eq!(
        count_skips("u_clear"),
        0,
        "clear_history must leave zero rows in music_skips"
    );
    assert_eq!(
        count_skips("u_delete"),
        2,
        "clear_history must not touch other users' skips"
    );
    assert_eq!(count_skips("u_keep"), 2);
    {
        let conn = env.db.conn().unwrap();
        let remaining_skip_sum: i64 = conn
            .query_row(
                "SELECT COALESCE(SUM(skip_count), 0) FROM music_track_user WHERE user_id = 'u_clear'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(remaining_skip_sum, 0, "clear_history must reset skip_count");
    }

    // 2. Account deletion leaves zero rows in music_skips for u_delete while preserving u_keep.
    let _deleted = env.db.delete_user_mchub_data("u_delete").unwrap();
    assert_eq!(
        count_skips("u_delete"),
        0,
        "account deletion must leave zero rows in music_skips"
    );
    assert_eq!(
        count_skips("u_keep"),
        2,
        "account deletion must not affect other users"
    );
}

#[tokio::test]
async fn onboarding_works_on_empty_db_with_charts_live_search_and_rejects_unknown_ids() {
    let env = TestEnv::new();
    env.add_user("u_empty", "owner", "Server Owner");
    let now = fixed_utc(2026, 12, 23, 18, 0, 0);

    // Confirm database starts genuinely empty (no demo data, no artists, no tracks, no subs).
    {
        let conn = env.db.conn().unwrap();
        let artist_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM music_artists", [], |r| r.get(0))
            .unwrap();
        let sub_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM tube_subscriptions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(artist_cnt, 0);
        assert_eq!(sub_cnt, 0);
    }

    // Build mock upstream strictly from real saved YouTube Music live fixtures!
    let charts_val: Value = serde_json::from_str(include_str!(
        "../../../../mchub-youtube/src/music/fixtures/charts.json"
    ))
    .expect("parse charts fixture json");
    let raw_charts = mchub_youtube::music::parse_charts(&charts_val);
    let chart_shelves: Vec<MusicShelf> = raw_charts
        .shelves
        .into_iter()
        .enumerate()
        .map(|(i, s)| MusicShelf {
            id: format!("charts_{i}"),
            title: s.title,
            subtitle: s.subtitle,
            style: MusicShelfStyle::Cards,
            items: s
                .items
                .into_iter()
                .filter_map(|it| match it {
                    mchub_youtube::music::RawItem::Artist(a) => {
                        Some(MusicItem::Artist(MusicArtistSummary {
                            id: a.id,
                            name: a.name,
                            subtitle: a.subtitle,
                            art: a.thumbnails.last().map(|t| MusicArt {
                                url: t.url.clone(),
                                thumb_url: Some(t.url.clone()),
                                tint: None,
                            }),
                            in_library: false,
                            favorite: false,
                        }))
                    }
                    _ => None,
                })
                .collect(),
            see_all: None,
        })
        .collect();

    let search_val: Value = serde_json::from_str(include_str!(
        "../../../../mchub-youtube/src/music/fixtures/search_artists.json"
    ))
    .expect("parse search_artists fixture json");
    let raw_search = mchub_youtube::music::parse_search(&search_val, Some("artists"));
    let search_artists: Vec<MusicArtistSummary> = raw_search
        .artists
        .into_iter()
        .map(|a| MusicArtistSummary {
            id: a.id,
            name: a.name,
            subtitle: a.subtitle,
            art: a.thumbnails.last().map(|t| MusicArt {
                url: t.url.clone(),
                thumb_url: Some(t.url.clone()),
                tint: None,
            }),
            in_library: false,
            favorite: false,
        })
        .collect();
    assert!(
        !search_artists.is_empty(),
        "saved search_artists fixture must yield real artists"
    );
    let picked_from_search = search_artists[0].clone();
    let search_term = picked_from_search
        .name
        .split_whitespace()
        .next()
        .unwrap()
        .to_string();

    let mut upstream = MockUpstream::new(Vec::new());
    upstream.reject_unknown_artists = true;
    upstream.charts_response = Some(MusicChartsPage {
        country: "US".to_string(),
        countries: Vec::new(),
        shelves: chart_shelves,
    });
    upstream.search_artists_response = search_artists.clone();
    // Also simulate an artist known to catalogue lookup (e.g. from /music/search) not returned by onboarding GET.
    let external_artist_id = "UCExternalArtist00001".to_string();
    upstream.artist_pages.insert(
        external_artist_id.clone(),
        mchub_models::MusicArtistPage {
            artist: MusicArtistSummary {
                id: external_artist_id.clone(),
                name: "Verified Via Catalog".to_string(),
                ..Default::default()
            },
            ..Default::default()
        },
    );

    // 1. Opening onboarding picker on empty DB without typing fills from the charts (Foreground lane).
    let initial = onboarding_artists_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_empty",
        None,
        false,
        false,
        now,
    )
    .await
    .unwrap();
    assert!(!initial.already_done);
    assert!(
        !initial.candidates.is_empty(),
        "empty DB onboarding must populate candidates from charts"
    );
    assert!(initial.candidates.len() <= ONBOARDING_CANDIDATE_CAP);
    assert_eq!(
        upstream.calls_of("charts"),
        vec![("default".to_string(), Some(Lane::Foreground))]
    );
    let picked_from_charts = initial.candidates[0].artist.clone();

    // 2. Typing in the picker searches YouTube Music artists on Foreground lane.
    let searched = onboarding_artists_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_empty",
        Some(&search_term),
        false,
        false,
        now,
    )
    .await
    .unwrap();
    assert!(
        searched
            .candidates
            .iter()
            .any(|c| c.artist.id == picked_from_search.id),
        "typed artist search must return real artists from YouTube Music search"
    );
    assert_eq!(
        upstream.calls_of("search_artists"),
        vec![(search_term.clone(), Some(Lane::Foreground))]
    );

    // 3. Submitting an unknown bogus artist ID is refused and leaves DB untouched.
    let bogus_err = submit_onboarding_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_empty",
        false,
        false,
        &MusicOnboardingSubmitRequest {
            artist_ids: vec!["UCFakeUnknownArtist999".to_string()],
            skipped: false,
        },
        now,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(bogus_err, ApiError::BadRequest(_)),
        "unknown artist ID must be refused with 400 BadRequest, got {bogus_err:?}"
    );

    // 4. Submitting picks from charts + search + catalog lookup succeeds and persists server-verified names!
    let outcome = submit_onboarding_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_empty",
        false,
        false,
        &MusicOnboardingSubmitRequest {
            artist_ids: vec![
                picked_from_charts.id.clone(),
                picked_from_search.id.clone(),
                external_artist_id.clone(),
            ],
            skipped: false,
        },
        now,
    )
    .await
    .unwrap();
    assert!(outcome.response.already_done);
    assert_eq!(outcome.picked_artist_ids.len(), 3);

    // Verify all 3 artists exist in music_artists & music_library_artists with server-verified names.
    let conn = env.db.conn().unwrap();
    for (aid, expected_name) in [
        (&picked_from_charts.id, picked_from_charts.name.as_str()),
        (&picked_from_search.id, picked_from_search.name.as_str()),
        (&external_artist_id, "Verified Via Catalog"),
    ] {
        let stored_name: String = conn
            .query_row(
                "SELECT name FROM music_artists WHERE id = ?1",
                params![aid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stored_name, expected_name);
        let in_lib: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM music_library_artists WHERE user_id = 'u_empty' AND artist_id = ?1",
                params![aid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(in_lib, 1);
    }
}

#[tokio::test]
async fn onboarding_first_evening_warms_up_to_five_artists_once_outside_daily_budget_and_fills_top_picks(
) {
    let env = TestEnv::new();
    env.add_user("u_first_eve", "firsteve", "First Evening");
    env.add_user("u_throttled", "throttled", "Throttled User");
    let now = fixed_utc(2026, 12, 23, 20, 0, 0);

    // Parse real live YouTube Music artist.json fixture (no demo data, genre = None).
    let artist_val: Value = serde_json::from_str(include_str!(
        "../../../../mchub-youtube/src/music/fixtures/artist.json"
    ))
    .expect("parse artist fixture json");
    let parsed_artist = mchub_youtube::music::parse_artist("UC_base_fixture", &artist_val);

    let mut upstream = MockUpstream::new(Vec::new());
    let picked_ids: Vec<String> = (1..=7).map(|i| format!("UCFirstEveArt{i:02}")).collect();
    for (idx, aid) in picked_ids.iter().enumerate() {
        let mut shelves = Vec::new();
        for (si, s) in parsed_artist.shelves.iter().enumerate() {
            let items: Vec<MusicItem> = s
                .items
                .iter()
                .take(3)
                .enumerate()
                .filter_map(|(ii, it)| match it {
                    mchub_youtube::music::RawItem::Track(t) => Some(MusicItem::Track(MusicTrack {
                        track_ref: format!("yt:Warm{idx:02}T{si:02}I{ii:02}"),
                        video_id: Some(format!("Warm{idx:02}T{si:02}I{ii:02}")),
                        title: format!("{} ({idx})", t.title),
                        artists: vec![MusicArtistRef {
                            id: Some(aid.clone()),
                            name: format!("Picked Artist {}", idx + 1),
                        }],
                        duration_ms: t.duration_ms,
                        genre: None,
                        ..Default::default()
                    })),
                    mchub_youtube::music::RawItem::Album(a) => {
                        Some(MusicItem::Album(MusicAlbumSummary {
                            id: format!("MPREb_warm_{idx}_{si}_{ii}"),
                            title: format!("{} ({idx})", a.title),
                            artists: vec![MusicArtistRef {
                                id: Some(aid.clone()),
                                name: format!("Picked Artist {}", idx + 1),
                            }],
                            year: a.year.or(Some(2025)),
                            ..Default::default()
                        }))
                    }
                    _ => None,
                })
                .collect();
            if !items.is_empty() {
                shelves.push(MusicShelf {
                    id: format!("sh_{idx}_{si}"),
                    title: s.title.clone(),
                    style: MusicShelfStyle::Cards,
                    items,
                    see_all: None,
                    subtitle: None,
                });
            }
        }
        let page = mchub_models::MusicArtistPage {
            artist: MusicArtistSummary {
                id: aid.clone(),
                name: format!("Picked Artist {}", idx + 1),
                ..Default::default()
            },
            shelves,
            ..Default::default()
        };
        upstream.artist_pages.insert(aid.clone(), page);
        // Record each picked artist as server-verified (as returned from search/charts).
        record_verified_artist(
            &env.cache,
            &MusicArtistSummary {
                id: aid.clone(),
                name: format!("Picked Artist {}", idx + 1),
                ..Default::default()
            },
            now,
        );
    }

    // Submit onboarding on a genuinely empty database (0 tracks, 0 albums).
    let outcome = submit_onboarding_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_first_eve",
        false,
        false,
        &MusicOnboardingSubmitRequest {
            artist_ids: picked_ids.clone(),
            skipped: false,
        },
        now,
    )
    .await
    .unwrap();
    assert_eq!(outcome.picked_artist_ids.len(), 7);
    assert_eq!(
        upstream.calls_of("artist").len(),
        0,
        "submit must not block waiting to fetch artist pages"
    );

    // 1. Warmup loads AT MOST 5 picked artists, strictly on Lane::Background, outside daily budget!
    let warmed = warm_onboarding_artists(
        &env.cache,
        &upstream,
        "u_first_eve",
        &outcome.picked_artist_ids,
        || false,
        now,
    )
    .await;
    assert_eq!(warmed, ONBOARDING_WARMUP_MAX_ARTISTS);
    let artist_calls = upstream.calls_of("artist");
    assert_eq!(artist_calls.len(), ONBOARDING_WARMUP_MAX_ARTISTS);
    assert!(artist_calls
        .iter()
        .all(|(_, lane)| *lane == Some(Lane::Background)));
    assert_eq!(
        artist_calls
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>(),
        vec![
            "UCFirstEveArt01",
            "UCFirstEveArt02",
            "UCFirstEveArt03",
            "UCFirstEveArt04",
            "UCFirstEveArt05"
        ]
    );

    // Daily background budget was NOT touched by onboarding warmup!
    let budget_key = format!("personal:budget:u_first_eve:{}", day_bucket(now));
    assert!(
        env.cache
            .get_music_kv_at(&budget_key, now.timestamp())
            .unwrap()
            .is_none(),
        "onboarding warmup must run outside the daily background call budget"
    );

    // 2. Running warmup again for the same user makes ZERO additional upstream calls.
    let calls_before = upstream.call_count();
    let warmed_again = warm_onboarding_artists(
        &env.cache,
        &upstream,
        "u_first_eve",
        &outcome.picked_artist_ids,
        || false,
        now,
    )
    .await;
    assert_eq!(warmed_again, 0);
    assert_eq!(upstream.call_count(), calls_before);

    // 3. Even with throttled=true (0 live calls) and an empty SQLite track/album table,
    //    For You builds rich Top Picks across multiple warmed artists immediately!
    let page = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_first_eve",
        false,
        true,
        now,
    )
    .await
    .unwrap();
    assert!(!page.onboarding_needed);
    assert!(
        page.top_picks.len() >= 5,
        "Top Picks should immediately populate from the 5 warmed artist pages (got {})",
        page.top_picks.len()
    );
    let distinct_artists: HashSet<String> = page
        .top_picks
        .iter()
        .filter_map(|it| match it {
            MusicItem::Album(a) => a.artists.first().and_then(|ar| ar.id.clone()),
            MusicItem::Track(t) => t.artists.first().and_then(|ar| ar.id.clone()),
            _ => None,
        })
        .collect();
    assert!(
        distinct_artists.len() >= 3,
        "Top Picks should span multiple picked artists on the first evening (got {distinct_artists:?})"
    );

    // 4. Warmup stops immediately when YouTube throttles mid-batch!
    let mut thr_upstream = MockUpstream::new(Vec::new());
    thr_upstream.throttle_after_artist_calls = Some(2);
    let thr_ids: Vec<String> = (1..=5).map(|i| format!("UCThrArt{i:02}")).collect();
    let warmed_thr = warm_onboarding_artists(
        &env.cache,
        &thr_upstream,
        "u_throttled",
        &thr_ids,
        || false,
        now,
    )
    .await;
    assert_eq!(
        warmed_thr, 2,
        "must stop after 2 successes when call #3 throttles"
    );
    assert!(
        thr_upstream.calls_of("artist").len() == 3,
        "must NOT attempt artists #4 and #5 after throttling on #3"
    );
}

#[tokio::test]
async fn mood_mixes_use_real_ytm_mood_playlists_share_cache_order_per_user_and_hide_missing_moods()
{
    let env = TestEnv::new();
    env.add_user("u_mood_a", "mooda", "Mood Alice");
    env.add_user("u_mood_b", "moodb", "Mood Bob");
    let now = fixed_utc(2026, 12, 23, 19, 0, 0);

    // Mint a local distractor track packed with mood words in title/album and genre=None;
    // title words must not be matched, so it must never appear in mood mixes!
    env.mint_track(
        "trk_distract",
        "VidDistr001",
        "Chill Focus Energy Late Night Ambient Lo-Fi",
        "art_dist",
        "Distractor Band",
        "alb_dist",
        "Chill Workout Sleep Focus",
        "Ignored",
        2026,
        200_000,
        false,
    );
    {
        let conn = env.db.conn().unwrap();
        conn.execute("UPDATE music_tracks SET genre = NULL", [])
            .unwrap();
    }
    env.record_play(
        "u_mood_a",
        "trk_distract",
        "2026-12-22T12:00:00.000Z",
        200_000,
        true,
    );

    // Parse real live YouTube Music fixtures: moods.json, mood_chill.json, playlist.json!
    let moods_val: Value = serde_json::from_str(include_str!(
        "../../../../mchub-youtube/src/music/fixtures/moods.json"
    ))
    .expect("parse moods.json");
    let raw_moods = mchub_youtube::music::parse_moods(&moods_val);
    // Intentionally drop Focus/Energize/Workout/Sleep so ONLY Chill matches, verifying
    // unmatched moods are hidden!
    let mut mood_items: Vec<MusicItem> = Vec::new();
    let mut chill_token = String::new();
    for shelf in raw_moods.shelves {
        for item in shelf.items {
            if let mchub_youtube::music::RawItem::Mood(m) = item {
                let lc = m.title.to_ascii_lowercase();
                if lc == "focus" || lc == "energize" || lc == "workout" || lc == "sleep" {
                    continue;
                }
                let tok = format!("tok_{}", m.params.as_deref().unwrap_or(&m.title));
                if lc == "chill" {
                    chill_token = tok.clone();
                }
                mood_items.push(MusicItem::Mood(MusicMood {
                    id: tok.clone(),
                    title: m.title,
                    token: mchub_models::MusicSectionToken(tok),
                    tint: m.tint_hex,
                    art: None,
                }));
            }
        }
    }
    assert!(
        !chill_token.is_empty(),
        "saved live moods.json must include a Chill mood entry"
    );

    let mood_chill_val: Value = serde_json::from_str(include_str!(
        "../../../../mchub-youtube/src/music/fixtures/mood_chill.json"
    ))
    .expect("parse mood_chill.json");
    let raw_chill = mchub_youtube::music::parse_browse_page(&mood_chill_val);
    let mut discovered_pl_ids: Vec<String> = Vec::new();
    let chill_shelves: Vec<MusicShelf> = raw_chill
        .shelves
        .into_iter()
        .enumerate()
        .map(|(i, s)| MusicShelf {
            id: format!("chill_s_{i}"),
            title: s.title,
            style: MusicShelfStyle::Cards,
            items: s
                .items
                .into_iter()
                .filter_map(|it| match it {
                    mchub_youtube::music::RawItem::Playlist(pl) => {
                        if !pl.id.is_empty() {
                            discovered_pl_ids.push(pl.id.clone());
                            Some(MusicItem::Playlist(MusicPlaylistSummary {
                                id: pl.id,
                                title: pl.title,
                                ..Default::default()
                            }))
                        } else {
                            None
                        }
                    }
                    _ => None,
                })
                .collect(),
            ..Default::default()
        })
        .collect();
    assert!(
        !discovered_pl_ids.is_empty(),
        "saved live mood_chill.json must expose mood playlist IDs dynamically"
    );

    let pl_val: Value = serde_json::from_str(include_str!(
        "../../../../mchub-youtube/src/music/fixtures/playlist.json"
    ))
    .expect("parse playlist.json");
    let raw_pl = mchub_youtube::music::parse_playlist(&discovered_pl_ids[0], &pl_val);
    let pl_tracks: Vec<MusicTrack> = raw_pl
        .tracks
        .into_iter()
        .take(15)
        .enumerate()
        .filter_map(|(i, t)| {
            let vid = t.video_id;
            if vid.is_empty() {
                return None;
            }
            Some(MusicTrack {
                track_ref: format!("yt:{vid}"),
                video_id: Some(vid),
                title: t.title,
                artists: if t.artists.is_empty() {
                    vec![MusicArtistRef {
                        id: Some(format!("UCMoodArt{i:02}")),
                        name: format!("Mood Artist {i}"),
                    }]
                } else {
                    t.artists
                        .into_iter()
                        .map(|a| MusicArtistRef {
                            id: a.id.or_else(|| Some(format!("UCMoodArt{i:02}"))),
                            name: a.name,
                        })
                        .collect()
                },
                duration_ms: t.duration_ms,
                genre: None, // live songs always have genre = None!
                ..Default::default()
            })
        })
        .collect();
    assert!(
        pl_tracks.len() >= 6,
        "saved live playlist.json must yield tracks with genre = None"
    );
    // Mint the first & last playlist tracks locally with genre=NULL so Alice likes track 0
    // and Bob likes the last track — proving per-user ordering of the shared mood pool!
    let alice_fav_vid = pl_tracks[0].video_id.clone().unwrap();
    let bob_fav_vid = pl_tracks.last().unwrap().video_id.clone().unwrap();
    let alice_fav_art = pl_tracks[0].artists[0]
        .id
        .clone()
        .unwrap_or_else(|| "UCMoodArt00".to_string());
    let bob_fav_art = pl_tracks.last().unwrap().artists[0]
        .id
        .clone()
        .unwrap_or_else(|| "UCMoodArt99".to_string());
    env.mint_track(
        "trk_mfav_a",
        &alice_fav_vid,
        &pl_tracks[0].title,
        &alice_fav_art,
        &pl_tracks[0].artists[0].name,
        "alb_mfav_a",
        "Mood A",
        "Ignored",
        2026,
        210_000,
        false,
    );
    env.mint_track(
        "trk_mfav_b",
        &bob_fav_vid,
        &pl_tracks.last().unwrap().title,
        &bob_fav_art,
        &pl_tracks.last().unwrap().artists[0].name,
        "alb_mfav_b",
        "Mood B",
        "Ignored",
        2026,
        210_000,
        false,
    );
    {
        let conn = env.db.conn().unwrap();
        conn.execute("UPDATE music_tracks SET genre = NULL", [])
            .unwrap();
    }
    for d in 1..=5 {
        let ts = format!("2026-12-{:02}T12:00:00.000Z", 16 + d);
        env.record_play("u_mood_a", "trk_mfav_a", &ts, 210_000, true);
        env.record_play("u_mood_b", "trk_mfav_b", &ts, 210_000, true);
    }
    env.set_track_state("u_mood_a", "trk_mfav_a", true, Some(5), false, 0);
    env.set_track_state("u_mood_b", "trk_mfav_b", true, Some(5), false, 0);

    let mut upstream = MockUpstream::new(Vec::new());
    upstream.moods_response = Some(MusicShelfPage {
        title: Some("Moods & Genres".into()),
        shelves: vec![MusicShelf {
            id: "moods_live".into(),
            title: "Moods & moments".into(),
            style: MusicShelfStyle::Chips,
            items: mood_items,
            ..Default::default()
        }],
        next_cursor: None,
    });
    upstream.mood_details.insert(
        chill_token.clone(),
        MusicShelfPage {
            title: Some("Chill".into()),
            shelves: chill_shelves,
            next_cursor: None,
        },
    );
    for pid in discovered_pl_ids.iter().take(3) {
        upstream.playlists.insert(
            pid.clone(),
            MusicPlaylistPage {
                playlist: MusicPlaylistSummary {
                    id: pid.clone(),
                    title: "Chill Playlist".into(),
                    ..Default::default()
                },
                items: pl_tracks
                    .iter()
                    .enumerate()
                    .map(|(i, t)| MusicPlaylistItem {
                        item_id: format!("ci_{i}"),
                        track: t.clone(),
                        added_by: None,
                        added_at: None,
                    })
                    .collect(),
                next_cursor: None,
                rules: None,
            },
        );
    }

    // 1. Alice loads For You: Chill appears from YTM mood playlists; missing Focus/Energy/LateNight are hidden!
    let fy_a = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_mood_a",
        false,
        false,
        now,
    )
    .await
    .unwrap();
    let slugs_a: Vec<&str> = fy_a.mixes.iter().map(|m| m.slug.as_str()).collect();
    assert!(
        slugs_a.contains(&"chill"),
        "Chill mix must appear when YTM returns matching Chill mood playlists: {slugs_a:?}"
    );
    assert!(
        !slugs_a.contains(&"focus")
            && !slugs_a.contains(&"energy")
            && !slugs_a.contains(&"late_night"),
        "Moods without matching YTM entries must be hidden: {slugs_a:?}"
    );
    assert!(
        upstream.all_background(),
        "mood fetches must use Lane::Background"
    );

    let chill_a = build_mix_detail(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_mood_a",
        MixKind::Chill,
        false,
        false,
        now,
    )
    .await
    .unwrap();
    let ids_a: Vec<&str> = chill_a
        .items
        .iter()
        .map(|i| i.track.track_ref.as_str())
        .collect();
    assert!(
        !ids_a.contains(&"trk_distract"),
        "title-word distractor track must NEVER appear in mood mix"
    );
    assert_eq!(
        ids_a[0], "trk_mfav_a",
        "Alice's favorite Chill playlist song should rank #1 for Alice"
    );
    assert!(chill_a.items.iter().all(|i| i.track.genre.is_none()));

    // 2. Bob loads Chill Mix: ZERO additional moods/mood_detail/playlist calls (shared cache!),
    //    yet Bob's favorite song ranks #1 for Bob (different per-user ordering)!
    let mood_calls_before_bob = upstream.calls_of("moods").len()
        + upstream.calls_of("mood_detail").len()
        + upstream.calls_of("playlist").len();
    let chill_b = build_mix_detail(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_mood_b",
        MixKind::Chill,
        false,
        false,
        now,
    )
    .await
    .unwrap();
    let mood_calls_after_bob = upstream.calls_of("moods").len()
        + upstream.calls_of("mood_detail").len()
        + upstream.calls_of("playlist").len();
    assert_eq!(
        mood_calls_before_bob, mood_calls_after_bob,
        "cached mood playlist pools must be shared across users with zero extra upstream calls"
    );
    let ids_b: Vec<&str> = chill_b
        .items
        .iter()
        .map(|i| i.track.track_ref.as_str())
        .collect();
    assert_eq!(
        ids_b[0], "trk_mfav_b",
        "Bob's favorite Chill playlist song should rank #1 for Bob"
    );
    assert_ne!(
        ids_a, ids_b,
        "shared mood pool must be ordered per user according to each person's taste"
    );
}

#[tokio::test]
async fn pressed_station_button_uses_foreground_lane_and_skips_daily_background_budget() {
    let env = TestEnv::new();
    env.add_user("u_stn_fg", "stnfg", "Station Listener");
    let now = fixed_utc(2026, 12, 23, 21, 0, 0);

    // Exhaust the user's daily background personalization budget (4/4) BEFORE pressing Station!
    for _ in 0..MAX_DAILY_UPSTREAM_CALLS_PER_USER {
        assert!(consume_daily_budget(&env.cache, "u_stn_fg", now));
    }
    assert!(
        !consume_daily_budget(&env.cache, "u_stn_fg", now),
        "daily background budget should be exhausted"
    );

    let mut upstream = MockUpstream::new(vec![
        MusicTrack {
            track_ref: "yt:StnSim00001".into(),
            video_id: Some("StnSim00001".into()),
            title: "Similar Artist Cut 1".into(),
            artists: vec![MusicArtistRef {
                id: Some("UCSimilar0001".into()),
                name: "Similar One".into(),
            }],
            duration_ms: Some(200_000),
            ..Default::default()
        },
        MusicTrack {
            track_ref: "yt:StnSim00002".into(),
            video_id: Some("StnSim00002".into()),
            title: "Similar Artist Cut 2".into(),
            artists: vec![MusicArtistRef {
                id: Some("UCSimilar0002".into()),
                name: "Similar Two".into(),
            }],
            duration_ms: Some(210_000),
            ..Default::default()
        },
    ]);
    upstream.artist_tracks = vec![MusicTrack {
        track_ref: "yt:ArtTop00001".into(),
        video_id: Some("ArtTop00001".into()),
        title: "Artist Top Song".into(),
        artists: vec![MusicArtistRef {
            id: Some("UCSeedArtist1".into()),
            name: "Seed Artist".into(),
        }],
        duration_ms: Some(195_000),
        ..Default::default()
    }];

    // Pressing Station on an artist works even with daily background budget exhausted,
    // uses Lane::Foreground, and mixes artist tracks + similar radio tracks!
    let art_page = build_station_tracks(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_stn_fg",
        "artist:UCSeedArtist1",
        None,
        false,
        now,
    )
    .await
    .unwrap();
    assert!(
        art_page
            .tracks
            .iter()
            .any(|t| t.track_ref == "yt:ArtTop00001")
            && art_page
                .tracks
                .iter()
                .any(|t| t.track_ref == "yt:StnSim00001"),
        "artist station must blend the artist's tracks with similar radio tracks: {:?}",
        art_page
            .tracks
            .iter()
            .map(|t| &t.track_ref)
            .collect::<Vec<_>>()
    );
    assert!(
        upstream
            .calls_of("artist")
            .iter()
            .all(|(_, l)| *l == Some(Lane::Foreground)),
        "pressed artist station must use Lane::Foreground"
    );
    assert!(
        upstream
            .calls_of("radio")
            .iter()
            .all(|(_, l)| *l == Some(Lane::Foreground)),
        "pressed station radio must use Lane::Foreground"
    );

    // Fresh user pressing Station must NOT touch their daily background budget!
    env.add_user("u_stn_fresh", "stnfresh", "Fresh Station Listener");
    let _ = build_station_tracks(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_stn_fresh",
        "track:yt:FreshSeed01",
        None,
        false,
        now,
    )
    .await
    .unwrap();
    let fresh_budget_key = format!("personal:budget:u_stn_fresh:{}", day_bucket(now));
    assert!(
        env.cache
            .get_music_kv_at(&fresh_budget_key, now.timestamp())
            .unwrap()
            .is_none(),
        "pressed station button must NOT consume any of the user's daily background budget"
    );
}

#[tokio::test]
async fn recently_played_groups_consecutive_album_and_playlist_runs() {
    let env = TestEnv::new();
    env.add_user("u_rp", "rp", "Recent Listener");
    env.add_user("u_other_pl", "otherpl", "Other User");
    seed_small_catalog(&env);
    // Add a third track to alb_a1 so we test 3-in-a-row album grouping too.
    env.mint_track(
        "trk_0009",
        "vidTrack009",
        "Tide Line",
        "art_a",
        "The Midnight Signal",
        "alb_a1",
        "Coastline",
        "Synthwave",
        2026,
        215_000,
        false,
    );

    // Create one playlist owned by u_rp and one private playlist owned by u_other_pl.
    {
        let conn = env.db.conn().unwrap();
        let created = "2026-12-20T00:00:00.000Z";
        conn.execute(
            "INSERT INTO music_playlists (id, user_id, kind, title, description, revision, created_at, updated_at)
             VALUES ('pl_drive', 'u_rp', 'user', 'Night Drive', 'Late highway tracks', 1, ?1, ?1)",
            params![created],
        )
        .unwrap();
        for (idx, tid) in ["trk_0003", "trk_0005", "trk_0006"].iter().enumerate() {
            conn.execute(
                "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
                 VALUES (?1, 'pl_drive', ?2, ?3, 'u_rp', ?4)",
                params![format!("pi_{idx}"), tid, idx as i64, created],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO music_playlists (id, user_id, kind, title, description, revision, created_at, updated_at)
             VALUES ('pl_secret', 'u_other_pl', 'user', 'Secret List', '', 1, ?1, ?1)",
            params![created],
        )
        .unwrap();
        for (idx, tid) in ["trk_0004", "trk_0008"].iter().enumerate() {
            conn.execute(
                "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
                 VALUES (?1, 'pl_secret', ?2, ?3, 'u_other_pl', ?4)",
                params![format!("pi_sec_{idx}"), tid, idx as i64, created],
            )
            .unwrap();
        }
    }

    // Chronological listening timeline (newest-first will appear first in recently_played):
    // 09:00-09:05: Another user's private playlist (must NOT leak as a Playlist card).
    env.record_play_with_source(
        "u_rp",
        "trk_0004",
        "2026-12-22T09:00:00.000Z",
        190_000,
        true,
        Some("playlist"),
        Some("pl_secret"),
    );
    env.record_play_with_source(
        "u_rp",
        "trk_0008",
        "2026-12-22T09:05:00.000Z",
        205_000,
        true,
        Some("playlist"),
        Some("pl_secret"),
    );
    // 10:00-10:05: Earlier Album A run (must be deduplicated against the newer 11:00 Album A run).
    env.record_play_with_source(
        "u_rp",
        "trk_0001",
        "2026-12-22T10:00:00.000Z",
        210_000,
        true,
        Some("album"),
        Some("alb_a1"),
    );
    env.record_play_with_source(
        "u_rp",
        "trk_0002",
        "2026-12-22T10:05:00.000Z",
        200_000,
        true,
        Some("album"),
        Some("alb_a1"),
    );
    // 10:20-10:30: 3 songs in a row from u_rp's playlist `pl_drive` -> ONE Playlist card.
    env.record_play_with_source(
        "u_rp",
        "trk_0003",
        "2026-12-22T10:20:00.000Z",
        240_000,
        true,
        Some("playlist"),
        Some("pl_drive"),
    );
    env.record_play_with_source(
        "u_rp",
        "trk_0005",
        "2026-12-22T10:25:00.000Z",
        260_000,
        true,
        Some("playlist"),
        Some("pl_drive"),
    );
    env.record_play_with_source(
        "u_rp",
        "trk_0006",
        "2026-12-22T10:30:00.000Z",
        180_000,
        true,
        Some("playlist"),
        Some("pl_drive"),
    );
    // 10:40-10:44: Same song played twice in a row (Repeat One) -> ONE Track card, not an Album card.
    env.record_play_with_source(
        "u_rp",
        "trk_0005",
        "2026-12-22T10:40:00.000Z",
        260_000,
        true,
        Some("search"),
        None,
    );
    env.record_play_with_source(
        "u_rp",
        "trk_0005",
        "2026-12-22T10:44:00.000Z",
        260_000,
        true,
        Some("search"),
        None,
    );
    // 11:00-11:08: 3 songs in a row from Album A (`alb_a1`) -> ONE Album card.
    env.record_play_with_source(
        "u_rp",
        "trk_0001",
        "2026-12-22T11:00:00.000Z",
        210_000,
        true,
        Some("album"),
        Some("alb_a1"),
    );
    env.record_play_with_source(
        "u_rp",
        "trk_0002",
        "2026-12-22T11:04:00.000Z",
        200_000,
        true,
        Some("album"),
        Some("alb_a1"),
    );
    env.record_play_with_source(
        "u_rp",
        "trk_0009",
        "2026-12-22T11:08:00.000Z",
        215_000,
        true,
        Some("album"),
        Some("alb_a1"),
    );

    let now = fixed_utc(2026, 12, 22, 12, 0, 0);
    let upstream = MockUpstream::new(Vec::new());
    let page = build_for_you_page(
        &env.db,
        &env.cache,
        &env.crypto,
        &upstream,
        "u_rp",
        false,
        false,
        now,
    )
    .await
    .unwrap();

    assert_eq!(
        page.recently_played.len(),
        5,
        "expected [Album(alb_a1), Track(trk_0005), Playlist(pl_drive), Track(trk_0008), Track(trk_0004)], got {:?}",
        page.recently_played
    );
    assert!(matches!(
        &page.recently_played[0],
        MusicItem::Album(alb) if alb.id == "alb_a1" && alb.title == "Coastline"
    ));
    assert!(matches!(
        &page.recently_played[1],
        MusicItem::Track(t) if t.track_ref == "trk_0005"
    ));
    assert!(matches!(
        &page.recently_played[2],
        MusicItem::Playlist(pl) if pl.id == "pl_drive" && pl.title == "Night Drive" && pl.track_count == 3
    ));
    // Another user's private playlist `pl_secret` must never appear as a Playlist card;
    // its plays fall back to standalone tracks (`trk_0008`, `trk_0004` are on different albums).
    assert!(matches!(
        &page.recently_played[3],
        MusicItem::Track(t) if t.track_ref == "trk_0008"
    ));
    assert!(matches!(
        &page.recently_played[4],
        MusicItem::Track(t) if t.track_ref == "trk_0004"
    ));
    assert!(
        !page
            .recently_played
            .iter()
            .any(|i| matches!(i, MusicItem::Playlist(pl) if pl.id == "pl_secret")),
        "another user's private playlist must never leak into Recently Played"
    );
}

fn make_mock_mood_upstream(delay: Duration, track_prefix: &str) -> MockUpstream {
    let mut upstream = MockUpstream::new(vec![MusicTrack {
        track_ref: format!("yt:{track_prefix}Rad01"),
        video_id: Some(format!("{track_prefix}Rad01")),
        title: format!("{track_prefix} Radio Song"),
        artists: vec![MusicArtistRef {
            id: Some("UCMockRad01".into()),
            name: "Radio Artist".into(),
        }],
        duration_ms: Some(190_000),
        genre: None,
        ..Default::default()
    }]);
    upstream.delay = delay;
    upstream.artist_tracks = vec![MusicTrack {
        track_ref: format!("yt:{track_prefix}Art01"),
        video_id: Some(format!("{track_prefix}Art01")),
        title: format!("{track_prefix} Artist Top"),
        artists: vec![MusicArtistRef {
            id: Some("art_a".into()),
            name: "The Midnight Signal".into(),
        }],
        duration_ms: Some(200_000),
        genre: None,
        ..Default::default()
    }];
    upstream.moods_response = Some(MusicShelfPage {
        title: Some("Moods & Genres".into()),
        shelves: vec![MusicShelf {
            id: "m_dir".into(),
            title: "Moods & moments".into(),
            style: MusicShelfStyle::Chips,
            items: vec![
                MusicItem::Mood(MusicMood {
                    id: "m_chill".into(),
                    title: "Chill".into(),
                    token: mchub_models::MusicSectionToken("tok_chill".into()),
                    tint: None,
                    art: None,
                }),
                MusicItem::Mood(MusicMood {
                    id: "m_focus".into(),
                    title: "Focus".into(),
                    token: mchub_models::MusicSectionToken("tok_focus".into()),
                    tint: None,
                    art: None,
                }),
            ],
            ..Default::default()
        }],
        next_cursor: None,
    });
    for (tok, pid, label) in [
        ("tok_chill", "VL_CHILL_BG", "Chill"),
        ("tok_focus", "VL_FOCUS_BG", "Focus"),
    ] {
        upstream.mood_details.insert(
            tok.to_string(),
            MusicShelfPage {
                title: Some(label.to_string()),
                shelves: vec![MusicShelf {
                    id: format!("sh_{tok}"),
                    title: format!("{label} Playlists"),
                    style: MusicShelfStyle::Cards,
                    items: vec![MusicItem::Playlist(MusicPlaylistSummary {
                        id: pid.to_string(),
                        title: format!("{label} Mix Playlist"),
                        ..Default::default()
                    })],
                    ..Default::default()
                }],
                next_cursor: None,
            },
        );
        let items: Vec<MusicPlaylistItem> = (0..6)
            .map(|i| MusicPlaylistItem {
                item_id: format!("{pid}_{i}"),
                track: MusicTrack {
                    track_ref: format!("yt:{track_prefix}{label}{i:02}"),
                    video_id: Some(format!("{track_prefix}{label}{i:02}")),
                    title: format!("{track_prefix} {label} Cut {i}"),
                    artists: vec![MusicArtistRef {
                        id: Some(format!("UC{label}A{i:02}")),
                        name: format!("{label} Artist {i}"),
                    }],
                    duration_ms: Some(200_000),
                    genre: None,
                    ..Default::default()
                },
                added_by: None,
                added_at: None,
            })
            .collect();
        upstream.playlists.insert(
            pid.to_string(),
            MusicPlaylistPage {
                playlist: MusicPlaylistSummary {
                    id: pid.to_string(),
                    title: format!("{label} Mix Playlist"),
                    ..Default::default()
                },
                items,
                next_cursor: None,
                rules: None,
            },
        );
    }
    upstream
}

#[tokio::test]
async fn for_you_never_waits_for_slow_30s_upstream_and_shutdown_stops_tasks() {
    let env = TestEnv::new();
    env.add_user("u_slow", "slow", "Slow Upstream Listener");
    seed_small_catalog(&env);
    env.record_play(
        "u_slow",
        "trk_0001",
        "2026-12-22T10:00:00.000Z",
        210_000,
        true,
    );
    let now = fixed_utc(2026, 12, 23, 12, 0, 0);

    let coord = Arc::new(PersonalRefreshCoordinator::new());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let slow_upstream = Arc::new(make_mock_mood_upstream(Duration::from_secs(30), "Slow"));

    let t0 = std::time::Instant::now();
    let (page, spawned) = for_you_page_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        Arc::clone(&slow_upstream),
        "u_slow",
        false,
        || false,
        shutdown_rx,
        |_| {},
        |_| {},
        now,
    )
    .await
    .unwrap();
    let elapsed = t0.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "/for-you waited {elapsed:?} on a 30s upstream; must answer immediately!"
    );
    assert!(!page.recently_played.is_empty());
    assert!(
        spawned.mood_task.is_some() && spawned.personal_task.is_some(),
        "missing pools must trigger background refresh tasks"
    );
    assert!(coord.is_mood_refresh_active());
    assert!(coord.is_user_refresh_active("u_slow"));

    // Shutdown must cancel the 30s in-flight background tasks immediately!
    let cancel_t0 = std::time::Instant::now();
    let _ = shutdown_tx.send(true);
    let (m_added, p_added) = spawned.join_all().await;
    let cancel_elapsed = cancel_t0.elapsed();
    assert!(
        cancel_elapsed < Duration::from_secs(1),
        "shutdown took {cancel_elapsed:?} to stop 30s background tasks"
    );
    assert_eq!(m_added, 0);
    assert_eq!(p_added, 0);
    assert!(!coord.is_mood_refresh_active());
    assert!(!coord.is_user_refresh_active("u_slow"));
}

#[tokio::test]
async fn concurrent_requests_from_two_users_start_one_shared_mood_task_and_one_personal_task_per_user(
) {
    let env = TestEnv::new();
    env.add_user("u_c1", "c1", "Concurrent One");
    env.add_user("u_c2", "c2", "Concurrent Two");
    seed_small_catalog(&env);
    env.record_play(
        "u_c1",
        "trk_0001",
        "2026-12-22T10:00:00.000Z",
        210_000,
        true,
    );
    env.record_play(
        "u_c2",
        "trk_0003",
        "2026-12-22T10:00:00.000Z",
        240_000,
        true,
    );
    let now = fixed_utc(2026, 12, 23, 12, 0, 0);

    let coord = Arc::new(PersonalRefreshCoordinator::new());
    let (_shutdown_tx, shutdown_rx) = watch::channel(false);
    let (gate_tx, gate_rx) = watch::channel(false);
    let mut mock_up = make_mock_mood_upstream(Duration::ZERO, "Conc");
    mock_up.gate = Some(gate_rx);
    let upstream = Arc::new(mock_up);
    let notified_mood: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let notified_personal: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let req = |uid: &'static str| {
        let db = env.db.clone();
        let cache = env.cache.clone();
        let crypto = env.crypto.clone();
        let coord = Arc::clone(&coord);
        let up = Arc::clone(&upstream);
        let rx = shutdown_rx.clone();
        let nm = Arc::clone(&notified_mood);
        let np = Arc::clone(&notified_personal);
        async move {
            for_you_page_with(
                &db,
                &cache,
                &crypto,
                &coord,
                up,
                uid,
                false,
                || false,
                rx,
                move |waiters| nm.lock().unwrap().extend(waiters.iter().cloned()),
                move |u| np.lock().unwrap().push(u.to_string()),
                now,
            )
            .await
            .unwrap()
        }
    };

    // Fire two users x two concurrent requests at once (4 simultaneous `/for-you` calls).
    let ((_, s1), (_, s2), (_, s3), (_, s4)) =
        tokio::join!(req("u_c1"), req("u_c1"), req("u_c2"), req("u_c2"));

    let all = [s1, s2, s3, s4];
    let mood_tasks_started = all.iter().filter(|s| s.mood_task.is_some()).count();
    let personal_tasks_started = all.iter().filter(|s| s.personal_task.is_some()).count();
    assert_eq!(
        mood_tasks_started, 1,
        "four concurrent requests from two users must start strictly ONE shared mood task"
    );
    assert_eq!(
        personal_tasks_started, 2,
        "two users x two concurrent requests must start strictly ONE personal task per user"
    );

    let _ = gate_tx.send(true);
    for s in all {
        let _ = s.join_all().await;
    }
    assert_eq!(
        upstream.calls_of("moods").len(),
        1,
        "moods directory must be fetched strictly once"
    );
    let mood_notified = notified_mood.lock().unwrap().clone();
    assert!(
        mood_notified.iter().any(|u| u == "u_c1") && mood_notified.iter().any(|u| u == "u_c2"),
        "both waiting users must be notified when shared mood task finishes: {mood_notified:?}"
    );
    let pers_notified = notified_personal.lock().unwrap().clone();
    assert!(pers_notified.iter().any(|u| u == "u_c1"));
    assert!(pers_notified.iter().any(|u| u == "u_c2"));
}

#[tokio::test]
async fn throttled_starts_zero_background_tasks() {
    let env = TestEnv::new();
    env.add_user("u_thr", "thr", "Throttled Listener");
    seed_small_catalog(&env);
    env.record_play(
        "u_thr",
        "trk_0001",
        "2026-12-22T10:00:00.000Z",
        210_000,
        true,
    );
    let now = fixed_utc(2026, 12, 23, 12, 0, 0);

    let coord = Arc::new(PersonalRefreshCoordinator::new());
    let (_tx, rx) = watch::channel(false);
    let upstream = Arc::new(make_mock_mood_upstream(Duration::ZERO, "Thr"));

    let (_page, spawned_fy) = for_you_page_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        Arc::clone(&upstream),
        "u_thr",
        false,
        || true, // throttled!
        rx.clone(),
        |_| {},
        |_| {},
        now,
    )
    .await
    .unwrap();
    assert!(
        spawned_fy.mood_task.is_none(),
        "throttled must start no mood task"
    );
    assert!(
        spawned_fy.personal_task.is_none(),
        "throttled must start no personal task"
    );

    let (mix, spawned_mix) = mix_detail_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        Arc::clone(&upstream),
        "u_thr",
        MixKind::Chill,
        false,
        || true, // throttled!
        rx,
        |_| {},
        |_| {},
        now,
    )
    .await
    .unwrap();
    assert!(spawned_mix.mood_task.is_none());
    assert!(mix.items.is_empty());
    assert!(mix
        .playlist
        .description
        .starts_with("Getting this mix ready"));
    assert_eq!(
        upstream.call_count(),
        0,
        "throttled must make zero upstream calls"
    );
}

#[tokio::test]
async fn stale_mood_and_personal_pools_are_served_immediately_and_replaced_in_background() {
    let env = TestEnv::new();
    env.add_user("u_stale", "stale", "Stale Listener");
    seed_small_catalog(&env);
    env.record_play(
        "u_stale",
        "trk_0001",
        "2026-12-22T10:00:00.000Z",
        210_000,
        true,
    );

    let t_old = fixed_utc(2026, 12, 20, 12, 0, 0);
    let t_now = fixed_utc(2026, 12, 23, 12, 0, 0); // 72h later: past 24h fresh TTL, inside 7d stale retention!

    // Seed an expired-but-retained stale Chill mood pool & stale moods directory at `t_old`.
    let stale_track = MusicTrack {
        track_ref: "yt:StaleChill01".into(),
        video_id: Some("StaleChill01".into()),
        title: "Stale Chill Song".into(),
        artists: vec![MusicArtistRef {
            id: Some("UCStaleChill".into()),
            name: "Stale Chill Artist".into(),
        }],
        duration_ms: Some(200_000),
        genre: None,
        ..Default::default()
    };
    write_stale_kv(
        &env.cache,
        "personal:mood_pool:chill",
        "personal_mood_pool",
        &CachedMoodPoolEntry::Hit(vec![stale_track]),
        ARTIST_CACHE_TTL,
        STALE_RETENTION_TTL,
        t_old.timestamp(),
    );

    let coord = Arc::new(PersonalRefreshCoordinator::new());
    let (_tx, rx) = watch::channel(false);
    let upstream = Arc::new(make_mock_mood_upstream(Duration::ZERO, "Fresh"));

    // 1. Immediate `/mixes/chill` serves the STALE track right away while spawning a refresh!
    let (stale_mix, spawned) = mix_detail_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        Arc::clone(&upstream),
        "u_stale",
        MixKind::Chill,
        false,
        || false,
        rx.clone(),
        |_| {},
        |_| {},
        t_now,
    )
    .await
    .unwrap();
    assert_eq!(stale_mix.items.len(), 1);
    assert_eq!(stale_mix.items[0].track.track_ref, "yt:StaleChill01");
    assert!(
        spawned.mood_task.is_some(),
        "stale mood pool must trigger background replacement task"
    );

    // 2. Once background task completes, the fresh tracks replace the stale pool!
    let (added_m, _) = spawned.join_all().await;
    assert!(added_m >= 1);

    let (fresh_mix, spawned2) = mix_detail_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        Arc::clone(&upstream),
        "u_stale",
        MixKind::Chill,
        false,
        || false,
        rx,
        |_| {},
        |_| {},
        t_now,
    )
    .await
    .unwrap();
    assert!(
        spawned2.mood_task.is_none(),
        "freshly replaced mood pool must not re-spawn task"
    );
    assert!(fresh_mix.items.len() >= 6);
    assert!(
        fresh_mix
            .items
            .iter()
            .all(|i| i.track.track_ref.starts_with("yt:FreshChill")),
        "stale track must be replaced by fresh tracks: {:?}",
        fresh_mix
            .items
            .iter()
            .map(|i| &i.track.track_ref)
            .collect::<Vec<_>>()
    );
}

#[tokio::test]
async fn missing_mood_mix_returns_getting_ready_then_fills_when_task_completes() {
    let env = TestEnv::new();
    env.add_user("u_warm", "warm", "Warm Mix User");
    let now = fixed_utc(2026, 12, 23, 12, 0, 0);

    let coord = Arc::new(PersonalRefreshCoordinator::new());
    let (_tx, rx) = watch::channel(false);
    let upstream = Arc::new(make_mock_mood_upstream(Duration::ZERO, "Ready"));
    let notified: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let n_clone = Arc::clone(&notified);

    // Request Chill mix when nothing is cached yet -> immediate non-error "Getting this mix ready".
    let (first, spawned) = mix_detail_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        Arc::clone(&upstream),
        "u_warm",
        MixKind::Chill,
        false,
        || false,
        rx.clone(),
        move |waiters| n_clone.lock().unwrap().extend(waiters.iter().cloned()),
        |_| {},
        now,
    )
    .await
    .unwrap();
    assert!(first.items.is_empty());
    assert!(
        first
            .playlist
            .description
            .starts_with("Getting this mix ready"),
        "missing mood mix must report 'Getting this mix ready', got: {}",
        first.playlist.description
    );
    assert!(first.playlist.updated_at.is_none());
    assert!(spawned.mood_task.is_some());

    let (added_m, _) = spawned.join_all().await;
    assert!(added_m >= 1);
    assert!(
        notified.lock().unwrap().iter().any(|u| u == "u_warm"),
        "waiting user must be notified when mix finishes warming"
    );

    let (filled, spawned2) = mix_detail_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        upstream,
        "u_warm",
        MixKind::Chill,
        false,
        || false,
        rx,
        |_| {},
        |_| {},
        now,
    )
    .await
    .unwrap();
    assert!(spawned2.mood_task.is_none());
    assert_eq!(filled.items.len(), 6);
    assert!(filled.playlist.updated_at.is_some());
}

#[tokio::test]
async fn for_you_performance_under_300ms_with_20000_songs_and_under_50ms_unchanged() {
    let env = TestEnv::new();
    env.add_user("u_20k", "u20k", "Big Catalog Listener");
    let now = fixed_utc(2026, 12, 23, 12, 0, 0);

    // Seed 20,000 tracks across 200 artists & 1,000 albums + 200 user plays & 800 library tracks.
    {
        let mut conn = env.db.conn().unwrap();
        let tx = conn.transaction().unwrap();
        let created = "2026-12-01T00:00:00.000Z";
        for a in 0..200u32 {
            let aid = format!("art_20k_{a:03}");
            let aname = format!("Artist {a:03}");
            tx.execute(
                "INSERT INTO music_artists (id, name, sort_name, updated_at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![&aid, &aname, music_sort_key(&aname), created],
            )
            .unwrap();
        }
        for al in 0..1_000u32 {
            let alid = format!("alb_20k_{al:04}");
            let title = format!("Album {al:04}");
            let aname = format!("Artist {:03}", al % 200);
            tx.execute(
                "INSERT INTO music_albums (id, title, sort_title, primary_artist, kind, year, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 'album', 2025, ?5)",
                params![&alid, &title, music_sort_key(&title), &aname, created],
            )
            .unwrap();
        }
        for i in 0..20_000u32 {
            let tid = format!("trk_20k_{i:05}");
            let title = format!("Song {i:05}");
            let alid = format!("alb_20k_{:04}", i % 1_000);
            let aid = format!("art_20k_{:03}", i % 200);
            let aname = format!("Artist {:03}", i % 200);
            tx.execute(
                "INSERT INTO music_tracks (id, title, sort_title, album_id, duration_ms, explicit, year, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, 210000, 0, 2025, ?5, ?5)",
                params![&tid, &title, music_sort_key(&title), &alid, created],
            )
            .unwrap();
            tx.execute(
                "INSERT INTO music_track_artists (track_id, position, artist_id, name)
                 VALUES (?1, 0, ?2, ?3)",
                params![&tid, &aid, &aname],
            )
            .unwrap();
            if i < 800 {
                tx.execute(
                    "INSERT INTO music_library_tracks (user_id, track_id, added_at)
                     VALUES ('u_20k', ?1, ?2)",
                    params![&tid, created],
                )
                .unwrap();
            }
            if i < 200 {
                let ts = format!("2026-12-{:02}T{:02}:00:00.000Z", 1 + (i % 20), i % 24);
                tx.execute(
                    "INSERT INTO music_plays (user_id, track_id, played_at, ms_played, completed, source_kind, source_id)
                     VALUES ('u_20k', ?1, ?2, 210000, 1, 'album', ?3)",
                    params![&tid, &ts, &alid],
                )
                .unwrap();
            }
        }
        tx.commit().unwrap();
    }

    let coord = Arc::new(PersonalRefreshCoordinator::new());
    let (_tx, rx) = watch::channel(false);
    let upstream = Arc::new(MockUpstream::new(Vec::new()));

    // Cold build over 20,000 tracks (throttled=true so we measure pure DB + assembly).
    let t_cold = std::time::Instant::now();
    let (page1, _) = for_you_page_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        Arc::clone(&upstream),
        "u_20k",
        false,
        || true,
        rx.clone(),
        |_| {},
        |_| {},
        now,
    )
    .await
    .unwrap();
    let cold_ms = t_cold.elapsed().as_millis();

    // Warm unchanged build (memo hit).
    let t_warm = std::time::Instant::now();
    let (page2, _) = for_you_page_with(
        &env.db,
        &env.cache,
        &env.crypto,
        &coord,
        upstream,
        "u_20k",
        false,
        || true,
        rx,
        |_| {},
        |_| {},
        now,
    )
    .await
    .unwrap();
    let warm_ms = t_warm.elapsed().as_millis();

    eprintln!("20,000-song /for-you benchmark: cold={cold_ms}ms, unchanged={warm_ms}ms");
    assert_eq!(page1, page2);
    assert!(!page1.recently_played.is_empty());
    assert!(!page1.top_picks.is_empty());
    // Strict 300ms / 50ms SLA in release builds; allow headroom for unoptimized debug under heavy host load.
    let cold_limit_ms: u128 = if cfg!(debug_assertions) { 1_500 } else { 300 };
    let warm_limit_ms: u128 = if cfg!(debug_assertions) { 150 } else { 50 };
    assert!(
        cold_ms < cold_limit_ms,
        "cold /for-you with 20,000 songs took {cold_ms}ms (limit < {cold_limit_ms}ms)"
    );
    assert!(
        warm_ms < warm_limit_ms,
        "unchanged /for-you took {warm_ms}ms (limit < {warm_limit_ms}ms)"
    );
}

#[tokio::test]
async fn daily_mood_prep_only_runs_when_music_used_in_last_7_days() {
    let env = TestEnv::new();
    env.add_user("u_act", "act", "Active Listener");
    seed_small_catalog(&env);
    let now = fixed_utc(2026, 12, 23, 12, 0, 0);

    {
        let conn = env.db.conn().unwrap();
        assert!(
            !has_recent_music_activity(&conn, now).unwrap(),
            "empty music tables must report no recent activity"
        );
    }

    // Old play 14 days ago -> still NOT active within 7 days!
    env.record_play(
        "u_act",
        "trk_0001",
        "2026-12-09T10:00:00.000Z",
        210_000,
        true,
    );
    {
        let conn = env.db.conn().unwrap();
        assert!(
            !has_recent_music_activity(&conn, now).unwrap(),
            "play older than 7 days must not trigger daily mood prep"
        );
    }

    // Play 2 days ago -> active within 7 days!
    env.record_play(
        "u_act",
        "trk_0001",
        "2026-12-21T10:00:00.000Z",
        210_000,
        true,
    );
    {
        let conn = env.db.conn().unwrap();
        assert!(
            has_recent_music_activity(&conn, now).unwrap(),
            "play within last 7 days must enable daily mood prep"
        );
    }

    // Verify jitter bounds.
    for s in 0..20u64 {
        let d = daily_mood_prep_jitter_secs(s, 600, 2_700);
        assert!((600..=2_700).contains(&d));
    }
}
