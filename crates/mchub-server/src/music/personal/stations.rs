use super::*;

// =============================================================================================
// Stations: Personal, Artist & Song Stations + Endless Cursor Pagination
// =============================================================================================

/// The personal station has one name everywhere; its cover is drawn by the web app.
fn personal_station_dto() -> MusicStation {
    MusicStation {
        id: PERSONAL_STATION_ID.to_string(),
        title: "Your Station".to_string(),
        subtitle: Some("Endless mix for you".to_string()),
        seed_kind: "personal".to_string(),
        seed_id: PERSONAL_STATION_ID.to_string(),
        art: None,
        created_at: None,
    }
}

pub(in crate::music) fn station_subtitle(seed_kind: &str) -> String {
    match seed_kind {
        "artist" => "Artist Station".to_string(),
        "track" => "Song Station".to_string(),
        _ => "Personal Station".to_string(),
    }
}

pub(super) fn list_stations_sync(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    demo_mode: bool,
) -> ApiResult<Vec<MusicStation>> {
    let mut out = vec![personal_station_dto()];
    let mut stmt = conn.prepare(
        "SELECT id, seed_kind, seed_id, title, art_url, created_at
         FROM music_stations
         WHERE user_id = ?1
         ORDER BY created_at DESC, id ASC",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, String>(2)?,
            r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?,
            r.get::<_, String>(5)?,
        ))
    })?;
    for row in rows {
        let (id, seed_kind, seed_id, title, art_url, created_at) = row?;
        let art = safe_art_from_stored(crypto, art_url)
            .or_else(|| demo_mode.then(|| demo_art("station", &id)));
        out.push(MusicStation {
            id,
            title,
            subtitle: Some(station_subtitle(&seed_kind)),
            seed_kind,
            seed_id,
            art,
            created_at: Some(created_at),
        });
    }
    Ok(out)
}

pub(super) fn create_station_sync(
    db: &Db,
    crypto: &Crypto,
    user_id: &str,
    demo_mode: bool,
    req: &MusicCreateStationRequest,
    now: DateTime<Utc>,
) -> ApiResult<(bool, MusicStation)> {
    let seed_kind = req.seed_kind.trim().to_ascii_lowercase();
    if seed_kind == "personal" {
        return Ok((false, personal_station_dto()));
    }
    if seed_kind != "artist" && seed_kind != "track" {
        return Err(ApiError::BadRequest(
            "seed_kind must be 'personal', 'artist', or 'track'".into(),
        ));
    }

    let raw_seed = req.seed_id.trim();
    if seed_kind == "track" {
        if !is_valid_music_track_ref(raw_seed) {
            return Err(ApiError::BadRequest("Invalid track seed_id".into()));
        }
    } else if !is_valid_music_entity_id(raw_seed) {
        return Err(ApiError::BadRequest("Invalid artist seed_id".into()));
    }

    let custom_title = req
        .title
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| {
            let truncated: String = s.chars().take(STATION_TITLE_MAX_LEN).collect();
            truncated
        });

    let mut conn = db.conn()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| ApiError::Internal(format!("Station create tx failed: {e}")))?;

    // Normalize `yt:<vid>` to canonical `trk_` if already known in local DB (reads never mint).
    let canonical_seed = if seed_kind == "track" {
        if let Some(vid) = raw_seed.strip_prefix("yt:") {
            tx.query_row(
                "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
                params![vid],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_else(|| raw_seed.to_string())
        } else {
            raw_seed.to_string()
        }
    } else {
        raw_seed.to_string()
    };

    // Idempotent dedupe per (user_id, seed_kind, seed_id).
    let existing: Option<(String, String, Option<String>, String)> = tx
        .query_row(
            "SELECT id, title, art_url, created_at
             FROM music_stations
             WHERE user_id = ?1 AND seed_kind = ?2 AND seed_id = ?3
             LIMIT 1",
            params![user_id, &seed_kind, &canonical_seed],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    if let Some((id, existing_title, art_url, created_at)) = existing {
        let final_title = if let Some(new_title) = custom_title {
            tx.execute(
                "UPDATE music_stations SET title = ?1 WHERE id = ?2 AND user_id = ?3",
                params![&new_title, &id, user_id],
            )?;
            new_title
        } else {
            existing_title
        };
        tx.commit()?;
        let art = safe_art_from_stored(crypto, art_url)
            .or_else(|| demo_mode.then(|| demo_art("station", &id)));
        return Ok((
            false,
            MusicStation {
                id,
                title: final_title,
                subtitle: Some(station_subtitle(&seed_kind)),
                seed_kind,
                seed_id: canonical_seed,
                art,
                created_at: Some(created_at),
            },
        ));
    }

    // Derive default title and art from local metadata if available.
    let (derived_title, derived_art_url): (String, Option<String>) = if seed_kind == "artist" {
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT name, art_url FROM music_artists WHERE id = ?1",
                params![&canonical_seed],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            Some((name, art)) => (format!("{name} Station"), art),
            None => (format!("{canonical_seed} Station"), None),
        }
    } else {
        let row: Option<(String, Option<String>)> = tx
            .query_row(
                "SELECT t.title, COALESCE(t.art_url, a.art_url)
                 FROM music_tracks t
                 LEFT JOIN music_albums a ON a.id = t.album_id
                 WHERE t.id = ?1",
                params![&canonical_seed],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        match row {
            Some((title, art)) => (format!("{title} Station"), art),
            None => ("Song Station".to_string(), None),
        }
    };

    let count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM music_stations WHERE user_id = ?1",
        params![user_id],
        |r| r.get(0),
    )?;
    if count >= STATIONS_PER_USER_MAX {
        return Err(ApiError::BadRequest(format!(
            "You can keep up to {STATIONS_PER_USER_MAX} stations. Remove one first."
        )));
    }

    let final_title = custom_title.unwrap_or(derived_title);
    let id = format!("stn_{}", uuid::Uuid::new_v4().simple());
    let created_at = iso_utc(now);

    tx.execute(
        "INSERT INTO music_stations (id, user_id, seed_kind, seed_id, title, art_url, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            &id,
            user_id,
            &seed_kind,
            &canonical_seed,
            &final_title,
            &derived_art_url,
            &created_at
        ],
    )?;
    tx.commit()?;

    let art = safe_art_from_stored(crypto, derived_art_url)
        .or_else(|| demo_mode.then(|| demo_art("station", &id)));

    Ok((
        true,
        MusicStation {
            id,
            title: final_title,
            subtitle: Some(station_subtitle(&seed_kind)),
            seed_kind,
            seed_id: canonical_seed,
            art,
            created_at: Some(created_at),
        },
    ))
}

pub(super) fn delete_station_sync(db: &Db, user_id: &str, station_id: &str) -> ApiResult<()> {
    if station_id == PERSONAL_STATION_ID {
        return Err(ApiError::BadRequest(
            "Your personal station cannot be deleted".into(),
        ));
    }
    if !is_valid_music_entity_id(station_id) {
        return Err(ApiError::BadRequest("Invalid station id".into()));
    }
    let conn = db.conn()?;
    let affected = conn.execute(
        "DELETE FROM music_stations WHERE id = ?1 AND user_id = ?2",
        params![station_id, user_id],
    )?;
    if affected == 0 {
        return Err(ApiError::NotFound("Station not found".into()));
    }
    Ok(())
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StationSeed {
    Personal,
    Artist(String),
    Track(String),
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct StationCursor {
    page: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    upstream: Option<String>,
}

fn decode_station_cursor(raw: Option<&str>) -> ApiResult<StationCursor> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(StationCursor::default());
    };
    // Support simple `p<N>` format as well as base64url JSON cursor.
    if let Some(num) = raw.strip_prefix('p') {
        if let Ok(page) = num.parse::<u32>() {
            return Ok(StationCursor {
                page,
                upstream: None,
            });
        }
    }
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| ApiError::BadRequest("Invalid station cursor".into()))?;
    serde_json::from_slice::<StationCursor>(&bytes)
        .map_err(|_| ApiError::BadRequest("Invalid station cursor".into()))
}

fn encode_station_cursor(cursor: &StationCursor) -> String {
    if cursor.upstream.is_none() {
        return format!("p{}", cursor.page);
    }
    let bytes = serde_json::to_vec(cursor).unwrap_or_default();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn resolve_station_seed(conn: &Connection, user_id: &str, id: &str) -> ApiResult<StationSeed> {
    if id == PERSONAL_STATION_ID {
        return Ok(StationSeed::Personal);
    }
    if let Some(aid) = id.strip_prefix("artist:") {
        if !is_valid_music_entity_id(aid) {
            return Err(ApiError::BadRequest("Invalid artist station seed".into()));
        }
        return Ok(StationSeed::Artist(aid.to_string()));
    }
    if let Some(tref) = id.strip_prefix("track:") {
        if !is_valid_music_track_ref(tref) {
            return Err(ApiError::BadRequest("Invalid track station seed".into()));
        }
        return Ok(StationSeed::Track(tref.to_string()));
    }
    if !is_valid_music_entity_id(id) {
        return Err(ApiError::BadRequest("Invalid station id".into()));
    }
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT seed_kind, seed_id FROM music_stations WHERE id = ?1 AND user_id = ?2",
            params![id, user_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((seed_kind, seed_id)) = row else {
        return Err(ApiError::NotFound("Station not found".into()));
    };
    match seed_kind.as_str() {
        "personal" => Ok(StationSeed::Personal),
        "artist" => Ok(StationSeed::Artist(seed_id)),
        "track" => Ok(StationSeed::Track(seed_id)),
        _ => Err(ApiError::NotFound("Station not found".into())),
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn build_station_tracks<U: PersonalUpstream>(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &U,
    user_id: &str,
    station_id: &str,
    cursor_raw: Option<&str>,
    throttled: bool,
    now: DateTime<Utc>,
) -> ApiResult<MusicRadioPage> {
    let cursor = decode_station_cursor(cursor_raw)?;
    let db_c = db.clone();
    let crypto_c = crypto.clone();
    let uid = user_id.to_string();
    let sid = station_id.to_string();

    let (seed, profile) = blocking(move || {
        let conn = db_c.conn()?;
        let seed = resolve_station_seed(&conn, &uid, &sid)?;
        let profile = load_user_profile(&conn, &crypto_c, &uid, now)?;
        Ok((seed, profile))
    })
    .await?;

    let mut upstream_tracks: Vec<MusicTrack> = Vec::new();
    let mut next_upstream_cursor: Option<String> = None;

    // Interactive user-pressed station request: uses Foreground lane
    // and does NOT count against the daily background personalization call budget.
    match &seed {
        StationSeed::Track(track_ref) => {
            if let Some(page) = fetch_radio_with_policy(
                cache,
                upstream,
                user_id,
                track_ref,
                cursor.upstream.as_deref(),
                throttled,
                now,
                false,
                Lane::Foreground,
            )
            .await
            {
                next_upstream_cursor = page.next_cursor;
                upstream_tracks = page.tracks;
            }
        }
        StationSeed::Artist(artist_id) => {
            // 1. Fetch cached artist page top tracks (exempt from daily background budget).
            if let Some(snippet) = fetch_artist_snippet_with_policy(
                cache,
                upstream,
                user_id,
                artist_id,
                throttled,
                now,
                false,
                Lane::Foreground,
            )
            .await
            {
                upstream_tracks.extend(snippet.top_tracks);
            }
            // 2. Seed radio from artist's top track (local or from artist snippet).
            let seed_track_ref = profile
                .tracks
                .values()
                .filter(|t| {
                    profile.is_track_eligible(t)
                        && t.artists.iter().any(|a| a.id.as_deref() == Some(artist_id))
                })
                .max_by_key(|t| {
                    (
                        profile
                            .track_affinity
                            .get(&t.track_ref)
                            .copied()
                            .unwrap_or(0),
                        t.track_ref.clone(),
                    )
                })
                .map(|t| t.track_ref.clone())
                .or_else(|| upstream_tracks.first().map(|t| t.track_ref.clone()));

            if let Some(ref tref) = seed_track_ref {
                if let Some(page) = fetch_radio_with_policy(
                    cache,
                    upstream,
                    user_id,
                    tref,
                    cursor.upstream.as_deref(),
                    throttled,
                    now,
                    false,
                    Lane::Foreground,
                )
                .await
                {
                    next_upstream_cursor = page.next_cursor;
                    upstream_tracks.extend(page.tracks);
                }
            }
        }
        StationSeed::Personal => {
            let seeds = profile.top_seed_tracks(3);
            if !seeds.is_empty() {
                let pick_idx = (cursor.page as usize) % seeds.len();
                if let Some(page) = fetch_radio_with_policy(
                    cache,
                    upstream,
                    user_id,
                    &seeds[pick_idx],
                    cursor.upstream.as_deref(),
                    throttled,
                    now,
                    false,
                    Lane::Foreground,
                )
                .await
                {
                    next_upstream_cursor = page.next_cursor;
                    upstream_tracks = page.tracks;
                }
            }
        }
    }

    if !upstream_tracks.is_empty() {
        let db_c = db.clone();
        let uid = user_id.to_string();
        upstream_tracks = blocking(move || {
            let conn = db_c.conn()?;
            store::annotate(&conn, &uid, &mut upstream_tracks)?;
            Ok(upstream_tracks)
        })
        .await?;
    }

    let day = day_bucket(now);
    let scope = format!("station:{station_id}:page:{}", cursor.page);
    let page_seed = deterministic_seed(user_id, &scope, &day);

    let mut scored: Vec<(i64, MusicTrack)> = Vec::new();
    let mut seen_refs: HashSet<String> = HashSet::new();

    match &seed {
        StationSeed::Track(seed_ref) => {
            let seed_track = profile.tracks.get(seed_ref);
            let seed_genre = seed_track
                .and_then(|t| t.genre.as_deref())
                .map(str::to_ascii_lowercase);
            let seed_artists: HashSet<String> = seed_track
                .map(|t| {
                    t.artists
                        .iter()
                        .filter_map(|a| a.id.clone())
                        .collect::<HashSet<_>>()
                })
                .unwrap_or_default();

            // On page 0, include seed track first if eligible.
            if cursor.page == 0 {
                if let Some(st) = seed_track {
                    if profile.is_track_eligible(st) && seen_refs.insert(st.track_ref.clone()) {
                        scored.push((20_000, st.clone()));
                    }
                }
            }
            for (idx, t) in upstream_tracks.into_iter().enumerate() {
                if profile.is_track_eligible(&t) && seen_refs.insert(t.track_ref.clone()) {
                    let jitter = (deterministic_tie_break(page_seed, &t.track_ref) % 400) as i64;
                    scored.push((6_000 - (idx as i64) * 30 + jitter, t));
                }
            }
            for t in profile.tracks.values() {
                if !profile.is_track_eligible(t) || !seen_refs.insert(t.track_ref.clone()) {
                    continue;
                }
                if cursor.page > 0 && &t.track_ref == seed_ref {
                    continue;
                }
                let same_artist = t
                    .artists
                    .iter()
                    .any(|a| a.id.as_ref().is_some_and(|id| seed_artists.contains(id)));
                let same_genre = seed_genre.as_deref().is_some_and(|sg| {
                    t.genre
                        .as_deref()
                        .is_some_and(|g| g.eq_ignore_ascii_case(sg))
                });
                let pair_sim = seed_artists
                    .iter()
                    .flat_map(|sa| {
                        t.artists
                            .iter()
                            .filter_map(move |a| a.id.as_deref().map(|oa| (sa.as_str(), oa)))
                    })
                    .map(|(sa, oa)| profile.artist_pair_similarity(sa, oa))
                    .max()
                    .unwrap_or(0);
                let aff = profile
                    .track_affinity
                    .get(&t.track_ref)
                    .copied()
                    .unwrap_or(0);
                let mut s =
                    aff / 3 + (deterministic_tie_break(page_seed, &t.track_ref) % 900) as i64;
                if same_artist {
                    s += 3_200;
                }
                if same_genre {
                    s += 2_200;
                } else if pair_sim > 0 {
                    s += pair_sim.min(2_400);
                }
                scored.push((s, t.clone()));
            }
        }

        StationSeed::Artist(artist_id) => {
            let mut artist_genres: HashSet<String> = HashSet::new();
            for t in profile.tracks.values() {
                if t.artists.iter().any(|a| a.id.as_deref() == Some(artist_id)) {
                    if let Some(ref g) = t.genre {
                        artist_genres.insert(g.to_ascii_lowercase());
                    }
                }
            }
            for t in upstream_tracks {
                if profile.is_track_eligible(&t) && seen_refs.insert(t.track_ref.clone()) {
                    let by_seed = t.artists.iter().any(|a| a.id.as_deref() == Some(artist_id));
                    let base = if by_seed { 7_000 } else { 4_500 };
                    let jitter = (deterministic_tie_break(page_seed, &t.track_ref) % 900) as i64;
                    scored.push((base + jitter, t));
                }
            }
            for t in profile.tracks.values() {
                if !profile.is_track_eligible(t) || !seen_refs.insert(t.track_ref.clone()) {
                    continue;
                }
                let by_seed = t.artists.iter().any(|a| a.id.as_deref() == Some(artist_id));
                let same_genre = t
                    .genre
                    .as_deref()
                    .is_some_and(|g| artist_genres.contains(&g.to_ascii_lowercase()));
                let pair_sim = t
                    .artists
                    .iter()
                    .filter_map(|a| a.id.as_deref())
                    .map(|oa| profile.artist_pair_similarity(artist_id, oa))
                    .max()
                    .unwrap_or(0);
                let aff = profile
                    .track_affinity
                    .get(&t.track_ref)
                    .copied()
                    .unwrap_or(0);
                let mut s =
                    aff / 3 + (deterministic_tie_break(page_seed, &t.track_ref) % 1_200) as i64;
                if by_seed {
                    s += 6_000;
                } else if same_genre {
                    s += 2_600;
                } else if pair_sim > 0 {
                    s += pair_sim.min(2_600);
                }
                scored.push((s, t.clone()));
            }
        }

        StationSeed::Personal => {
            // Blend familiar favorites + library + discovery/upstream radio, rotating per page!
            for t in upstream_tracks {
                if profile.is_track_eligible(&t) && seen_refs.insert(t.track_ref.clone()) {
                    let jitter = (deterministic_tie_break(page_seed, &t.track_ref) % 2_000) as i64;
                    scored.push((2_200 + jitter, t));
                }
            }
            for t in profile.tracks.values() {
                if !profile.is_track_eligible(t) || !seen_refs.insert(t.track_ref.clone()) {
                    continue;
                }
                let aff = profile
                    .track_affinity
                    .get(&t.track_ref)
                    .copied()
                    .unwrap_or(0);
                let artist_aff = t
                    .artists
                    .iter()
                    .filter_map(|a| {
                        a.id.as_deref()
                            .and_then(|id| profile.artist_affinity.get(id))
                    })
                    .copied()
                    .max()
                    .unwrap_or(0);
                let genre_aff = t
                    .genre
                    .as_deref()
                    .and_then(|g| profile.genre_affinity.get(&g.to_ascii_lowercase()))
                    .copied()
                    .unwrap_or(0);
                let adj_aff = profile.adjacent_artist_affinity(t);
                let jitter = (deterministic_tie_break(page_seed, &t.track_ref) % 2_800) as i64;
                let s = aff + artist_aff / 3 + adj_aff.max(genre_aff / 5) / 3 + jitter;
                scored.push((s, t.clone()));
            }
        }
    }

    let max_per_artist = match seed {
        StationSeed::Artist(_) => 5,
        StationSeed::Track(_) => 3,
        StationSeed::Personal => 2,
    };

    let tracks = select_curated_tracks(scored, page_seed, STATION_PAGE_SIZE, max_per_artist);
    let next_cursor = if tracks.is_empty() {
        None
    } else {
        Some(encode_station_cursor(&StationCursor {
            page: cursor.page.saturating_add(1),
            upstream: next_upstream_cursor,
        }))
    };

    Ok(MusicRadioPage {
        tracks,
        next_cursor,
    })
}
