use super::*;

// =============================================================================================
// Art Helpers & Batch SQLite Loaders (Zero N+1, Strict User Isolation)
// =============================================================================================

pub(super) fn safe_art_from_stored(crypto: &Crypto, raw_url: Option<String>) -> Option<MusicArt> {
    let raw = raw_url?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("/api/hub/music/demo-art/") {
        return Some(MusicArt {
            url: trimmed.to_string(),
            thumb_url: Some(trimmed.to_string()),
            tint: None,
        });
    }
    let proxied = crate::tube::proxied_img_url(crypto, trimmed)?;
    Some(MusicArt {
        url: proxied.clone(),
        thumb_url: Some(proxied),
        tint: None,
    })
}

pub(super) fn load_user_prefs(
    conn: &Connection,
    user_id: &str,
) -> ApiResult<(MusicPrefs, i64, Option<String>)> {
    let row: Option<(String, i64, String)> = conn
        .query_row(
            "SELECT prefs_json, revision, updated_at FROM music_prefs WHERE user_id = ?1",
            params![user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    match row {
        Some((json, revision, updated_at)) => {
            let mut prefs: MusicPrefs = serde_json::from_str(&json).unwrap_or_default();
            prefs.clamp_in_place();
            Ok((prefs, revision, Some(updated_at)))
        }
        None => Ok((MusicPrefs::default(), 0, None)),
    }
}

pub(super) fn load_tracks_batch(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    track_ids: &[String],
) -> ApiResult<HashMap<String, MusicTrack>> {
    if track_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut unique: Vec<String> = Vec::with_capacity(track_ids.len());
    let mut seen = HashSet::new();
    for id in track_ids {
        if seen.insert(id.clone()) {
            unique.push(id.clone());
        }
    }

    let mut tracks: Vec<MusicTrack> = Vec::with_capacity(unique.len());
    let mut artists_by_track: HashMap<String, Vec<MusicArtistRef>> = HashMap::new();

    for chunk in unique.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");

        {
            let sql = format!(
                "SELECT t.id, t.title, t.album_id, a.title, t.disc_no, t.track_no,
                        t.duration_ms, t.explicit, t.year, t.genre, t.composer,
                        COALESCE(t.art_url, a.art_url), t.unavailable_at IS NOT NULL
                 FROM music_tracks t
                 LEFT JOIN music_albums a ON a.id = t.album_id
                 WHERE t.id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                let id: String = r.get(0)?;
                let title: String = r.get(1)?;
                let album_id: Option<String> = r.get(2)?;
                let album_title: Option<String> = r.get(3)?;
                let disc_no: Option<i64> = r.get(4)?;
                let track_no: Option<i64> = r.get(5)?;
                let duration_ms: Option<i64> = r.get(6)?;
                let explicit: i64 = r.get(7)?;
                let year: Option<i64> = r.get(8)?;
                let genre: Option<String> = r.get(9)?;
                let composer: Option<String> = r.get(10)?;
                let art_url: Option<String> = r.get(11)?;
                let unavailable: i64 = r.get(12)?;
                Ok((
                    MusicTrack {
                        track_ref: id,
                        video_id: None,
                        music_video_id: None,
                        title,
                        artists: Vec::new(),
                        album: album_title.map(|name| MusicAlbumRef { id: album_id, name }),
                        duration_ms: duration_ms.map(|d| d.max(0) as u64),
                        explicit: explicit != 0,
                        disc_no: disc_no.and_then(|v| u16::try_from(v).ok()),
                        track_no: track_no.and_then(|v| u16::try_from(v).ok()),
                        year: year.and_then(|v| u16::try_from(v).ok()),
                        genre,
                        composer,
                        art: None,
                        is_video: false,
                        plays_text: None,
                        added_at: None,
                        last_played_at: None,
                        play_count: 0,
                        state: MusicTrackState {
                            unavailable: unavailable != 0,
                            ..Default::default()
                        },
                    },
                    art_url,
                ))
            })?;
            for row in rows {
                let (mut track, art_url) = row?;
                track.art = safe_art_from_stored(crypto, art_url);
                tracks.push(track);
            }
        }

        {
            let sql = format!(
                "SELECT track_id, artist_id, name
                 FROM music_track_artists
                 WHERE track_id IN ({placeholders})
                 ORDER BY track_id ASC, position ASC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    MusicArtistRef {
                        id: r.get(1)?,
                        name: r.get(2)?,
                    },
                ))
            })?;
            for row in rows {
                let (tid, artist) = row?;
                artists_by_track.entry(tid).or_default().push(artist);
            }
        }
    }

    for t in &mut tracks {
        if let Some(list) = artists_by_track.remove(&t.track_ref) {
            t.artists = list;
        }
    }

    store::annotate(conn, user_id, &mut tracks)?;

    Ok(tracks
        .into_iter()
        .map(|t| (t.track_ref.clone(), t))
        .collect())
}

pub(super) fn load_albums_batch(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    album_ids: &[String],
) -> ApiResult<HashMap<String, MusicAlbumSummary>> {
    if album_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut unique: Vec<String> = Vec::with_capacity(album_ids.len());
    let mut seen = HashSet::new();
    for id in album_ids {
        if seen.insert(id.clone()) {
            unique.push(id.clone());
        }
    }

    let mut albums: HashMap<String, MusicAlbumSummary> = HashMap::new();
    let mut in_lib: HashSet<String> = HashSet::new();
    let mut favs: HashSet<String> = HashSet::new();
    let mut lib_counts: HashMap<String, u32> = HashMap::new();
    let mut artist_ids_by_album: HashMap<String, String> = HashMap::new();

    for chunk in unique.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");

        {
            let sql = format!(
                "SELECT id, title, kind, year, art_url, track_count, primary_artist
                 FROM music_albums WHERE id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, String>(6)?,
                ))
            })?;
            for row in rows {
                let (id, title, kind_s, year, art_url, track_count, primary_artist) = row?;
                let artists = if primary_artist.trim().is_empty() {
                    Vec::new()
                } else {
                    vec![MusicArtistRef {
                        id: None,
                        name: primary_artist,
                    }]
                };
                albums.insert(
                    id.clone(),
                    MusicAlbumSummary {
                        id,
                        title,
                        artists,
                        kind: MusicAlbumKind::parse(&kind_s),
                        year: year.and_then(|y| u16::try_from(y).ok()),
                        art: safe_art_from_stored(crypto, art_url),
                        explicit: false,
                        in_library: false,
                        favorite: false,
                        library_track_count: None,
                        track_count: track_count.and_then(|c| u32::try_from(c).ok()),
                    },
                );
            }
        }

        // Primary artist id + explicit flag from album tracks
        {
            let sql = format!(
                "SELECT t.album_id, MAX(t.explicit), MIN(ta.artist_id)
                 FROM music_tracks t
                 LEFT JOIN music_track_artists ta ON ta.track_id = t.id AND ta.position = 0
                 WHERE t.album_id IN ({placeholders})
                 GROUP BY t.album_id"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?.unwrap_or(0) != 0,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?;
            for row in rows {
                let (aid, explicit, artist_id) = row?;
                if let Some(alb) = albums.get_mut(&aid) {
                    alb.explicit = explicit;
                }
                if let Some(arid) = artist_id {
                    artist_ids_by_album.insert(aid, arid);
                }
            }
        }

        // Per-user library albums
        {
            let sql = format!(
                "SELECT album_id FROM music_library_albums
                 WHERE user_id = ?1 AND album_id IN ({placeholders})"
            );
            let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind.push(rusqlite::types::Value::Text(user_id.to_string()));
            for id in chunk {
                bind.push(rusqlite::types::Value::Text(id.clone()));
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                in_lib.insert(row?);
            }
        }

        // Per-user library track counts per album
        {
            let sql = format!(
                "SELECT t.album_id, COUNT(*)
                 FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 WHERE lt.user_id = ?1 AND t.album_id IN ({placeholders})
                 GROUP BY t.album_id"
            );
            let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind.push(rusqlite::types::Value::Text(user_id.to_string()));
            for id in chunk {
                bind.push(rusqlite::types::Value::Text(id.clone()));
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as u32))
            })?;
            for row in rows {
                let (aid, cnt) = row?;
                lib_counts.insert(aid, cnt);
            }
        }

        // Per-user favorite albums
        {
            let sql = format!(
                "SELECT id FROM music_entity_user
                 WHERE user_id = ?1 AND kind = 'album' AND favorite = 1 AND id IN ({placeholders})"
            );
            let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind.push(rusqlite::types::Value::Text(user_id.to_string()));
            for id in chunk {
                bind.push(rusqlite::types::Value::Text(id.clone()));
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                favs.insert(row?);
            }
        }
    }

    for (aid, alb) in &mut albums {
        if let Some(arid) = artist_ids_by_album.get(aid) {
            if let Some(first) = alb.artists.first_mut() {
                first.id = Some(arid.clone());
            }
        }
        alb.in_library = in_lib.contains(aid);
        alb.favorite = favs.contains(aid);
        if let Some(&cnt) = lib_counts.get(aid) {
            alb.library_track_count = Some(cnt);
            if cnt > 0 {
                alb.in_library = true;
            }
        }
    }

    Ok(albums)
}

pub(super) fn load_artists_batch(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    artist_ids: &[String],
) -> ApiResult<HashMap<String, MusicArtistSummary>> {
    if artist_ids.is_empty() {
        return Ok(HashMap::new());
    }
    let mut unique: Vec<String> = Vec::with_capacity(artist_ids.len());
    let mut seen = HashSet::new();
    for id in artist_ids {
        if seen.insert(id.clone()) {
            unique.push(id.clone());
        }
    }

    let mut artists: HashMap<String, MusicArtistSummary> = HashMap::new();
    let mut in_lib: HashSet<String> = HashSet::new();
    let mut favs: HashSet<String> = HashSet::new();

    for chunk in unique.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");

        {
            let sql =
                format!("SELECT id, name, art_url FROM music_artists WHERE id IN ({placeholders})");
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?;
            for row in rows {
                let (id, name, art_url) = row?;
                artists.insert(
                    id.clone(),
                    MusicArtistSummary {
                        id,
                        name,
                        art: safe_art_from_stored(crypto, art_url),
                        subtitle: None,
                        in_library: false,
                        favorite: false,
                    },
                );
            }
        }

        {
            let sql = format!(
                "SELECT artist_id FROM music_library_artists
                 WHERE user_id = ?1 AND artist_id IN ({placeholders})"
            );
            let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind.push(rusqlite::types::Value::Text(user_id.to_string()));
            for id in chunk {
                bind.push(rusqlite::types::Value::Text(id.clone()));
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                in_lib.insert(row?);
            }
        }

        {
            let sql = format!(
                "SELECT id FROM music_entity_user
                 WHERE user_id = ?1 AND kind = 'artist' AND favorite = 1 AND id IN ({placeholders})"
            );
            let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind.push(rusqlite::types::Value::Text(user_id.to_string()));
            for id in chunk {
                bind.push(rusqlite::types::Value::Text(id.clone()));
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                favs.insert(row?);
            }
        }
    }

    for (arid, art) in &mut artists {
        art.in_library = in_lib.contains(arid);
        art.favorite = favs.contains(arid);
    }

    Ok(artists)
}

#[inline]
pub(super) fn pool_sample_hash(seed: u64, key: &str) -> u64 {
    // Seeded 64-bit FNV-1a + SplitMix64 avalanche: deterministic across platforms and ~30x faster
    // than per-row SHA-256 when scanning large catalogues for bottom-k sampling.
    let mut h = seed ^ 0xcbf2_9ce4_8422_2325;
    for &b in key.as_bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h ^= h >> 30;
    h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    h ^= h >> 27;
    h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
    h ^ (h >> 31)
}

fn drain_seeded_sample(heap: BinaryHeap<(u64, String)>) -> Vec<String> {
    let mut items: Vec<(u64, String)> = heap.into_vec();
    items.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    items.into_iter().map(|(_, id)| id).collect()
}

/// Collects artists the user likes (`preferred`) and artists adjacent to them (`adjacent` via
/// co-featured tracks, shared albums, and shared user playlists — zero reliance on `genre`).
pub(super) fn load_preferred_and_adjacent_artists(
    conn: &Connection,
    user_id: &str,
    seed_track_ids: &[String],
    explicit_artist_ids: &HashSet<String>,
) -> ApiResult<(Vec<String>, Vec<String>)> {
    let mut preferred: HashSet<String> = explicit_artist_ids
        .iter()
        .filter(|id| id.as_str() != "art_various")
        .cloned()
        .collect();

    let capped_seeds = &seed_track_ids[..seed_track_ids.len().min(SEED_TRACKS_ADJ_CAP)];
    for chunk in capped_seeds.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT DISTINCT artist_id FROM music_track_artists
             WHERE artist_id IS NOT NULL AND track_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            let aid = row?;
            if aid != "art_various" {
                preferred.insert(aid);
            }
        }
    }

    let mut preferred_vec: Vec<String> = preferred.iter().cloned().collect();
    preferred_vec.sort();

    let mut adjacent: HashSet<String> = HashSet::new();
    let preferred_adj = &preferred_vec[..preferred_vec.len().min(24)];
    if !preferred_adj.is_empty() {
        let placeholders = std::iter::repeat_n("?", preferred_adj.len())
            .collect::<Vec<_>>()
            .join(", ");
        // Co-featured artists sharing a track with the user's preferred artists.
        let sql_co_track = format!(
            "SELECT DISTINCT ta2.artist_id
             FROM music_track_artists ta1
             JOIN music_track_artists ta2 ON ta2.track_id = ta1.track_id
             WHERE ta2.artist_id IS NOT NULL
               AND ta1.artist_id IN ({placeholders})
             LIMIT 300"
        );
        let mut stmt = conn.prepare(&sql_co_track)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(preferred_adj.iter()), |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            let aid = row?;
            if aid != "art_various" && !preferred.contains(&aid) {
                adjacent.insert(aid);
            }
        }
    }

    // Artists sharing an album with the user's seed tracks (bounded two-step indexed lookup
    // instead of a 4-way self-join across the entire catalogue).
    if !capped_seeds.is_empty() {
        let mut seed_albums: Vec<String> = Vec::new();
        let mut seen_albs: HashSet<String> = HashSet::new();
        for chunk in capped_seeds[..capped_seeds.len().min(120)].chunks(120) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT DISTINCT album_id FROM music_tracks
                 WHERE album_id IS NOT NULL AND id IN ({placeholders})
                 LIMIT 60"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                let albid = row?;
                if seen_albs.insert(albid.clone()) {
                    seed_albums.push(albid);
                }
            }
        }
        if !seed_albums.is_empty() {
            let placeholders = std::iter::repeat_n("?", seed_albums.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT DISTINCT ta.artist_id
                 FROM music_tracks t
                 JOIN music_track_artists ta ON ta.track_id = t.id
                 WHERE t.album_id IN ({placeholders})
                   AND ta.artist_id IS NOT NULL
                 LIMIT 300"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(seed_albums.iter()), |r| {
                r.get::<_, String>(0)
            })?;
            for row in rows {
                let aid = row?;
                if aid != "art_various" && !preferred.contains(&aid) {
                    adjacent.insert(aid);
                }
            }
        }
    }

    // Artists appearing in playlists owned by or shared with this user.
    {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT ta.artist_id
             FROM music_playlist_items pi
             JOIN music_playlists p ON p.id = pi.playlist_id
             JOIN music_track_artists ta ON ta.track_id = pi.track_id
             WHERE ta.artist_id IS NOT NULL
               AND (
                   p.user_id = ?1
                   OR EXISTS (
                       SELECT 1 FROM music_playlist_members pm
                       WHERE pm.playlist_id = p.id AND pm.user_id = ?1
                   )
               )
             LIMIT 400",
        )?;
        let rows = stmt.query_map(params![user_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            let aid = row?;
            if aid != "art_various" && !preferred.contains(&aid) {
                adjacent.insert(aid);
            }
        }
    }

    let mut adjacent_vec: Vec<String> = adjacent.into_iter().collect();
    adjacent_vec.sort();
    Ok((preferred_vec, adjacent_vec))
}

fn row_str<'a>(row: &'a rusqlite::Row<'_>, idx: usize) -> rusqlite::Result<&'a str> {
    row.get_ref(idx)?.as_str().map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(idx, rusqlite::types::Type::Text, Box::new(e))
    })
}

fn load_artist_pool_track_ids(
    conn: &Connection,
    artist_ids: &[String],
    seed: u64,
    cap: usize,
    exclude: &HashSet<String>,
) -> ApiResult<Vec<String>> {
    if artist_ids.is_empty() || cap == 0 {
        return Ok(Vec::new());
    }
    let capped_artists = &artist_ids[..artist_ids.len().min(16)];
    let mut heap: BinaryHeap<(u64, String)> = BinaryHeap::with_capacity(cap.min(512));
    let mut seen_local: HashSet<String> = HashSet::new();
    for chunk in capped_artists.chunks(16) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT ta.track_id
             FROM music_track_artists ta
             JOIN music_tracks t ON t.id = ta.track_id
             WHERE t.unavailable_at IS NULL
               AND ta.artist_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
        while let Some(row) = rows.next()? {
            let id_str = row_str(row, 0)?;
            let h = pool_sample_hash(seed, id_str);
            if heap.len() >= cap && heap.peek().is_some_and(|&(max_h, _)| h >= max_h) {
                continue;
            }
            if exclude.contains(id_str) || !seen_local.insert(id_str.to_string()) {
                continue;
            }
            if heap.len() == cap {
                heap.pop();
            }
            heap.push((h, id_str.to_string()));
        }
    }
    Ok(drain_seeded_sample(heap))
}

/// Builds a bounded discovery track pool (`<= limit`):
/// 1. Tracks by artists the user likes (`preferred_artists`), up to `limit / 3`.
/// 2. Tracks by artists near them (`adjacent_artists`), up to `limit / 6`.
/// 3. Uniform whole-catalogue bottom-k sample seeded by `(user_id, week_bucket(now))` for the
///    remaining slots — never alphabetical, stable within the ISO week, distinct per user/week.
pub(super) fn load_discovery_pool_track_ids(
    conn: &Connection,
    user_id: &str,
    preferred_artists: &[String],
    adjacent_artists: &[String],
    now: DateTime<Utc>,
    limit: usize,
) -> ApiResult<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let week = week_bucket(now);
    let week_seed = deterministic_seed(user_id, "catalog_pool", &week);

    let mut out: Vec<String> = Vec::with_capacity(limit);
    let mut seen: HashSet<String> = HashSet::with_capacity(limit);

    // Stage 1a: liked artists first (leave at least 2/3 of the pool for adjacency + full catalog).
    let preferred_cap = (limit / 3).min(200);
    for tid in load_artist_pool_track_ids(
        conn,
        preferred_artists,
        week_seed ^ 0x1111_2222,
        preferred_cap,
        &seen,
    )? {
        if seen.insert(tid.clone()) {
            out.push(tid);
        }
    }

    // Stage 1b: adjacent artists (collaborators, shared albums, shared playlists).
    let adjacent_cap = (limit / 6).min(100);
    for tid in load_artist_pool_track_ids(
        conn,
        adjacent_artists,
        week_seed ^ 0x3333_4444,
        adjacent_cap,
        &seen,
    )? {
        if out.len() >= limit {
            break;
        }
        if seen.insert(tid.clone()) {
            out.push(tid);
        }
    }

    // Stage 2: uniform whole-catalogue sample seeded by (user_id, week).
    // Scan only the narrow covering PK index (`SELECT id FROM music_tracks`), oversample slightly,
    // and verify `unavailable_at IS NULL` in a single indexed IN-batch for the kept candidates.
    let remaining = limit.saturating_sub(out.len());
    if remaining > 0 {
        let oversample = remaining.saturating_add(32);
        let mut heap: BinaryHeap<(u64, String)> = BinaryHeap::with_capacity(oversample.min(1024));
        let mut stmt = conn.prepare("SELECT id FROM music_tracks")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id_str = row_str(row, 0)?;
            let h = pool_sample_hash(week_seed, id_str);
            if heap.len() >= oversample && heap.peek().is_some_and(|&(max_h, _)| h >= max_h) {
                continue;
            }
            if seen.contains(id_str) {
                continue;
            }
            if heap.len() == oversample {
                heap.pop();
            }
            heap.push((h, id_str.to_string()));
        }
        let candidates = drain_seeded_sample(heap);
        let mut available: HashSet<String> = HashSet::with_capacity(candidates.len());
        for chunk in candidates.chunks(400) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT id FROM music_tracks WHERE unavailable_at IS NULL AND id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(row) = rows.next()? {
                available.insert(row_str(row, 0)?.to_string());
            }
        }
        for tid in candidates {
            if out.len() >= limit {
                break;
            }
            if available.contains(&tid) && seen.insert(tid.clone()) {
                out.push(tid);
            }
        }
    }

    Ok(out)
}

/// Bounded album discovery pool: liked-artist albums first, then a weekly user-seeded sample
/// across `music_albums` (never purely alphabetical).
pub(super) fn load_discovery_pool_album_ids(
    conn: &Connection,
    user_id: &str,
    preferred_artists: &[String],
    now: DateTime<Utc>,
    limit: usize,
) -> ApiResult<Vec<String>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let week = week_bucket(now);
    let week_seed = deterministic_seed(user_id, "catalog_album_pool", &week);

    let mut out: Vec<String> = Vec::with_capacity(limit);
    let mut seen: HashSet<String> = HashSet::with_capacity(limit);

    let preferred_cap = limit / 2;
    let capped_pref_art = &preferred_artists[..preferred_artists.len().min(12)];
    if !capped_pref_art.is_empty() && preferred_cap > 0 {
        let mut heap: BinaryHeap<(u64, String)> = BinaryHeap::with_capacity(preferred_cap);
        let mut seen_local: HashSet<String> = HashSet::new();
        for chunk in capped_pref_art.chunks(12) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT t.album_id
                 FROM music_track_artists ta
                 JOIN music_tracks t ON t.id = ta.track_id
                 WHERE t.album_id IS NOT NULL
                   AND ta.artist_id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let mut rows = stmt.query(rusqlite::params_from_iter(chunk.iter()))?;
            while let Some(row) = rows.next()? {
                let id_str = row_str(row, 0)?;
                let h = pool_sample_hash(week_seed ^ 0x5555_6666, id_str);
                if heap.len() >= preferred_cap && heap.peek().is_some_and(|&(max_h, _)| h >= max_h)
                {
                    continue;
                }
                if !seen_local.insert(id_str.to_string()) {
                    continue;
                }
                if heap.len() == preferred_cap {
                    heap.pop();
                }
                heap.push((h, id_str.to_string()));
            }
        }
        for aid in drain_seeded_sample(heap) {
            if seen.insert(aid.clone()) {
                out.push(aid);
            }
        }
    }

    let remaining = limit.saturating_sub(out.len());
    if remaining > 0 {
        let mut heap: BinaryHeap<(u64, String)> = BinaryHeap::with_capacity(remaining);
        let mut stmt = conn.prepare("SELECT id FROM music_albums")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let id_str = row_str(row, 0)?;
            let h = pool_sample_hash(week_seed, id_str);
            if heap.len() >= remaining && heap.peek().is_some_and(|&(max_h, _)| h >= max_h) {
                continue;
            }
            if seen.contains(id_str) {
                continue;
            }
            if heap.len() == remaining {
                heap.pop();
            }
            heap.push((h, id_str.to_string()));
        }
        for aid in drain_seeded_sample(heap) {
            if seen.insert(aid.clone()) {
                out.push(aid);
            }
        }
    }

    Ok(out)
}

// =============================================================================================
// Per-User Listening Profile (strictly scoped to one `user_id`)
// =============================================================================================

#[derive(Clone, Debug)]
pub(super) struct PlayEventRow {
    pub(super) track_id: String,
    pub(super) played_at: DateTime<Utc>,
    pub(super) ms_played: u64,
    pub(super) completed: bool,
    pub(super) source_kind: Option<String>,
    pub(super) source_id: Option<String>,
}

#[derive(Clone, Debug)]
struct SkipEventRow {
    track_id: String,
    skipped_at: DateTime<Utc>,
}

#[derive(Clone, Debug, Default)]
pub(super) struct TrackUserSignals {
    pub(super) favorite: bool,
    pub(super) rating: Option<u8>,
    pub(super) hidden: bool,
    pub(super) play_count: u64,
    pub(super) skip_count: u64,
}

#[derive(Clone, Debug)]
pub(super) struct UserProfile {
    pub(super) prefs: MusicPrefs,
    pub(super) plays: Vec<PlayEventRow>,
    pub(super) track_user: HashMap<String, TrackUserSignals>,
    pub(super) library_tracks: HashMap<String, DateTime<Utc>>,
    pub(super) tracks: HashMap<String, MusicTrack>,
    /// Tracks skipped within `RECENT_SKIP_WINDOW_DAYS` (excluding favorites and tracks played after the skip).
    pub(super) recently_skipped: HashSet<String>,
    /// Affinity score per canonical `track_id` (computed only from this user's own signals).
    pub(super) track_affinity: HashMap<String, i64>,
    /// Recency-weighted recent play score (last 30 days) per `track_id`.
    pub(super) recent_30d_score: HashMap<String, i64>,
    /// Affinity per `artist_id`.
    pub(super) artist_affinity: HashMap<String, i64>,
    /// Affinity per `album_id`.
    pub(super) album_affinity: HashMap<String, i64>,
    /// Affinity per lowercased genre string (optional bonus when present; empty for live songs).
    pub(super) genre_affinity: HashMap<String, i64>,
    /// Behavioral + structural artist similarity graph (collaborations, shared albums, listening
    /// sessions, and user playlists) so ranking, More Like, and stations work with `genre = None`.
    pub(super) artist_co_occurrence: HashMap<String, HashMap<String, i64>>,
    /// Median release year per artist across loaded tracks (era proximity signal without genres).
    pub(super) artist_median_year: HashMap<String, u16>,
    /// Count of user's plays occurring during late-night hours (21:00–04:59) per `track_id`.
    pub(super) late_night_plays: HashMap<String, u64>,
    /// Precomputed count of rows in `plays` per `track_id` so `effective_play_count` is O(1).
    pub(super) play_counts_from_history: HashMap<String, u64>,
    /// `(completed_plays, counted_plays)` per `track_id` from user's own listening history.
    pub(super) completion_stats: HashMap<String, (u64, u64)>,
}

pub(super) fn is_counted_play(ms_played: u64, completed: bool, duration_ms: Option<u64>) -> bool {
    if completed || ms_played >= 30_000 {
        return true;
    }
    duration_ms.is_some_and(|dur| dur > 0 && ms_played.saturating_mul(2) >= dur)
}

fn is_early_skip_event(ms_played: u64, completed: bool, duration_ms: Option<u64>) -> bool {
    if completed {
        return false;
    }
    if ms_played >= 15_000 {
        return false;
    }
    match duration_ms {
        Some(dur) if dur > 0 => ms_played.saturating_mul(3) < dur,
        _ => true,
    }
}

pub(super) fn load_user_profile(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    now: DateTime<Utc>,
) -> ApiResult<UserProfile> {
    let (prefs, _, _) = load_user_prefs(conn, user_id)?;

    // 1. User's plays (newest first).
    let mut plays = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT track_id, played_at, ms_played, completed, source_kind, source_id
             FROM music_plays
             WHERE user_id = ?1
             ORDER BY played_at DESC, id DESC
             LIMIT 2000",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?.max(0) as u64,
                r.get::<_, i64>(3)? != 0,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
            ))
        })?;
        for row in rows {
            let (track_id, played_at_raw, ms_played, completed, source_kind, source_id) = row?;
            if let Ok(dt) = DateTime::parse_from_rfc3339(&played_at_raw) {
                plays.push(PlayEventRow {
                    track_id,
                    played_at: dt.with_timezone(&Utc),
                    ms_played,
                    completed,
                    source_kind,
                    source_id,
                });
            }
        }
    }

    // 1b. User's dated skips (`music_skips`, newest first).
    let mut skips = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT track_id, skipped_at
             FROM music_skips
             WHERE user_id = ?1
             ORDER BY skipped_at DESC, id DESC
             LIMIT 2000",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (track_id, skipped_at_raw) = row?;
            if let Ok(dt) = DateTime::parse_from_rfc3339(&skipped_at_raw) {
                skips.push(SkipEventRow {
                    track_id,
                    skipped_at: dt.with_timezone(&Utc),
                });
            }
        }
    }

    // 2. Per-user track state (`music_track_user`).
    let mut track_user = HashMap::new();
    {
        let mut stmt = conn.prepare(
            "SELECT track_id, favorite, rating, hidden, play_count, skip_count
             FROM music_track_user WHERE user_id = ?1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)? != 0,
                r.get::<_, Option<i64>>(2)?
                    .and_then(|v| u8::try_from(v).ok()),
                r.get::<_, i64>(3)? != 0,
                r.get::<_, i64>(4)?.max(0) as u64,
                r.get::<_, i64>(5)?.max(0) as u64,
            ))
        })?;
        for row in rows {
            let (tid, favorite, rating, hidden, play_count, skip_count) = row?;
            track_user.insert(
                tid,
                TrackUserSignals {
                    favorite,
                    rating,
                    hidden,
                    play_count,
                    skip_count,
                },
            );
        }
    }

    // 3. Per-user library tracks/albums/artists and favorite entities.
    let mut library_tracks = HashMap::new();
    let mut recent_library_track_ids = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT track_id, added_at
             FROM music_library_tracks
             WHERE user_id = ?1
             ORDER BY added_at DESC, track_id ASC",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (tid, added_raw) = row?;
            let added = DateTime::parse_from_rfc3339(&added_raw)
                .map(|d| d.with_timezone(&Utc))
                .unwrap_or(now);
            if recent_library_track_ids.len() < LIBRARY_HYDRATE_CAP {
                recent_library_track_ids.push(tid.clone());
            }
            library_tracks.insert(tid, added);
        }
    }

    let mut library_albums = HashSet::new();
    {
        let mut stmt =
            conn.prepare("SELECT album_id FROM music_library_albums WHERE user_id = ?1")?;
        for row in stmt.query_map(params![user_id], |r| r.get::<_, String>(0))? {
            library_albums.insert(row?);
        }
    }

    let mut library_artists = HashSet::new();
    {
        let mut stmt =
            conn.prepare("SELECT artist_id FROM music_library_artists WHERE user_id = ?1")?;
        for row in stmt.query_map(params![user_id], |r| r.get::<_, String>(0))? {
            library_artists.insert(row?);
        }
    }

    let mut favorite_albums = HashSet::new();
    let mut favorite_artists = HashSet::new();
    {
        let mut stmt = conn.prepare(
            "SELECT kind, id FROM music_entity_user
             WHERE user_id = ?1 AND favorite = 1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (kind, id) = row?;
            match kind.as_str() {
                "album" => {
                    favorite_albums.insert(id);
                }
                "artist" => {
                    favorite_artists.insert(id);
                }
                _ => {}
            }
        }
    }

    // 4. Batch-load every referenced track plus a non-alphabetical discovery pool
    //    (liked artists + adjacent artists first, then a weekly user-seeded catalogue sample).
    let mut track_ids: Vec<String> = Vec::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut seed_track_ids: Vec<String> = Vec::new();
    for p in &plays {
        if seen_ids.insert(p.track_id.clone()) {
            track_ids.push(p.track_id.clone());
            seed_track_ids.push(p.track_id.clone());
        }
    }
    let mut prioritized_track_user: Vec<(&String, &TrackUserSignals)> = track_user.iter().collect();
    if prioritized_track_user.len() > TRACK_USER_HYDRATE_CAP {
        prioritized_track_user.sort_by(|a, b| {
            b.1.favorite
                .cmp(&a.1.favorite)
                .then_with(|| b.1.play_count.cmp(&a.1.play_count))
                .then_with(|| b.1.rating.cmp(&a.1.rating))
                .then_with(|| a.0.cmp(b.0))
        });
        prioritized_track_user.truncate(TRACK_USER_HYDRATE_CAP);
    }
    for (tid, sig) in prioritized_track_user {
        if seen_ids.insert(tid.clone()) {
            track_ids.push(tid.clone());
        }
        if !sig.hidden && (sig.favorite || sig.play_count > 0 || sig.rating.is_some_and(|r| r >= 4))
        {
            seed_track_ids.push(tid.clone());
        }
    }
    for tid in &recent_library_track_ids {
        if seen_ids.insert(tid.clone()) {
            track_ids.push(tid.clone());
        }
        seed_track_ids.push(tid.clone());
    }
    for s in skips.iter().take(400) {
        if seen_ids.insert(s.track_id.clone()) {
            track_ids.push(s.track_id.clone());
        }
    }

    let mut explicit_artists: HashSet<String> = library_artists.clone();
    explicit_artists.extend(favorite_artists.iter().cloned());
    let (preferred_artists, adjacent_artists) =
        load_preferred_and_adjacent_artists(conn, user_id, &seed_track_ids, &explicit_artists)?;

    for tid in load_discovery_pool_track_ids(
        conn,
        user_id,
        &preferred_artists,
        &adjacent_artists,
        now,
        CATALOG_SCAN_CAP,
    )? {
        if seen_ids.insert(tid.clone()) {
            track_ids.push(tid);
        }
    }

    let tracks = load_tracks_batch(conn, crypto, user_id, &track_ids)?;

    // 5. Compute recently skipped tracks strictly within `RECENT_SKIP_WINDOW_DAYS`.
    //    Favorites are NEVER held back. Skips older than the window only gently lower affinity
    //    and never block a song from returning.
    let skip_cutoff = now - ChronoDuration::days(RECENT_SKIP_WINDOW_DAYS);
    let future_guard = now + ChronoDuration::minutes(5);
    let mut latest_counted_play_at: HashMap<&str, DateTime<Utc>> = HashMap::new();
    for p in &plays {
        if p.played_at > future_guard {
            continue;
        }
        let dur = tracks.get(&p.track_id).and_then(|t| t.duration_ms);
        if is_counted_play(p.ms_played, p.completed, dur) {
            latest_counted_play_at
                .entry(p.track_id.as_str())
                .and_modify(|dt| {
                    if p.played_at > *dt {
                        *dt = p.played_at;
                    }
                })
                .or_insert(p.played_at);
        }
    }

    let is_fav_track = |tid: &str| -> bool {
        track_user.get(tid).is_some_and(|s| s.favorite)
            || tracks.get(tid).is_some_and(|t| t.state.favorite)
    };

    let mut recently_skipped: HashSet<String> = HashSet::new();
    let mut old_skip_counts: HashMap<String, u64> = HashMap::new();
    let mut tracks_with_dated_skips: HashSet<&str> = HashSet::new();

    for s in &skips {
        if s.skipped_at > future_guard {
            continue;
        }
        tracks_with_dated_skips.insert(s.track_id.as_str());
        if s.skipped_at >= skip_cutoff {
            let recovered = latest_counted_play_at
                .get(s.track_id.as_str())
                .is_some_and(|played_dt| *played_dt > s.skipped_at);
            if !recovered && !is_fav_track(&s.track_id) {
                recently_skipped.insert(s.track_id.clone());
            }
        } else {
            *old_skip_counts.entry(s.track_id.clone()).or_insert(0) += 1;
        }
    }

    // Legacy compatibility: also honor any dated early-skip rows previously recorded in `music_plays`.
    let mut latest_play_seen: HashSet<&str> = HashSet::new();
    for p in &plays {
        if p.played_at > future_guard || !latest_play_seen.insert(p.track_id.as_str()) {
            continue;
        }
        let dur = tracks.get(&p.track_id).and_then(|t| t.duration_ms);
        if is_early_skip_event(p.ms_played, p.completed, dur) {
            tracks_with_dated_skips.insert(p.track_id.as_str());
            if p.played_at >= skip_cutoff {
                if !is_fav_track(&p.track_id) {
                    recently_skipped.insert(p.track_id.clone());
                }
            } else {
                *old_skip_counts.entry(p.track_id.clone()).or_insert(0) += 1;
            }
        }
    }

    // 6. Score track, artist, album, and genre affinities + genre-free behavioral signals.
    let mut track_affinity: HashMap<String, i64> = HashMap::new();
    let mut recent_30d_score: HashMap<String, i64> = HashMap::new();
    let mut artist_affinity: HashMap<String, i64> = HashMap::new();
    let mut album_affinity: HashMap<String, i64> = HashMap::new();
    let mut genre_affinity: HashMap<String, i64> = HashMap::new();
    let mut late_night_plays: HashMap<String, u64> = HashMap::new();
    let mut play_counts_from_history: HashMap<String, u64> = HashMap::with_capacity(plays.len());
    for p in &plays {
        *play_counts_from_history
            .entry(p.track_id.clone())
            .or_insert(0) += 1;
    }
    let mut completion_stats: HashMap<String, (u64, u64)> = HashMap::new();

    let heavy_cutoff = now - ChronoDuration::days(HEAVY_ROTATION_WINDOW_DAYS);

    for p in &plays {
        if p.played_at > future_guard {
            continue;
        }
        let dur = tracks.get(&p.track_id).and_then(|t| t.duration_ms);
        if is_early_skip_event(p.ms_played, p.completed, dur) {
            *track_affinity.entry(p.track_id.clone()).or_insert(0) -= 120;
            continue;
        }
        if !is_counted_play(p.ms_played, p.completed, dur) {
            continue;
        }
        let age_days = (now - p.played_at).num_days().max(0);
        let base = if p.completed { 1_000 } else { 500 };
        let decayed = base / (1 + age_days / 14);
        *track_affinity.entry(p.track_id.clone()).or_insert(0) += decayed;

        if p.played_at >= heavy_cutoff {
            let recent_w = base / (1 + age_days / 7);
            *recent_30d_score.entry(p.track_id.clone()).or_insert(0) += recent_w;
        }

        let hour = p.played_at.hour();
        if hour >= 21 || hour <= 4 {
            *late_night_plays.entry(p.track_id.clone()).or_insert(0) += 1;
        }
        let cs = completion_stats.entry(p.track_id.clone()).or_insert((0, 0));
        cs.1 += 1;
        if p.completed {
            cs.0 += 1;
        }
    }

    for (tid, sig) in &track_user {
        let entry = track_affinity.entry(tid.clone()).or_insert(0);
        *entry += (sig.play_count.min(50) as i64) * 40;
        if sig.favorite {
            *entry += 3_000;
        }
        if let Some(rating) = sig.rating {
            *entry += match rating {
                5 => 2_500,
                4 => 1_200,
                3 => 200,
                2 => -1_200,
                _ => -3_000,
            };
        }
        // Old skips gently lower score without blocking eligibility.
        if let Some(&old_cnt) = old_skip_counts.get(tid) {
            *entry -= (old_cnt.min(5) as i64) * 120;
        } else if !tracks_with_dated_skips.contains(tid.as_str()) && sig.skip_count > 0 {
            *entry -= (sig.skip_count.min(5) as i64) * 100;
        }
        if sig.hidden {
            *entry -= 10_000;
        }
    }
    // Also apply gentle old-skip penalty for tracks that had old skips without a track_user row.
    for (tid, &old_cnt) in &old_skip_counts {
        if !track_user.contains_key(tid) {
            *track_affinity.entry(tid.clone()).or_insert(0) -= (old_cnt.min(5) as i64) * 120;
        }
    }

    for tid in library_tracks.keys() {
        *track_affinity.entry(tid.clone()).or_insert(0) += 400;
    }

    // Seed explicit artist/album affinities from onboarding picks, library, and favorites.
    for arid in &library_artists {
        if arid != "art_various" {
            *artist_affinity.entry(arid.clone()).or_insert(0) += 1_200;
        }
    }
    for arid in &favorite_artists {
        if arid != "art_various" {
            *artist_affinity.entry(arid.clone()).or_insert(0) += 3_000;
        }
    }
    for aid in &library_albums {
        *album_affinity.entry(aid.clone()).or_insert(0) += 800;
    }
    for aid in &favorite_albums {
        *album_affinity.entry(aid.clone()).or_insert(0) += 2_400;
    }

    // Roll up positive track affinities into artist, album, and genre affinities.
    for (tid, &score) in &track_affinity {
        if score <= 0 {
            continue;
        }
        let Some(track) = tracks.get(tid) else {
            continue;
        };
        if track.state.hidden || track.state.unavailable {
            continue;
        }
        for artist in &track.artists {
            if let Some(ref arid) = artist.id {
                if arid != "art_various" {
                    *artist_affinity.entry(arid.clone()).or_insert(0) += score;
                }
            }
        }
        if let Some(aid) = track.album.as_ref().and_then(|a| a.id.as_ref()) {
            *album_affinity.entry(aid.clone()).or_insert(0) += score;
        }
        if let Some(ref genre) = track.genre {
            let g = genre.trim().to_ascii_lowercase();
            if !g.is_empty() {
                *genre_affinity.entry(g).or_insert(0) += score;
            }
        }
    }

    // Also pull genres from tracks of user's favorite/library artists (helps onboarding-only users!).
    if genre_affinity.is_empty() && (!favorite_artists.is_empty() || !library_artists.is_empty()) {
        for track in tracks.values() {
            let matches_artist = track.artists.iter().any(|a| {
                a.id.as_deref()
                    .is_some_and(|id| favorite_artists.contains(id) || library_artists.contains(id))
            });
            if matches_artist {
                if let Some(ref genre) = track.genre {
                    let g = genre.trim().to_ascii_lowercase();
                    if !g.is_empty() {
                        *genre_affinity.entry(g).or_insert(0) += 600;
                    }
                }
            }
        }
    }

    // 7. Build genre-free artist similarity graph (collaborations, shared albums, listening
    //    sessions, and user playlists) plus median artist release year.
    let mut artist_co_occurrence: HashMap<String, HashMap<String, i64>> = HashMap::new();
    let mut add_co_edge = |a: &str, b: &str, weight: i64, cap: i64| {
        if a == b || a == "art_various" || b == "art_various" || a.is_empty() || b.is_empty() {
            return;
        }
        let ab = artist_co_occurrence
            .entry(a.to_string())
            .or_default()
            .entry(b.to_string())
            .or_insert(0);
        *ab = (*ab + weight).min(cap);
        let ba = artist_co_occurrence
            .entry(b.to_string())
            .or_default()
            .entry(a.to_string())
            .or_insert(0);
        *ba = (*ba + weight).min(cap);
    };

    // 7a. Same-track collaborators & shared-album artists + per-artist release years.
    let mut album_artists: HashMap<String, Vec<String>> = HashMap::new();
    let mut artist_years: HashMap<String, Vec<u16>> = HashMap::new();
    for track in tracks.values() {
        let aids: Vec<&str> = track
            .artists
            .iter()
            .filter_map(|a| a.id.as_deref())
            .filter(|id| *id != "art_various")
            .collect();
        for i in 0..aids.len() {
            for j in (i + 1)..aids.len() {
                add_co_edge(aids[i], aids[j], 2_500, 5_000);
            }
            if let Some(y) = track.year {
                artist_years.entry(aids[i].to_string()).or_default().push(y);
            }
        }
        if let Some(albid) = track.album.as_ref().and_then(|a| a.id.as_ref()) {
            let bucket = album_artists.entry(albid.clone()).or_default();
            for aid in aids {
                if !bucket.iter().any(|x| x == aid) && bucket.len() < 12 {
                    bucket.push(aid.to_string());
                }
            }
        }
    }
    for aids in album_artists.values() {
        for i in 0..aids.len() {
            for j in (i + 1)..aids.len() {
                add_co_edge(&aids[i], &aids[j], 1_500, 4_000);
            }
        }
    }
    let artist_median_year: HashMap<String, u16> = artist_years
        .into_iter()
        .filter_map(|(aid, mut ys)| {
            if ys.is_empty() {
                return None;
            }
            ys.sort_unstable();
            Some((aid, ys[ys.len() / 2]))
        })
        .collect();

    // 7b. Listening-session co-occurrence (consecutive counted plays within 30 minutes).
    let mut prev_play: Option<(DateTime<Utc>, String)> = None;
    for p in &plays {
        if p.played_at > future_guard {
            continue;
        }
        let Some(track) = tracks.get(&p.track_id) else {
            continue;
        };
        if !is_counted_play(p.ms_played, p.completed, track.duration_ms) {
            continue;
        }
        let Some(aid) = track
            .artists
            .first()
            .and_then(|a| a.id.as_deref())
            .filter(|id| *id != "art_various")
        else {
            continue;
        };
        if let Some((prev_dt, ref prev_aid)) = prev_play {
            let gap = (prev_dt - p.played_at).num_minutes().abs();
            if gap <= 30 && prev_aid != aid {
                add_co_edge(prev_aid, aid, 1_000, 4_000);
            }
        }
        prev_play = Some((p.played_at, aid.to_string()));
    }

    // 7c. Co-playlist artists across playlists owned by or shared with this user.
    {
        let mut stmt = conn.prepare(
            "SELECT pi.playlist_id, ta.artist_id
             FROM music_playlist_items pi
             JOIN music_playlists p ON p.id = pi.playlist_id
             JOIN music_track_artists ta ON ta.track_id = pi.track_id
             WHERE ta.artist_id IS NOT NULL
               AND (
                   p.user_id = ?1
                   OR EXISTS (
                       SELECT 1 FROM music_playlist_members pm
                       WHERE pm.playlist_id = p.id AND pm.user_id = ?1
                   )
               )
             LIMIT 1200",
        )?;
        let mut by_pl: HashMap<String, Vec<String>> = HashMap::new();
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (pid, aid) = row?;
            if aid != "art_various" {
                let entry = by_pl.entry(pid).or_default();
                if !entry.iter().any(|x| x == &aid) && entry.len() < 16 {
                    entry.push(aid);
                }
            }
        }
        for aids in by_pl.values() {
            for i in 0..aids.len() {
                for j in (i + 1)..aids.len() {
                    add_co_edge(&aids[i], &aids[j], 1_200, 3_600);
                }
            }
        }
    }

    Ok(UserProfile {
        prefs,
        plays,
        track_user,
        library_tracks,
        tracks,
        recently_skipped,
        track_affinity,
        recent_30d_score,
        artist_affinity,
        album_affinity,
        genre_affinity,
        artist_co_occurrence,
        artist_median_year,
        late_night_plays,
        play_counts_from_history,
        completion_stats,
    })
}

impl UserProfile {
    pub(super) fn is_track_eligible(&self, track: &MusicTrack) -> bool {
        if track.state.hidden || track.state.unavailable {
            return false;
        }
        if track.explicit && !self.prefs.allow_explicit {
            return false;
        }
        let is_fav = track.state.favorite
            || self
                .track_user
                .get(&track.track_ref)
                .is_some_and(|s| s.favorite);
        if !is_fav && self.recently_skipped.contains(&track.track_ref) {
            return false;
        }
        if let Some(sig) = self.track_user.get(&track.track_ref) {
            if sig.hidden {
                return false;
            }
            if sig.rating == Some(1) {
                return false;
            }
        }
        true
    }

    /// Behavioral + structural similarity between two distinct artists (collaborations, shared
    /// albums, listening sessions, playlists, and release-era proximity) — works with `genre = None`.
    pub(super) fn artist_pair_similarity(&self, anchor_id: &str, other_artist_id: &str) -> i64 {
        if anchor_id == other_artist_id {
            return 0;
        }
        let mut score = self
            .artist_co_occurrence
            .get(anchor_id)
            .and_then(|m| m.get(other_artist_id))
            .copied()
            .unwrap_or(0);
        if let (Some(&y1), Some(&y2)) = (
            self.artist_median_year.get(anchor_id),
            self.artist_median_year.get(other_artist_id),
        ) {
            let diff = y1.abs_diff(y2);
            if diff <= 3 {
                score += 600;
            } else if diff <= 6 {
                score += 250;
            }
        }
        score
    }

    /// Affinity boost for a track based on how closely its artists connect to artists the user
    /// already likes (works fully even when every track has `genre = None`).
    pub(super) fn adjacent_artist_affinity(&self, track: &MusicTrack) -> i64 {
        let mut best: i64 = 0;
        for artist in &track.artists {
            let Some(aid) = artist.id.as_deref() else {
                continue;
            };
            if let Some(neighbors) = self.artist_co_occurrence.get(aid) {
                for (other_id, &co_weight) in neighbors {
                    let other_aff = self.artist_affinity.get(other_id).copied().unwrap_or(0);
                    if other_aff > 0 {
                        let contrib = (co_weight / 2) + (other_aff / 4).min(1_200);
                        best = best.max(contrib);
                    }
                }
            }
        }
        best.min(2_500)
    }

    pub(super) fn effective_play_count(&self, track_id: &str) -> u64 {
        let from_tu = self
            .track_user
            .get(track_id)
            .map(|s| s.play_count)
            .unwrap_or(0);
        let from_plays = self
            .play_counts_from_history
            .get(track_id)
            .copied()
            .unwrap_or(0);
        from_tu.max(from_plays)
    }

    fn primary_artist_key(track: &MusicTrack) -> String {
        track
            .artists
            .first()
            .and_then(|a| a.id.clone().or_else(|| Some(a.name.to_ascii_lowercase())))
            .unwrap_or_else(|| "unknown".to_string())
    }

    /// Returns top seed track refs from this user's own history/favorites/onboarding artists.
    pub(super) fn top_seed_tracks(&self, limit: usize) -> Vec<String> {
        let mut ranked: Vec<(i64, String)> = self
            .tracks
            .values()
            .filter(|t| self.is_track_eligible(t))
            .filter_map(|t| {
                let mut score = self.track_affinity.get(&t.track_ref).copied().unwrap_or(0);
                if score <= 0 {
                    // Onboarding-only user: seed from tracks by their picked/favorite artists!
                    let artist_score: i64 = t
                        .artists
                        .iter()
                        .filter_map(|a| a.id.as_deref().and_then(|id| self.artist_affinity.get(id)))
                        .copied()
                        .max()
                        .unwrap_or(0);
                    if artist_score > 0 {
                        score = artist_score / 2;
                    }
                }
                (score > 0).then(|| (score, t.track_ref.clone()))
            })
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        ranked.into_iter().take(limit).map(|(_, id)| id).collect()
    }

    pub(super) fn top_seed_artists(&self, limit: usize) -> Vec<String> {
        let mut ranked: Vec<(i64, String)> = self
            .artist_affinity
            .iter()
            .filter(|(id, &score)| score > 0 && id.as_str() != "art_various")
            .map(|(id, &score)| (score, id.clone()))
            .collect();
        ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        ranked.into_iter().take(limit).map(|(_, id)| id).collect()
    }
}

/// Orders scored tracks while capping artist repetition and avoiding back-to-back same artist.
pub(super) fn select_curated_tracks(
    scored: Vec<(i64, MusicTrack)>,
    seed: u64,
    target: usize,
    max_per_artist: usize,
) -> Vec<MusicTrack> {
    let refs: Vec<(i64, &MusicTrack)> = scored.iter().map(|(s, t)| (*s, t)).collect();
    select_curated_track_refs(refs, seed, target, max_per_artist)
}

/// Zero-copy variant of [`select_curated_tracks`] that only clones the winning `<= target` tracks.
pub(super) fn select_curated_track_refs(
    scored: Vec<(i64, &MusicTrack)>,
    seed: u64,
    target: usize,
    max_per_artist: usize,
) -> Vec<MusicTrack> {
    if scored.is_empty() || target == 0 {
        return Vec::new();
    }
    // Precompute deterministic tie-break hashes once per item instead of hashing inside sort comparisons.
    let mut keyed: Vec<(i64, u64, &MusicTrack)> = scored
        .into_iter()
        .map(|(score, track)| {
            let tie = pool_sample_hash(seed, &track.track_ref);
            (score, tie, track)
        })
        .collect();
    keyed.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    // Deduplicate by track_ref AND primary video_id so one song cannot appear twice.
    let mut seen_refs: HashSet<&str> = HashSet::new();
    let mut seen_vids: HashSet<&str> = HashSet::new();
    let mut pool: Vec<&MusicTrack> = Vec::new();
    for (_, _, track) in keyed {
        if !seen_refs.insert(track.track_ref.as_str()) {
            continue;
        }
        if let Some(ref vid) = track.video_id {
            if !seen_vids.insert(vid.as_str()) {
                continue;
            }
        }
        pool.push(track);
    }

    // Greedy pass enforcing max_per_artist and avoiding consecutive same-artist tracks.
    let mut chosen: Vec<&MusicTrack> = Vec::with_capacity(target.min(pool.len()));
    let mut artist_counts: HashMap<String, usize> = HashMap::new();
    let mut remaining: Vec<&MusicTrack> = Vec::new();
    let mut last_artist: Option<String> = None;

    for track in pool {
        if chosen.len() >= target {
            break;
        }
        let akey = UserProfile::primary_artist_key(track);
        let cnt = artist_counts.get(&akey).copied().unwrap_or(0);
        if cnt >= max_per_artist {
            remaining.push(track);
            continue;
        }
        if last_artist.as_deref() == Some(akey.as_str()) {
            remaining.push(track);
            continue;
        }
        *artist_counts.entry(akey.clone()).or_insert(0) += 1;
        last_artist = Some(akey);
        chosen.push(track);
    }

    // Second pass: place deferred tracks that still fit under max_per_artist, then relax if needed.
    if chosen.len() < target {
        let mut overflow = Vec::new();
        for track in remaining {
            if chosen.len() >= target {
                break;
            }
            let akey = UserProfile::primary_artist_key(track);
            let cnt = artist_counts.get(&akey).copied().unwrap_or(0);
            if cnt < max_per_artist {
                *artist_counts.entry(akey.clone()).or_insert(0) += 1;
                chosen.push(track);
            } else {
                overflow.push(track);
            }
        }
        if chosen.len() < target {
            for track in overflow {
                if chosen.len() >= target {
                    break;
                }
                chosen.push(track);
            }
        }
    }

    chosen.into_iter().cloned().collect()
}
