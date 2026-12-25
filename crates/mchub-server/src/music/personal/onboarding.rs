use super::*;

// =============================================================================================
// Onboarding (Pre-filled from YouTube Official Artist Subscriptions, Skippable, Once Only)
// =============================================================================================

#[derive(Debug)]
pub(super) struct OnboardingSubmitOutcome {
    pub(super) response: MusicOnboardingArtistsResponse,
    pub(super) prefs_revision: i64,
    pub(super) prefs_json: String,
    pub(super) library_revision: Option<i64>,
    #[allow(dead_code)]
    pub(super) picked_artist_ids: Vec<String>,
}

/// Server-verified artist metadata recorded in `music_kv_cache` whenever the server itself returns
/// an artist from charts, artist search, or an artist page lookup. Prevents trusting browser names/art.
#[derive(Clone, Debug, Serialize, Deserialize)]
struct VerifiedArtistRecord {
    id: String,
    name: String,
    art_url: Option<String>,
}

fn normalize_artist_art_for_storage(art: Option<&MusicArt>) -> Option<String> {
    let url = art.map(|a| a.url.as_str())?;
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with("/api/hub/music/demo-art/") {
        return Some(trimmed.to_string());
    }
    crate::tube::normalize_stored_img_url(trimmed)
}

pub(super) fn record_verified_artist(
    cache: &TubeCache,
    artist: &MusicArtistSummary,
    now: DateTime<Utc>,
) {
    let id = artist.id.trim();
    let name = artist.name.trim();
    if !is_valid_music_entity_id(id) || id == "art_various" || name.is_empty() {
        return;
    }
    let rec = VerifiedArtistRecord {
        id: id.to_string(),
        name: name.to_string(),
        art_url: normalize_artist_art_for_storage(artist.art.as_ref()),
    };
    let key = format!("personal:known_artist:{id}");
    if let Ok(json) = serde_json::to_string(&rec) {
        let _ = cache.put_music_kv_at(
            &key,
            "personal_known_artist",
            &json,
            ARTIST_CACHE_TTL,
            now.timestamp(),
        );
    }
}

fn load_verified_artist(
    cache: &TubeCache,
    artist_id: &str,
    now: DateTime<Utc>,
) -> Option<VerifiedArtistRecord> {
    let key = format!("personal:known_artist:{artist_id}");
    let raw = cache
        .get_music_kv_at(&key, now.timestamp())
        .ok()
        .flatten()?;
    let rec = serde_json::from_str::<VerifiedArtistRecord>(&raw).ok()?;
    if rec.id == artist_id && !rec.name.trim().is_empty() {
        Some(rec)
    } else {
        None
    }
}

fn extract_chart_artists(charts: &MusicChartsPage, limit: usize) -> Vec<MusicArtistSummary> {
    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // Priority 1: explicit Artist cards (e.g. "Top artists" shelf).
    for shelf in &charts.shelves {
        for item in &shelf.items {
            if let MusicItem::Artist(art) = item {
                let id = art.id.trim();
                let name = art.name.trim();
                if is_valid_music_entity_id(id)
                    && id != "art_various"
                    && !name.is_empty()
                    && seen.insert(id.to_string())
                {
                    let mut clean = art.clone();
                    clean.in_library = false;
                    clean.favorite = false;
                    if clean.subtitle.is_none() {
                        clean.subtitle = Some("Popular on charts".to_string());
                    }
                    out.push(clean);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }

    // Priority 2: distinct artists referenced by chart albums/tracks if no dedicated artist shelf filled cap.
    for shelf in &charts.shelves {
        for item in &shelf.items {
            let (refs, fallback_art) = match item {
                MusicItem::Album(alb) => (&alb.artists, alb.art.as_ref()),
                MusicItem::Track(trk) | MusicItem::Video(trk) => (&trk.artists, trk.art.as_ref()),
                _ => continue,
            };
            for a in refs {
                let Some(id) = a.id.as_deref().map(str::trim) else {
                    continue;
                };
                let name = a.name.trim();
                if is_valid_music_entity_id(id)
                    && id != "art_various"
                    && !name.is_empty()
                    && seen.insert(id.to_string())
                {
                    out.push(MusicArtistSummary {
                        id: id.to_string(),
                        name: name.to_string(),
                        art: fallback_art.cloned(),
                        subtitle: Some("Popular on charts".to_string()),
                        in_library: false,
                        favorite: false,
                    });
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }

    out
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn onboarding_artists_with<U: PersonalUpstream>(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &U,
    user_id: &str,
    query: Option<&str>,
    demo_mode: bool,
    throttled: bool,
    now: DateTime<Utc>,
) -> ApiResult<MusicOnboardingArtistsResponse> {
    let trimmed_q = query.map(str::trim).filter(|s| !s.is_empty());

    let db_c = db.clone();
    let cache_c = cache.clone();
    let crypto_c = crypto.clone();
    let uid = user_id.to_string();
    let mut base = blocking(move || {
        let conn = db_c.conn()?;
        onboarding_artists_sync(&conn, &cache_c, &crypto_c, &uid, demo_mode)
    })
    .await?;

    // Case A: Typed artist search — search YouTube Music via catalog seam (Foreground lane)
    // and combine with matching official subscriptions / local artists.
    if let Some(q) = trimmed_q {
        let needle = q.to_ascii_lowercase();
        let mut results: Vec<MusicOnboardingArtist> = Vec::new();
        let mut seen: HashSet<String> = HashSet::new();

        for cand in base.candidates.drain(..) {
            let matches_query = cand.artist.name.to_ascii_lowercase().contains(&needle)
                || cand
                    .artist
                    .subtitle
                    .as_deref()
                    .is_some_and(|s| s.to_ascii_lowercase().contains(&needle));
            if matches_query && seen.insert(cand.artist.id.clone()) {
                results.push(cand);
            }
        }

        if !throttled || demo_mode {
            if let Ok(found) = upstream.search_artists(user_id, q, Lane::Foreground).await {
                for mut art in found {
                    let id = art.id.trim().to_string();
                    if !is_valid_music_entity_id(&id)
                        || id == "art_various"
                        || art.name.trim().is_empty()
                    {
                        continue;
                    }
                    art.id = id.clone();
                    record_verified_artist(cache, &art, now);
                    if seen.insert(id) {
                        results.push(MusicOnboardingArtist {
                            artist: art,
                            from_tube_subscription: false,
                            preselected: false,
                        });
                        if results.len() >= ONBOARDING_CANDIDATE_CAP {
                            break;
                        }
                    }
                }
            }
        }

        return Ok(MusicOnboardingArtistsResponse {
            already_done: base.already_done,
            candidates: results,
        });
    }

    // Case B: Empty query — keep official YouTube artist subscriptions + local DB artists,
    // and fill any remaining slots up to ONBOARDING_CANDIDATE_CAP from the charts (Foreground lane:
    // someone is looking at the picker)
    // so a brand-new server with an empty database still opens a rich artist picker!
    if !base.already_done
        && base.candidates.len() < ONBOARDING_CANDIDATE_CAP
        && (!throttled || demo_mode)
    {
        if let Ok(charts) = upstream.charts_page(user_id, None, Lane::Foreground).await {
            let mut seen: HashSet<String> = base
                .candidates
                .iter()
                .map(|c| c.artist.id.clone())
                .collect();
            for art in extract_chart_artists(&charts, ONBOARDING_CANDIDATE_CAP) {
                record_verified_artist(cache, &art, now);
                if seen.insert(art.id.clone()) {
                    base.candidates.push(MusicOnboardingArtist {
                        artist: art,
                        from_tube_subscription: false,
                        preselected: false,
                    });
                    if base.candidates.len() >= ONBOARDING_CANDIDATE_CAP {
                        break;
                    }
                }
            }
        }
    }

    Ok(base)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn submit_onboarding_with<U: PersonalUpstream>(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    upstream: &U,
    user_id: &str,
    demo_mode: bool,
    throttled: bool,
    req: &MusicOnboardingSubmitRequest,
    now: DateTime<Utc>,
) -> ApiResult<OnboardingSubmitOutcome> {
    if req.artist_ids.len() > ONBOARDING_MAX_PICKS {
        return Err(ApiError::BadRequest(format!(
            "At most {ONBOARDING_MAX_PICKS} artists may be selected"
        )));
    }
    let mut unique_ids: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for raw in &req.artist_ids {
        let id = raw.trim();
        if !is_valid_music_entity_id(id) {
            return Err(ApiError::BadRequest(format!("Invalid artist id '{id}'")));
        }
        if id != "art_various" && seen.insert(id.to_string()) {
            unique_ids.push(id.to_string());
        }
    }

    // Resolve any picked artist ID not yet in SQLite via server-side verified cache or cached
    // catalogue artist lookup — never trusting names or picture URLs supplied by the browser.
    let mut verified_map: HashMap<String, VerifiedArtistRecord> = HashMap::new();
    if !req.skipped && !unique_ids.is_empty() {
        let db_c = db.clone();
        let uid = user_id.to_string();
        let ids_check = unique_ids.clone();
        let missing_ids: Vec<String> = blocking(move || {
            let conn = db_c.conn()?;
            let mut missing = Vec::new();
            for arid in ids_check {
                let in_artists: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM music_artists WHERE id = ?1)",
                    params![&arid],
                    |r| r.get::<_, i64>(0).map(|v| v != 0),
                )?;
                if in_artists {
                    continue;
                }
                let in_subs: bool = conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tube_subscriptions WHERE user_id = ?1 AND channel_id = ?2)",
                    params![&uid, &arid],
                    |r| r.get::<_, i64>(0).map(|v| v != 0),
                )?;
                if !in_subs {
                    missing.push(arid);
                }
            }
            Ok(missing)
        })
        .await?;

        let mut lookups = 0;
        for arid in missing_ids {
            if let Some(rec) = load_verified_artist(cache, &arid, now) {
                verified_map.insert(arid, rec);
                continue;
            }
            if throttled && !demo_mode {
                return Err(ApiError::BadRequest(format!("Unknown artist '{arid}'")));
            }
            // The setup page only offers artists this server has met, so this is the exception.
            if lookups == ONBOARDING_MAX_LOOKUPS {
                return Err(ApiError::BadRequest(
                    "Too many unknown artists; choose from the ones on the page".into(),
                ));
            }
            lookups += 1;
            let page = upstream
                .artist_page(&arid, Lane::Foreground)
                .await
                .map_err(|_| ApiError::BadRequest(format!("Unknown artist '{arid}'")))?;
            let name = page.artist.name.trim();
            if name.is_empty() {
                return Err(ApiError::BadRequest(format!("Unknown artist '{arid}'")));
            }
            let mut summary = page.artist;
            summary.id = arid.clone();
            record_verified_artist(cache, &summary, now);
            verified_map.insert(
                arid.clone(),
                VerifiedArtistRecord {
                    id: arid,
                    name: summary.name,
                    art_url: normalize_artist_art_for_storage(summary.art.as_ref()),
                },
            );
        }
    }

    let db_c = db.clone();
    let cache_c = cache.clone();
    let crypto_c = crypto.clone();
    let uid = user_id.to_string();
    let req_c = req.clone();
    blocking(move || {
        submit_onboarding_sync_with_verified(
            &db_c,
            &cache_c,
            &crypto_c,
            &uid,
            demo_mode,
            &req_c,
            &verified_map,
            now,
        )
    })
    .await
}

pub(super) fn onboarding_artists_sync(
    conn: &Connection,
    cache: &TubeCache,
    crypto: &Crypto,
    user_id: &str,
    demo_mode: bool,
) -> ApiResult<MusicOnboardingArtistsResponse> {
    let (prefs, _, _) = load_user_prefs(conn, user_id)?;

    // 1. Read this user's YouTube subscriptions from `tube_subscriptions`.
    let mut subs: Vec<(String, String, Option<String>)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT channel_id, channel_name, channel_avatar_url
             FROM tube_subscriptions
             WHERE user_id = ?1
             ORDER BY created_at DESC, channel_id ASC",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            subs.push(row?);
        }
    }

    // 2. Check which subscribed channels are ALREADY marked as official artists in `tube_channel_kinds`
    //    (zero upstream lookups!). In demo mode, also recognize demo official artist channels.
    let sub_ids: Vec<String> = subs.iter().map(|(cid, _, _)| cid.clone()).collect();
    let known_kinds = cache.get_channel_kinds(&sub_ids)?;
    let official_sub_ids: HashSet<String> = subs
        .iter()
        .filter(|(cid, _, _)| {
            matches!(
                known_kinds.get(cid),
                Some(ChannelKindState::Decided(TubeImportKind::Artist))
            ) || (demo_mode
                && !known_kinds.contains_key(cid)
                && crate::tube::demo::demo_channel_kind(cid) == TubeImportKind::Artist)
        })
        .map(|(cid, _, _)| cid.clone())
        .collect();

    // 3. Load shared `music_artists` ordered by catalog track count DESC, then sort_name ASC.
    let mut catalog_artist_ids: Vec<String> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT a.id
             FROM music_artists a
             LEFT JOIN music_track_artists ta ON ta.artist_id = a.id
             WHERE a.id <> 'art_various'
             GROUP BY a.id
             ORDER BY COUNT(ta.track_id) DESC, a.sort_name ASC, a.id ASC
             LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![ONBOARDING_CANDIDATE_CAP as i64], |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            catalog_artist_ids.push(row?);
        }
    }

    let mut all_ids_to_load: Vec<String> = official_sub_ids.iter().cloned().collect();
    all_ids_to_load.extend(catalog_artist_ids.iter().cloned());
    let loaded_artists = load_artists_batch(conn, crypto, user_id, &all_ids_to_load)?;

    let mut candidates: Vec<MusicOnboardingArtist> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    // Place pre-filled official-artist YouTube subscriptions first!
    for (cid, cname, avatar_url) in &subs {
        if !official_sub_ids.contains(cid) || !seen.insert(cid.clone()) {
            continue;
        }
        let artist = if let Some(mut existing) = loaded_artists.get(cid).cloned() {
            if existing.subtitle.is_none() {
                existing.subtitle = Some("From your YouTube subscriptions".to_string());
            }
            existing
        } else {
            let display = if cname.trim().is_empty() {
                cid.clone()
            } else {
                cname.clone()
            };
            MusicArtistSummary {
                id: cid.clone(),
                name: display,
                art: safe_art_from_stored(crypto, avatar_url.clone()),
                subtitle: Some("From your YouTube subscriptions".to_string()),
                in_library: false,
                favorite: false,
            }
        };
        candidates.push(MusicOnboardingArtist {
            artist,
            from_tube_subscription: true,
            preselected: true,
        });
    }

    // Append catalog artists up to cap.
    for arid in catalog_artist_ids {
        if candidates.len() >= ONBOARDING_CANDIDATE_CAP {
            break;
        }
        if !seen.insert(arid.clone()) {
            continue;
        }
        let Some(artist) = loaded_artists.get(&arid).cloned() else {
            continue;
        };
        candidates.push(MusicOnboardingArtist {
            artist,
            from_tube_subscription: false,
            preselected: false,
        });
    }

    Ok(MusicOnboardingArtistsResponse {
        already_done: prefs.onboarding_done,
        candidates,
    })
}

#[allow(dead_code)]
pub(super) fn submit_onboarding_sync(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    user_id: &str,
    demo_mode: bool,
    req: &MusicOnboardingSubmitRequest,
    now: DateTime<Utc>,
) -> ApiResult<OnboardingSubmitOutcome> {
    submit_onboarding_sync_with_verified(
        db,
        cache,
        crypto,
        user_id,
        demo_mode,
        req,
        &HashMap::new(),
        now,
    )
}

#[allow(clippy::too_many_arguments)]
fn submit_onboarding_sync_with_verified(
    db: &Db,
    cache: &TubeCache,
    crypto: &Crypto,
    user_id: &str,
    demo_mode: bool,
    req: &MusicOnboardingSubmitRequest,
    verified_artists: &HashMap<String, VerifiedArtistRecord>,
    now: DateTime<Utc>,
) -> ApiResult<OnboardingSubmitOutcome> {
    if req.artist_ids.len() > ONBOARDING_MAX_PICKS {
        return Err(ApiError::BadRequest(format!(
            "At most {ONBOARDING_MAX_PICKS} artists may be selected"
        )));
    }
    let mut unique_ids: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for raw in &req.artist_ids {
        let id = raw.trim();
        if !is_valid_music_entity_id(id) {
            return Err(ApiError::BadRequest(format!("Invalid artist id '{id}'")));
        }
        if id != "art_various" && seen.insert(id.to_string()) {
            unique_ids.push(id.to_string());
        }
    }

    let now_s = iso_utc(now);
    let mut conn = db.conn()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| ApiError::Internal(format!("Onboarding tx failed: {e}")))?;

    let mut added_any = false;
    if !req.skipped {
        for arid in &unique_ids {
            // Verify artist exists in `music_artists`, materialize from this user's
            // `tube_subscriptions`, or materialize from server-verified search/charts/artist lookup.
            let exists_in_artists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM music_artists WHERE id = ?1)",
                params![arid],
                |r| r.get::<_, i64>(0).map(|v| v != 0),
            )?;
            if !exists_in_artists {
                let sub_row: Option<(String, Option<String>)> = tx
                    .query_row(
                        "SELECT channel_name, channel_avatar_url
                         FROM tube_subscriptions
                         WHERE user_id = ?1 AND channel_id = ?2",
                        params![user_id, arid],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let (name, avatar_url) = if let Some((cname, avatar_url)) = sub_row {
                    let name = if cname.trim().is_empty() {
                        arid.clone()
                    } else {
                        cname
                    };
                    (name, avatar_url)
                } else if let Some(verified) = verified_artists.get(arid) {
                    (verified.name.clone(), verified.art_url.clone())
                } else {
                    return Err(ApiError::BadRequest(format!("Unknown artist '{arid}'")));
                };
                tx.execute(
                    "INSERT OR IGNORE INTO music_artists (id, name, sort_name, art_url, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![arid, &name, music_sort_key(&name), avatar_url, &now_s],
                )?;
            }

            tx.execute(
                "INSERT OR IGNORE INTO music_library_artists (user_id, artist_id, added_at)
                 VALUES (?1, ?2, ?3)",
                params![user_id, arid, &now_s],
            )?;
            tx.execute(
                "INSERT INTO music_entity_user (user_id, kind, id, favorite, favorited_at)
                 VALUES (?1, 'artist', ?2, 1, ?3)
                 ON CONFLICT(user_id, kind, id) DO UPDATE SET
                     favorite = 1,
                     favorited_at = COALESCE(music_entity_user.favorited_at, excluded.favorited_at)",
                params![user_id, arid, &now_s],
            )?;
            added_any = true;
        }
    }

    let library_revision = if added_any {
        Some(store::bump_library_revision(&tx, user_id)?)
    } else {
        None
    };

    // Permanently mark `onboarding_done = true` while preserving every other pref.
    let (mut prefs, _, _) = load_user_prefs(&tx, user_id)?;
    prefs.onboarding_done = true;
    let prefs_json = serde_json::to_string(&prefs)?;
    let prefs_revision: i64 = tx.query_row(
        "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at)
         VALUES (?1, ?2, 1, ?3)
         ON CONFLICT(user_id) DO UPDATE SET
             prefs_json = excluded.prefs_json,
             revision = music_prefs.revision + 1,
             updated_at = excluded.updated_at
         RETURNING revision",
        params![user_id, &prefs_json, &now_s],
        |r| r.get(0),
    )?;

    tx.commit()?;

    let response = onboarding_artists_sync(&conn, cache, crypto, user_id, demo_mode)?;
    Ok(OnboardingSubmitOutcome {
        response,
        prefs_revision,
        prefs_json,
        library_revision,
        picked_artist_ids: if req.skipped { Vec::new() } else { unique_ids },
    })
}
