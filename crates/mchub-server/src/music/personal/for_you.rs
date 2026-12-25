use super::*;

// =============================================================================================
// For You Page Builder (Top Picks, Recently Played, Heavy Rotation, Mixes, Stations, More Like X)
// =============================================================================================

/// Non-blocking `For You` page builder: ALWAYS answers immediately from SQLite and existing
/// `music_kv_cache` entries (including stale pools), never awaiting YouTube Music, and spawns at
/// most one shared mood task per server and one personal refresh task per user in the background.
#[allow(clippy::too_many_arguments)]
pub(super) async fn for_you_page_with<U, T, NM, NP>(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    coordinator: &Arc<PersonalRefreshCoordinator>,
    upstream: Arc<U>,
    user_id: &str,
    demo_mode: bool,
    is_throttled: T,
    shutdown: watch::Receiver<bool>,
    on_mood_added: NM,
    on_personal_added: NP,
    now: DateTime<Utc>,
) -> ApiResult<(MusicForYouPage, ForYouSpawnedTasks)>
where
    U: PersonalUpstream + 'static,
    T: Fn() -> bool + Send + Sync + Clone + 'static,
    NM: Fn(&[String]) + Send + Sync + 'static,
    NP: Fn(&str) + Send + Sync + 'static,
{
    let db_c = db.clone();
    let cache_c = cache.clone();
    let crypto_c = crypto.clone();
    let coord_c = Arc::clone(coordinator);
    let uid = user_id.to_string();

    let (page, mood_plan, personal_plan) = blocking(move || {
        let conn = db_c.conn()?;
        let cache_gen = coord_c.cache_generation();
        let fp = compute_for_you_fingerprint(&conn, &uid, demo_mode, cache_gen, now)?;

        // Fast path (<50 ms when nothing changed): verify memo hit, still inspect cache plan
        // cheaply so expired pools trigger background refresh without rebuilding SQLite profile.
        if let Some((memo_page, memo_personal_plan)) = coord_c.get_memo(&uid, &fp) {
            let (_, mood_plan) = read_cached_shared_mood_pools(&cache_c, now);
            return Ok((memo_page, mood_plan, memo_personal_plan));
        }

        let profile = load_user_profile(&conn, &crypto_c, &uid, now)?;
        let (mut upstream_tracks, artist_snippets, personal_plan) =
            read_cached_personal_upstream_pool(&cache_c, &profile, &uid, now);
        if !upstream_tracks.is_empty() {
            store::annotate(&conn, &uid, &mut upstream_tracks)?;
        }

        let (mut mood_pools, mood_plan) = read_cached_shared_mood_pools(&cache_c, now);
        for tracks in mood_pools.values_mut() {
            if !tracks.is_empty() {
                store::annotate(&conn, &uid, tracks)?;
            }
        }

        let page = assemble_for_you_sync(
            &conn,
            &crypto_c,
            &profile,
            &upstream_tracks,
            &artist_snippets,
            &mood_pools,
            &uid,
            demo_mode,
            now,
        )?;
        coord_c.put_memo(&uid, fp, page.clone(), personal_plan.clone());
        Ok((page, mood_plan, personal_plan))
    })
    .await?;

    let mut spawned = ForYouSpawnedTasks::default();
    if mood_plan.needs_refresh() {
        spawned.mood_task = coordinator.try_spawn_shared_mood_refresh(
            cache.clone(),
            Arc::clone(&upstream),
            user_id.to_string(),
            None,
            is_throttled.clone(),
            shutdown.clone(),
            on_mood_added,
            now,
        );
    }
    if personal_plan.needs_refresh() {
        spawned.personal_task = coordinator.try_spawn_user_personal_refresh(
            cache.clone(),
            upstream,
            user_id.to_string(),
            personal_plan,
            is_throttled,
            shutdown,
            on_personal_added,
            now,
        );
    }

    Ok((page, spawned))
}

fn extract_playlist_source_id<'a>(
    source_kind: Option<&'a str>,
    source_id: Option<&'a str>,
) -> Option<&'a str> {
    let kind = source_kind.map(str::trim)?;
    let sid = source_id.map(str::trim).filter(|s| !s.is_empty())?;
    match kind {
        "playlist" => Some(sid),
        "chat" | "library" => sid.strip_prefix("playlist:").filter(|s| !s.is_empty()),
        _ => None,
    }
}

fn extract_explicit_album_source_id<'a>(
    source_kind: Option<&'a str>,
    source_id: Option<&'a str>,
) -> Option<&'a str> {
    let kind = source_kind.map(str::trim)?;
    let sid = source_id.map(str::trim).filter(|s| !s.is_empty())?;
    match kind {
        "album" => Some(sid),
        "chat" | "library" => sid.strip_prefix("album:").filter(|s| !s.is_empty()),
        _ => None,
    }
}

fn build_recently_played_items<F>(
    profile: &UserProfile,
    albums_map: &HashMap<String, MusicAlbumSummary>,
    playlists_map: &HashMap<String, MusicPlaylistSummary>,
    album_eligible: F,
) -> Vec<MusicItem>
where
    F: Fn(&MusicAlbumSummary) -> bool,
{
    struct EligiblePlay<'a> {
        track: &'a MusicTrack,
        playlist_id: Option<&'a str>,
        album_id: Option<&'a str>,
    }

    let mut eligible: Vec<EligiblePlay<'_>> = Vec::new();
    for p in &profile.plays {
        let Some(track) = profile.tracks.get(&p.track_id) else {
            continue;
        };
        if !is_counted_play(p.ms_played, p.completed, track.duration_ms) {
            continue;
        }
        if track.state.hidden || track.state.unavailable {
            continue;
        }
        if track.explicit && !profile.prefs.allow_explicit {
            continue;
        }
        let playlist_id =
            extract_playlist_source_id(p.source_kind.as_deref(), p.source_id.as_deref())
                .filter(|pid| playlists_map.contains_key(*pid));
        let explicit_album =
            extract_explicit_album_source_id(p.source_kind.as_deref(), p.source_id.as_deref())
                .filter(|aid| albums_map.get(*aid).is_some_and(&album_eligible));
        let track_album = track
            .album
            .as_ref()
            .and_then(|a| a.id.as_deref())
            .map(str::trim)
            .filter(|aid| !aid.is_empty() && albums_map.get(*aid).is_some_and(&album_eligible));
        eligible.push(EligiblePlay {
            track,
            playlist_id,
            album_id: explicit_album.or(track_album),
        });
    }

    let mut recently_played: Vec<MusicItem> = Vec::new();
    let mut seen_recent: HashSet<String> = HashSet::new();
    let mut i = 0usize;

    while i < eligible.len() && recently_played.len() < RECENTLY_PLAYED_CAP {
        // 1. Several distinct songs in a row from the same accessible playlist -> one Playlist card.
        if let Some(pid) = eligible[i].playlist_id {
            let mut end = i + 1;
            let mut distinct_tracks: HashSet<&str> = HashSet::new();
            distinct_tracks.insert(eligible[i].track.track_ref.as_str());
            while end < eligible.len() && eligible[end].playlist_id == Some(pid) {
                distinct_tracks.insert(eligible[end].track.track_ref.as_str());
                end += 1;
            }
            if end - i >= 2 && distinct_tracks.len() >= 2 {
                if seen_recent.insert(format!("pl:{pid}")) {
                    if let Some(pl) = playlists_map.get(pid) {
                        recently_played.push(MusicItem::Playlist(pl.clone()));
                    }
                }
                i = end;
                continue;
            }
        }

        // 2. Several distinct songs in a row from the same album (not part of a playlist run) -> one Album card.
        if eligible[i].playlist_id.is_none() {
            if let Some(aid) = eligible[i].album_id {
                let mut end = i + 1;
                let mut distinct_tracks: HashSet<&str> = HashSet::new();
                distinct_tracks.insert(eligible[i].track.track_ref.as_str());
                while end < eligible.len()
                    && eligible[end].playlist_id.is_none()
                    && eligible[end].album_id == Some(aid)
                {
                    distinct_tracks.insert(eligible[end].track.track_ref.as_str());
                    end += 1;
                }
                if end - i >= 2 && distinct_tracks.len() >= 2 {
                    if seen_recent.insert(format!("alb:{aid}")) {
                        if let Some(alb) = albums_map.get(aid) {
                            recently_played.push(MusicItem::Album(alb.clone()));
                        }
                    }
                    i = end;
                    continue;
                }
            }
        }

        // 3. Single standalone play (or Repeat-One on one song) -> one deduplicated Track card.
        let trk = eligible[i].track;
        if seen_recent.insert(format!("trk:{}", trk.track_ref)) {
            recently_played.push(MusicItem::Track(trk.clone()));
        }
        i += 1;
    }

    recently_played
}

#[allow(clippy::too_many_arguments)]
fn assemble_for_you_sync(
    conn: &Connection,
    crypto: &Crypto,
    profile: &UserProfile,
    upstream_tracks: &[MusicTrack],
    artist_snippets: &HashMap<String, CachedArtistSnippet>,
    mood_pools: &HashMap<MixKind, Vec<MusicTrack>>,
    user_id: &str,
    demo_mode: bool,
    now: DateTime<Utc>,
) -> ApiResult<MusicForYouPage> {
    let day = day_bucket(now);
    let day_seed = deterministic_seed(user_id, "for_you", &day);

    // Load albums in batch for Recently Played grouping, Top Picks, Heavy Rotation, and More Like X
    // (top affinity albums + recent-play albums + bounded weekly user-seeded catalogue sample).
    let preferred_album_artists = profile.top_seed_artists(12);
    let mut ranked_affinity_albums: Vec<(&String, i64)> = profile
        .album_affinity
        .iter()
        .map(|(k, &v)| (k, v))
        .collect();
    ranked_affinity_albums.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    ranked_affinity_albums.truncate(80);
    let mut seen_album_ids: HashSet<String> = HashSet::with_capacity(180);
    let mut album_ids: Vec<String> = Vec::with_capacity(180);
    for (aid, _) in ranked_affinity_albums {
        if seen_album_ids.insert(aid.clone()) {
            album_ids.push(aid.clone());
        }
    }
    let mut recent_album_added = 0usize;
    for p in profile.plays.iter().take(120) {
        if recent_album_added >= 40 {
            break;
        }
        if let Some(aid) =
            extract_explicit_album_source_id(p.source_kind.as_deref(), p.source_id.as_deref())
        {
            if seen_album_ids.insert(aid.to_string()) {
                album_ids.push(aid.to_string());
                recent_album_added += 1;
            }
        }
        if let Some(aid) = profile
            .tracks
            .get(&p.track_id)
            .and_then(|t| t.album.as_ref())
            .and_then(|a| a.id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if seen_album_ids.insert(aid.to_string()) {
                album_ids.push(aid.to_string());
                recent_album_added += 1;
            }
        }
    }
    for aid in load_discovery_pool_album_ids(conn, user_id, &preferred_album_artists, now, 60)? {
        if seen_album_ids.insert(aid.clone()) {
            album_ids.push(aid);
        }
    }
    let albums_map = load_albums_batch(conn, crypto, user_id, &album_ids)?;

    // Pre-index track-level album eligibility in O(tracks) so `album_eligible` is O(1) per album.
    let mut album_track_status: HashMap<&str, (bool, bool)> = HashMap::new();
    for t in profile.tracks.values() {
        if let Some(aid) = t.album.as_ref().and_then(|a| a.id.as_deref()) {
            let entry = album_track_status.entry(aid).or_insert((false, false));
            entry.0 = true;
            if profile.is_track_eligible(t) {
                entry.1 = true;
            }
        }
    }
    let album_eligible = |alb: &MusicAlbumSummary| -> bool {
        if alb.explicit && !profile.prefs.allow_explicit {
            return false;
        }
        match album_track_status.get(alb.id.as_str()) {
            Some(&(saw_track, any_ok)) => !saw_track || any_ok,
            None => true,
        }
    };

    // Lazily load accessible playlists only when recent plays reference a playlist source.
    let has_playlist_plays = profile.plays.iter().any(|p| {
        extract_playlist_source_id(p.source_kind.as_deref(), p.source_id.as_deref()).is_some()
    });
    let playlists_map: HashMap<String, MusicPlaylistSummary> = if has_playlist_plays {
        crate::music::playlists::list_playlists_for_user(conn, crypto, user_id)?
            .into_iter()
            .map(|pl| (pl.id.clone(), pl))
            .collect()
    } else {
        HashMap::new()
    };

    // 1. Recently Played: groups consecutive multi-song runs from the same playlist or album into
    //    one card while keeping standalone songs as Track cards (deduplicated, newest first).
    let recently_played =
        build_recently_played_items(profile, &albums_map, &playlists_map, album_eligible);

    // 2. Top Picks: deterministic daily blend of user's affinity albums, favorite-artist albums,
    //    and albums/top songs from warmed picked-artist pages (including on a brand-new empty DB!).
    let mut top_pick_candidates: Vec<(i64, MusicAlbumSummary)> = Vec::new();
    let mut seen_top_album_ids: HashSet<String> = HashSet::new();
    for alb in albums_map.values() {
        if !album_eligible(alb) {
            continue;
        }
        let direct_aff = profile.album_affinity.get(&alb.id).copied().unwrap_or(0);
        let artist_aff = alb
            .artists
            .iter()
            .filter_map(|a| {
                a.id.as_deref()
                    .and_then(|id| profile.artist_affinity.get(id))
            })
            .copied()
            .max()
            .unwrap_or(0);
        let mut score = direct_aff + artist_aff / 2;
        if alb.favorite {
            score += 1_500;
        }
        // Slight boost for albums by favorite artists not yet in library so Top Picks stay fresh!
        if artist_aff > 0 && !alb.in_library {
            score += 900;
        }
        let jitter = (deterministic_tie_break(day_seed, &alb.id) % 700) as i64;
        if score > 0 && seen_top_album_ids.insert(alb.id.clone()) {
            top_pick_candidates.push((score + jitter, alb.clone()));
        }
    }
    // Include albums from warmed artist snippets (first-evening onboarding picks + top artists)
    // so Top Picks populates on an empty DB without requiring plays or local album rows first.
    let mut snippet_ids_sorted: Vec<&String> = artist_snippets.keys().collect();
    snippet_ids_sorted.sort();
    for arid in snippet_ids_sorted {
        let Some(snippet) = artist_snippets.get(arid) else {
            continue;
        };
        let artist_aff = profile
            .artist_affinity
            .get(arid)
            .copied()
            .unwrap_or(1_500)
            .max(1_500);
        for (idx, alb) in snippet.albums.iter().enumerate() {
            if (alb.explicit && !profile.prefs.allow_explicit)
                || !seen_top_album_ids.insert(alb.id.clone())
            {
                continue;
            }
            let year_bonus = i64::from(alb.year.unwrap_or(2020)) * 2;
            let pos_bonus = (6i64 - (idx as i64).min(6)) * 120;
            let jitter = (deterministic_tie_break(day_seed, &alb.id) % 700) as i64;
            top_pick_candidates.push((
                artist_aff / 2 + 900 + year_bonus + pos_bonus + jitter,
                alb.clone(),
            ));
        }
    }
    // Cold-start fallback: deterministic catalog selection if user has no affinity yet.
    if top_pick_candidates.is_empty() {
        for alb in albums_map.values() {
            if !album_eligible(alb) || !seen_top_album_ids.insert(alb.id.clone()) {
                continue;
            }
            let year_bonus = i64::from(alb.year.unwrap_or(2020)) * 2;
            let jitter = (deterministic_tie_break(day_seed, &alb.id) % 1_000) as i64;
            top_pick_candidates.push((year_bonus + jitter, alb.clone()));
        }
    }
    top_pick_candidates.sort_by(|a, b| {
        b.0.cmp(&a.0).then_with(|| {
            deterministic_tie_break(day_seed, &a.1.id)
                .cmp(&deterministic_tie_break(day_seed, &b.1.id))
        })
    });
    // Cap at 2 albums per primary artist on pass 1 so Top Picks reflects all picked artists.
    let mut top_picks: Vec<MusicItem> = Vec::with_capacity(TOP_PICKS_CAP);
    let mut artist_pick_counts: HashMap<String, usize> = HashMap::new();
    let mut overflow_albums: Vec<MusicAlbumSummary> = Vec::new();
    for (_, alb) in top_pick_candidates {
        if top_picks.len() >= TOP_PICKS_CAP {
            break;
        }
        let primary_key = alb
            .artists
            .first()
            .and_then(|a| a.id.clone().or_else(|| Some(a.name.to_ascii_lowercase())))
            .unwrap_or_else(|| alb.id.clone());
        let cnt = artist_pick_counts.entry(primary_key).or_insert(0);
        if *cnt < 2 {
            *cnt += 1;
            top_picks.push(MusicItem::Album(alb));
        } else {
            overflow_albums.push(alb);
        }
    }
    for alb in overflow_albums {
        if top_picks.len() >= TOP_PICKS_CAP {
            break;
        }
        top_picks.push(MusicItem::Album(alb));
    }
    // If albums didn't fill Top Picks (e.g. albumless tracks or artists with only top songs),
    // supplement from local tracks and warmed artist top songs.
    if top_picks.len() < TOP_PICKS_CAP {
        let mut trks: Vec<(i64, MusicTrack)> = Vec::new();
        let mut seen_trefs: HashSet<String> = HashSet::new();
        for t in profile.tracks.values().chain(upstream_tracks.iter()) {
            if !profile.is_track_eligible(t) || !seen_trefs.insert(t.track_ref.clone()) {
                continue;
            }
            let s = profile
                .track_affinity
                .get(&t.track_ref)
                .copied()
                .unwrap_or(0)
                + t.artists
                    .iter()
                    .filter_map(|a| {
                        a.id.as_deref()
                            .and_then(|id| profile.artist_affinity.get(id))
                    })
                    .copied()
                    .max()
                    .unwrap_or(0)
                    / 2
                + (deterministic_tie_break(day_seed, &t.track_ref) % 500) as i64;
            trks.push((s, t.clone()));
        }
        trks.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.track_ref.cmp(&b.1.track_ref))
        });
        // One card per cover: a song from an album that is already here only repeats it.
        let mut seen_albums: HashSet<String> = top_picks
            .iter()
            .filter_map(|i| match i {
                MusicItem::Album(a) => Some(a.id.clone()),
                _ => None,
            })
            .collect();
        for (_, t) in trks {
            if top_picks.len() >= TOP_PICKS_CAP {
                break;
            }
            if track_album_id(&t).is_some_and(|id| !seen_albums.insert(id.to_string())) {
                continue;
            }
            let primary_key = t
                .artists
                .first()
                .and_then(|a| a.id.clone().or_else(|| Some(a.name.to_ascii_lowercase())))
                .unwrap_or_else(|| t.track_ref.clone());
            let cnt = artist_pick_counts.entry(primary_key).or_insert(0);
            if *cnt < 2 {
                *cnt += 1;
                top_picks.push(MusicItem::Track(t));
            }
        }
    }

    // 3. Heavy Rotation: albums (and albumless tracks) with strongest 30-day listening score.
    let mut recent_album_scores: HashMap<String, i64> = HashMap::new();
    let mut albumless_heavy: Vec<(i64, MusicTrack)> = Vec::new();
    for (tid, &rscore) in &profile.recent_30d_score {
        if rscore <= 0 {
            continue;
        }
        let Some(track) = profile.tracks.get(tid) else {
            continue;
        };
        if !profile.is_track_eligible(track) {
            continue;
        }
        if let Some(aid) = track.album.as_ref().and_then(|a| a.id.as_ref()) {
            *recent_album_scores.entry(aid.clone()).or_insert(0) += rscore;
        } else {
            albumless_heavy.push((rscore, track.clone()));
        }
    }
    let mut heavy_albums: Vec<(i64, MusicAlbumSummary)> = recent_album_scores
        .into_iter()
        .filter_map(|(aid, score)| {
            let alb = albums_map.get(&aid)?.clone();
            album_eligible(&alb).then_some((score, alb))
        })
        .collect();
    heavy_albums.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
    let mut heavy_rotation: Vec<MusicItem> = heavy_albums
        .into_iter()
        .take(HEAVY_ROTATION_CAP)
        .map(|(_, alb)| MusicItem::Album(alb))
        .collect();
    if heavy_rotation.len() < HEAVY_ROTATION_CAP && !albumless_heavy.is_empty() {
        albumless_heavy.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| a.1.track_ref.cmp(&b.1.track_ref))
        });
        for (_, t) in albumless_heavy
            .into_iter()
            .take(HEAVY_ROTATION_CAP - heavy_rotation.len())
        {
            heavy_rotation.push(MusicItem::Track(t));
        }
    }

    // 4. Mixes: core personalized mixes + YouTube Music mood mixes (hidden when a mood has no songs).
    let mut mixes: Vec<MusicMix> = Vec::with_capacity(ALL_MIX_KINDS.len());
    let mut taken_covers: HashSet<String> = HashSet::new();
    for kind in ALL_MIX_KINDS {
        let tracks = if kind.is_mood() {
            let pool = mood_pools.get(&kind).map(Vec::as_slice).unwrap_or(&[]);
            build_mood_mix_tracks(profile, pool, user_id, kind, now)
        } else {
            build_mix_tracks(profile, upstream_tracks, user_id, kind, now)
        };
        if kind.is_mood() && tracks.is_empty() {
            continue;
        }
        mixes.push(MusicMix {
            slug: kind.slug().to_string(),
            title: kind.title().to_string(),
            subtitle: Some(kind.subtitle().to_string()),
            description: Some(kind.description().to_string()),
            art: if kind.is_mood() {
                mix_art(kind, &tracks, demo_mode, &mut HashSet::new())
            } else {
                mix_art(kind, &tracks, demo_mode, &mut taken_covers)
            },
            updated_at: Some(iso_utc(now)),
            track_count: tracks.len() as u32,
        });
    }

    // 5. Stations: virtual Personal Station + user's saved artist/song stations.
    let stations = list_stations_sync(conn, crypto, user_id, demo_mode)?;

    // 6. More Like X shelves (up to 3, rotated deterministically per day from user's top artists).
    let more_like_seed = deterministic_seed(user_id, "more_like", &day_bucket(now));
    let anchor_ids = more_like_anchors(profile, more_like_seed);
    let anchors = load_artists_batch(conn, crypto, user_id, &anchor_ids)?;
    let more_like = build_more_like_shelves(
        &anchor_ids,
        &anchors,
        profile,
        &albums_map,
        upstream_tracks,
        artist_snippets,
        &top_picks,
        more_like_seed,
    );

    // 7. Friends listening: delegate strictly to the shared opt-in privacy helper so opt-in,
    //    Music access, and ban enforcement stay in one place.
    let friends_listening = crate::music::social::load_friends_activity(conn, crypto, user_id)?;

    Ok(MusicForYouPage {
        onboarding_needed: !profile.prefs.onboarding_done,
        top_picks,
        recently_played,
        heavy_rotation,
        mixes,
        stations,
        more_like,
        friends_listening,
    })
}

fn track_album_id(t: &MusicTrack) -> Option<&str> {
    t.album
        .as_ref()
        .and_then(|a| a.id.as_deref())
        .map(str::trim)
        .filter(|id| !id.is_empty())
}

/// Notes a song for a shelf; false when the song or its album (the same cover) is there already.
fn song_is_new(seen: &mut HashSet<String>, t: &MusicTrack) -> bool {
    if seen.contains(&format!("trk:{}", t.track_ref)) {
        return false;
    }
    if track_album_id(t).is_some_and(|id| !seen.insert(format!("alb:{id}"))) {
        return false;
    }
    seen.insert(format!("trk:{}", t.track_ref))
}

/// Artists that get a "More Like" shelf today.
fn more_like_anchors(profile: &UserProfile, seed: u64) -> Vec<String> {
    let mut anchor_ids = profile.top_seed_artists(6);
    if anchor_ids.len() > MORE_LIKE_SHELVES_CAP {
        // Keep #1 top artist anchored on half the days, rotate smoothly across top 6.
        let mut rng = SplitMix64::new(seed);
        rng.shuffle(&mut anchor_ids);
    }
    anchor_ids.truncate(MORE_LIKE_SHELVES_CAP);
    anchor_ids
}

/// Two covers in an empty row look like a mistake, and say little about an artist.
const MORE_LIKE_ITEMS_MIN: usize = 4;

/// Songs or albums one other artist may add to a "More Like" shelf.
const MORE_LIKE_PER_ARTIST: usize = 2;

fn main_artist_key(artists: &[MusicArtistRef]) -> Option<String> {
    artists
        .first()
        .map(|a| a.id.clone().unwrap_or_else(|| a.name.to_lowercase()))
}

fn has_room_for_artist(per_artist: &HashMap<String, usize>, artists: &[MusicArtistRef]) -> bool {
    main_artist_key(artists)
        .and_then(|key| per_artist.get(&key).copied())
        .is_none_or(|n| n < MORE_LIKE_PER_ARTIST)
}

fn count_artist(per_artist: &mut HashMap<String, usize>, artists: &[MusicArtistRef]) {
    if let Some(key) = main_artist_key(artists) {
        *per_artist.entry(key).or_default() += 1;
    }
}

#[allow(clippy::too_many_arguments)]
fn build_more_like_shelves(
    anchor_ids: &[String],
    anchors: &HashMap<String, MusicArtistSummary>,
    profile: &UserProfile,
    albums_map: &HashMap<String, MusicAlbumSummary>,
    upstream_tracks: &[MusicTrack],
    artist_snippets: &HashMap<String, CachedArtistSnippet>,
    top_picks: &[MusicItem],
    seed: u64,
) -> Vec<MusicShelf> {
    // Precompute primary genres per artist from local tracks.
    let mut artist_genres: HashMap<String, HashSet<String>> = HashMap::new();
    for track in profile.tracks.values() {
        let Some(ref g) = track.genre else { continue };
        let gl = g.trim().to_ascii_lowercase();
        if gl.is_empty() {
            continue;
        }
        for a in &track.artists {
            if let Some(ref aid) = a.id {
                artist_genres
                    .entry(aid.clone())
                    .or_default()
                    .insert(gl.clone());
            }
        }
    }

    let mut shelves = Vec::new();
    // With a small library every shelf would be filled from the same few albums, and all of them
    // are already in Top Picks at the top of the page.
    let mut seen_keys: HashSet<String> = HashSet::new();
    for item in top_picks {
        match item {
            MusicItem::Album(alb) => {
                seen_keys.insert(format!("alb:{}", alb.id));
            }
            MusicItem::Track(t) => {
                song_is_new(&mut seen_keys, t);
            }
            _ => {}
        }
    }
    for anchor_id in anchor_ids {
        let Some(anchor) = anchors.get(anchor_id) else {
            continue;
        };
        let mut items: Vec<MusicItem> = Vec::new();
        // From b) on the picks are our own guess: a row full of one other artist is that artist's
        // row, not "more like" anybody.
        let mut per_artist: HashMap<String, usize> = HashMap::new();
        let anchor_genres = artist_genres.get(anchor_id);

        // a) Cached artist-page related items (similar artists / recommended albums).
        if let Some(snippet) = artist_snippets.get(anchor_id) {
            for item in &snippet.related_items {
                if items.len() >= MORE_LIKE_ITEMS_CAP {
                    break;
                }
                match item {
                    MusicItem::Album(alb) => {
                        if alb.explicit && !profile.prefs.allow_explicit {
                            continue;
                        }
                        if alb
                            .artists
                            .iter()
                            .any(|a| a.id.as_deref() == Some(anchor_id.as_str()))
                        {
                            continue;
                        }
                        if seen_keys.insert(format!("alb:{}", alb.id)) {
                            items.push(MusicItem::Album(alb.clone()));
                        }
                    }
                    MusicItem::Artist(art) if art.id != *anchor_id => {
                        if seen_keys.insert(format!("art:{}", art.id)) {
                            items.push(MusicItem::Artist(art.clone()));
                        }
                    }
                    MusicItem::Track(t)
                        if profile.is_track_eligible(t)
                            && !t
                                .artists
                                .iter()
                                .any(|a| a.id.as_deref() == Some(anchor_id.as_str()))
                            && song_is_new(&mut seen_keys, t) =>
                    {
                        items.push(MusicItem::Track(t.clone()));
                    }
                    _ => {}
                }
            }
        }

        // b) Related albums by OTHER artists in shared catalog (behavioral co-occurrence, era
        //    proximity, user taste affinity, plus optional genre overlap when genres exist).
        if items.len() < MORE_LIKE_ITEMS_CAP {
            let mut related_albums: Vec<(i64, MusicAlbumSummary)> = Vec::new();
            let anchor_year = profile.artist_median_year.get(anchor_id).copied();
            for alb in albums_map.values() {
                if alb.explicit && !profile.prefs.allow_explicit {
                    continue;
                }
                if alb
                    .artists
                    .iter()
                    .any(|a| a.id.as_deref() == Some(anchor_id.as_str()))
                {
                    continue;
                }
                let alb_artist_id = alb.artists.first().and_then(|a| a.id.as_deref());
                let shares_genre = anchor_genres.is_some_and(|ag| {
                    alb_artist_id
                        .and_then(|id| artist_genres.get(id))
                        .is_some_and(|og| og.iter().any(|g| ag.contains(g)))
                });
                let pair_sim = alb_artist_id
                    .map(|oid| profile.artist_pair_similarity(anchor_id, oid))
                    .unwrap_or(0);
                let era_match = match (anchor_year, alb.year) {
                    (Some(ay), Some(by)) if ay.abs_diff(by) <= 3 => 450,
                    _ => 0,
                };
                // Liking both is no likeness: something has to connect it with this artist.
                if pair_sim <= 0 && !shares_genre && era_match == 0 {
                    continue;
                }
                let aff = profile.album_affinity.get(&alb.id).copied().unwrap_or(0);
                let artist_aff = alb_artist_id
                    .and_then(|id| profile.artist_affinity.get(id))
                    .copied()
                    .unwrap_or(0);
                let genre_bonus = if shares_genre { 1_200 } else { 0 };
                let signal = pair_sim + genre_bonus + era_match + aff / 3 + artist_aff / 4;
                let jitter = (deterministic_tie_break(
                    seed ^ deterministic_tie_break(seed, anchor_id),
                    &alb.id,
                ) % 650) as i64;
                related_albums.push((signal + jitter, alb.clone()));
            }
            related_albums.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id.cmp(&b.1.id)));
            for (_, alb) in related_albums {
                if items.len() >= MORE_LIKE_ITEMS_CAP {
                    break;
                }
                if has_room_for_artist(&per_artist, &alb.artists)
                    && seen_keys.insert(format!("alb:{}", alb.id))
                {
                    count_artist(&mut per_artist, &alb.artists);
                    items.push(MusicItem::Album(alb));
                }
            }
        }

        let is_related = |t: &MusicTrack| {
            t.artists
                .iter()
                .filter_map(|a| a.id.as_deref())
                .any(|oid| profile.artist_pair_similarity(anchor_id, oid) > 0)
                || t.genre.as_deref().is_some_and(|g| {
                    anchor_genres.is_some_and(|ag| ag.contains(&g.trim().to_ascii_lowercase()))
                })
        };

        // c) Cached upstream radio tracks by OTHER artists (if still short).
        if items.len() < 4 {
            for t in upstream_tracks {
                if items.len() >= MORE_LIKE_ITEMS_CAP {
                    break;
                }
                if !profile.is_track_eligible(t) || !is_related(t) {
                    continue;
                }
                if t.artists
                    .iter()
                    .any(|a| a.id.as_deref() == Some(anchor_id.as_str()))
                {
                    continue;
                }
                if has_room_for_artist(&per_artist, &t.artists) && song_is_new(&mut seen_keys, t) {
                    count_artist(&mut per_artist, &t.artists);
                    items.push(MusicItem::Track(t.clone()));
                }
            }
        }

        // d) Related local tracks by OTHER artists (works for albumless tracks and `genre = None`).
        if items.len() < 4 {
            let anchor_seed = seed ^ deterministic_tie_break(seed, anchor_id);
            let mut local_related: Vec<(i64, MusicTrack)> = profile
                .tracks
                .values()
                .filter(|t| {
                    profile.is_track_eligible(t)
                        && is_related(t)
                        && !t
                            .artists
                            .iter()
                            .any(|a| a.id.as_deref() == Some(anchor_id.as_str()))
                })
                .map(|t| {
                    let pair_sim = t
                        .artists
                        .iter()
                        .filter_map(|a| a.id.as_deref())
                        .map(|oid| profile.artist_pair_similarity(anchor_id, oid))
                        .max()
                        .unwrap_or(0);
                    let genre_bonus = if anchor_genres.is_some_and(|ag| {
                        t.genre
                            .as_deref()
                            .is_some_and(|g| ag.contains(&g.to_ascii_lowercase()))
                    }) {
                        1_000
                    } else {
                        0
                    };
                    let aff = profile
                        .track_affinity
                        .get(&t.track_ref)
                        .copied()
                        .unwrap_or(0);
                    let jitter = (deterministic_tie_break(anchor_seed, &t.track_ref) % 700) as i64;
                    (pair_sim + genre_bonus + aff / 4 + jitter, t.clone())
                })
                .collect();
            local_related.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| a.1.track_ref.cmp(&b.1.track_ref))
            });
            for (_, t) in local_related {
                if items.len() >= MORE_LIKE_ITEMS_CAP {
                    break;
                }
                if has_room_for_artist(&per_artist, &t.artists) && song_is_new(&mut seen_keys, &t) {
                    count_artist(&mut per_artist, &t.artists);
                    items.push(MusicItem::Track(t));
                }
            }
        }

        if items.len() >= MORE_LIKE_ITEMS_MIN {
            let all_tracks = items.iter().all(|i| matches!(i, MusicItem::Track(_)));
            shelves.push(MusicShelf {
                id: format!("more_like_{anchor_id}"),
                title: format!("More Like {}", anchor.name),
                subtitle: Some(format!("Inspired by your listening to {}", anchor.name)),
                style: if all_tracks {
                    MusicShelfStyle::SongRows
                } else {
                    MusicShelfStyle::Cards
                },
                items,
                see_all: None,
            });
        }
    }

    shelves
}
