//! Shared Music SQLite persistence primitives in `mchub.sqlite` (schema v18).
//!
//! Every writer across Catalogue, Library, Playlists, Playback, Personal and Social MUST go
//! through [`resolve_or_mint_track`] (never raw `INSERT INTO music_tracks`), so multiple
//! YouTube video IDs (`atv`, `omv`, `ugc`) for one song converge onto a single canonical
//! `trk_<id>` without mint races.

use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use chrono::{SecondsFormat, Utc};
use mchub_models::{
    is_valid_music_track_ref, is_valid_yt_video_id, music_sort_key, MusicAlbumKind, MusicAlbumRef,
    MusicArt, MusicArtistRef, MusicTrack, MusicTrackState,
};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::{HashMap, HashSet};

/// SQL `ORDER BY` fragment placing A-Z sort keys first and `#` (digits/symbols) last.
pub const SQL_SORT_TITLE_ASC: &str =
    "CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC, t.sort_title ASC";
pub const SQL_SORT_TITLE_DESC: &str =
    "CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END DESC, t.sort_title DESC";
pub const SQL_SORT_ARTIST_ASC: &str =
    "CASE WHEN substr(t.sort_artist, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC, t.sort_artist ASC, t.sort_title ASC";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackSourceKind {
    Atv,
    Omv,
    Ugc,
}

impl TrackSourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Atv => "atv",
            Self::Omv => "omv",
            Self::Ugc => "ugc",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "omv" => Self::Omv,
            "ugc" => Self::Ugc,
            _ => Self::Atv,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackSourceInput {
    pub video_id: String,
    pub kind: TrackSourceKind,
    pub duration_ms: Option<u64>,
    pub is_primary: bool,
}

#[derive(Clone, Debug, Default)]
pub struct TrackMintInput {
    /// Optional existing reference (`trk_<id>` or `yt:<videoId>`).
    pub track_ref: Option<String>,
    /// Optional deterministic canonical ID for demo seeding (`trk_...`).
    pub preferred_id: Option<String>,
    pub title: String,
    pub artists: Vec<MusicArtistRef>,
    pub album: Option<MusicAlbumRef>,
    pub album_kind: Option<MusicAlbumKind>,
    pub is_compilation: bool,
    pub disc_no: Option<u16>,
    pub track_no: Option<u16>,
    pub duration_ms: Option<u64>,
    pub explicit: bool,
    pub year: Option<u16>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub art_url: Option<String>,
    pub sources: Vec<TrackSourceInput>,
}

/// The viewer to load songs for when they are stored, cached or shown for everyone: nobody's own
/// song names end up there, and nobody's "no explicit songs" leaves any out.
pub(crate) const SHARED_VIEWER: &str = "";

impl TrackMintInput {
    /// What is needed to store `track`. Song records are shared by everyone, so `track` must be
    /// loaded for [`SHARED_VIEWER`], without anyone's own edits.
    pub fn from_track(track: &MusicTrack) -> Self {
        let mut sources = Vec::new();
        if let Some(vid) = track
            .video_id
            .as_deref()
            .filter(|v| is_valid_yt_video_id(v))
        {
            sources.push(TrackSourceInput {
                video_id: vid.to_string(),
                kind: if track.is_video {
                    TrackSourceKind::Omv
                } else {
                    TrackSourceKind::Atv
                },
                duration_ms: track.duration_ms,
                is_primary: !track.is_video,
            });
        }
        if let Some(omv) = track
            .music_video_id
            .as_deref()
            .filter(|v| is_valid_yt_video_id(v))
        {
            if !sources.iter().any(|s| s.video_id == omv) {
                sources.push(TrackSourceInput {
                    video_id: omv.to_string(),
                    kind: TrackSourceKind::Omv,
                    duration_ms: track.duration_ms,
                    is_primary: sources.is_empty(),
                });
            }
        }
        Self {
            track_ref: (!track.track_ref.is_empty()).then(|| track.track_ref.clone()),
            preferred_id: None,
            title: track.title.clone(),
            artists: track.artists.clone(),
            album: track.album.clone(),
            album_kind: None,
            is_compilation: false,
            disc_no: track.disc_no,
            track_no: track.track_no,
            duration_ms: track.duration_ms,
            explicit: track.explicit,
            year: track.year,
            genre: track.genre.clone(),
            composer: track.composer.clone(),
            art_url: storable_art_url(track.art.as_ref()),
            sources,
        }
    }
}

/// The address to store for a cover: the original one, never the signed one made for a page,
/// which stops working when the server's key changes.
pub(crate) fn storable_art_url(art: Option<&MusicArt>) -> Option<String> {
    let url = art?.url.trim();
    if url.starts_with("/api/hub/music/demo-art/") {
        return Some(url.to_string());
    }
    crate::tube::normalize_stored_img_url(url)
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn mint_track_id() -> String {
    format!("trk_{}", uuid::Uuid::new_v4().simple())
}

fn clean_opt(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Resolves any known `trk_` or `video_id` to its canonical `music_tracks.id`, attaches any
/// newly learned YouTube source IDs (`atv` / `omv` / `ugc`) and backfills missing metadata,
/// or inserts a fresh `trk_<id>` row inside the caller's transaction.
///
/// Callers MUST open `tx` with [`TransactionBehavior::Immediate`] when racing writers are
/// possible (see [`MusicStore::resolve_or_mint`]). Because `music_track_sources.video_id` is
/// the PRIMARY KEY, two writers can never mint duplicate `trk_` rows for the same video ID.
pub fn resolve_or_mint_track(tx: &Transaction<'_>, input: &TrackMintInput) -> ApiResult<String> {
    resolve_or_mint_track_excluding(tx, input, &HashSet::new())
}

/// Variant of [`resolve_or_mint_track`] that refuses metadata-based convergence onto any track ID
/// in `exclude_ids` (used while ingesting an album page so two distinct rows on the same album
/// can never collapse into one track).
pub fn resolve_or_mint_track_excluding(
    tx: &Transaction<'_>,
    input: &TrackMintInput,
    exclude_ids: &HashSet<String>,
) -> ApiResult<String> {
    let now = now_iso();

    // 1. Collect all known video IDs from `sources` + `yt:<id>` track_ref.
    let mut sources: Vec<TrackSourceInput> = Vec::with_capacity(input.sources.len() + 1);
    let mut seen_vids = HashSet::new();
    for s in &input.sources {
        let vid = s.video_id.trim();
        if is_valid_yt_video_id(vid) && seen_vids.insert(vid.to_string()) {
            sources.push(TrackSourceInput {
                video_id: vid.to_string(),
                kind: s.kind,
                duration_ms: s.duration_ms,
                is_primary: s.is_primary,
            });
        }
    }
    if let Some(ref tref) = input.track_ref {
        if let Some(vid) = tref.strip_prefix("yt:") {
            if is_valid_yt_video_id(vid) && seen_vids.insert(vid.to_string()) {
                sources.push(TrackSourceInput {
                    video_id: vid.to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: input.duration_ms,
                    is_primary: sources.is_empty(),
                });
            }
        }
    }

    // 2. Look up existing canonical `track_id` by explicit `trk_` ref, any video_id, or matching
    //    recording identity. Multiple stored rows are merged ONLY when every pair is proven
    //    compatible (refusing conflicting title, artist, duration, explicit flag, album version,
    //    or same-album position).
    let mut source_matched_ids: Vec<String> = Vec::new();
    let mut explicit_ref_id: Option<String> = None;
    fn push_matched(matched: &mut Vec<String>, id: String) {
        if !matched.contains(&id) {
            matched.push(id);
        }
    }
    if let Some(ref tref) = input.track_ref {
        if tref.starts_with("trk_") && is_valid_music_track_ref(tref) {
            if let Some(found) = tx
                .query_row(
                    "SELECT id FROM music_tracks WHERE id = ?1",
                    params![tref],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                explicit_ref_id = Some(found.clone());
                push_matched(&mut source_matched_ids, found);
            }
        } else if let Some(vid) = tref.strip_prefix("yt:").filter(|v| is_valid_yt_video_id(v)) {
            if let Some(found) = tx
                .query_row(
                    "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
                    params![vid],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                explicit_ref_id = Some(found.clone());
                push_matched(&mut source_matched_ids, found);
            }
        }
    }
    for s in &sources {
        if let Some(found) = tx
            .query_row(
                "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
                params![&s.video_id],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            push_matched(&mut source_matched_ids, found);
        }
    }

    let existing_id: Option<String> = if source_matched_ids.len() > 1 {
        if crate::music::dedup::are_stored_tracks_link_compatible(tx, &source_matched_ids)? {
            let winner = crate::music::dedup::choose_canonical_winner(tx, &source_matched_ids)?
                .unwrap_or_else(|| source_matched_ids[0].clone());
            for other in &source_matched_ids {
                if other != &winner {
                    crate::music::dedup::merge_track_into_tx(tx, other, &winner, &now)?;
                }
            }
            Some(winner)
        } else {
            // Incompatible stored tracks linked via upstream video IDs must stay separate.
            explicit_ref_id.or_else(|| source_matched_ids.into_iter().next())
        }
    } else if source_matched_ids.len() == 1 {
        let only_id = source_matched_ids.into_iter().next().unwrap();
        let mut target_id = only_id.clone();
        if !input.artists.is_empty() {
            // A placeholder row stored earlier without artists can converge once metadata arrives,
            // provided all matched rows are mutually compatible.
            let had_artists: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM music_track_artists WHERE track_id = ?1)",
                params![&only_id],
                |r| r.get(0),
            )?;
            if !had_artists {
                let mut ex = exclude_ids.clone();
                ex.insert(only_id.clone());
                let meta_matches = crate::music::dedup::find_matching_track_ids_tx(tx, input, &ex)?;
                if !meta_matches.is_empty() {
                    let mut combined = vec![only_id.clone()];
                    for m in meta_matches {
                        push_matched(&mut combined, m);
                    }
                    if crate::music::dedup::are_stored_tracks_link_compatible(tx, &combined)? {
                        let winner = crate::music::dedup::choose_canonical_winner(tx, &combined)?
                            .unwrap_or_else(|| only_id.clone());
                        for other in &combined {
                            if other != &winner {
                                crate::music::dedup::merge_track_into_tx(tx, other, &winner, &now)?;
                            }
                        }
                        target_id = winner;
                    }
                }
            }
        }
        Some(target_id)
    } else {
        let meta_matches = crate::music::dedup::find_matching_track_ids_tx(tx, input, exclude_ids)?;
        if meta_matches.len() > 1 {
            let winner = crate::music::dedup::choose_canonical_winner(tx, &meta_matches)?
                .unwrap_or_else(|| meta_matches[0].clone());
            for other in &meta_matches {
                if other != &winner {
                    crate::music::dedup::merge_track_into_tx(tx, other, &winner, &now)?;
                }
            }
            Some(winner)
        } else {
            meta_matches.into_iter().next()
        }
    };

    // 3. Upsert shared artists and album rows when IDs are supplied.
    let primary_artist_name = input
        .artists
        .first()
        .map(|a| a.name.trim())
        .filter(|n| !n.is_empty())
        .unwrap_or("Unknown Artist");
    let sort_artist = music_sort_key(primary_artist_name);

    for artist in &input.artists {
        if let Some(aid) = clean_opt(artist.id.as_deref()) {
            let name = artist.name.trim();
            if !name.is_empty() {
                tx.execute(
                    "INSERT INTO music_artists (id, name, sort_name, art_url, updated_at)
                     VALUES (?1, ?2, ?3, NULL, ?4)
                     ON CONFLICT(id) DO UPDATE SET
                         name = CASE WHEN music_artists.name = '' THEN excluded.name ELSE music_artists.name END,
                         sort_name = CASE WHEN music_artists.sort_name = '' THEN excluded.sort_name ELSE music_artists.sort_name END",
                    params![aid, name, music_sort_key(name), now],
                )?;
            }
        }
    }

    let album_id = if let Some(ref alb) = input.album {
        if let Some(aid) = clean_opt(alb.id.as_deref()) {
            let alb_title = alb.name.trim();
            let alb_kind = input
                .album_kind
                .unwrap_or(if input.is_compilation {
                    MusicAlbumKind::Compilation
                } else {
                    MusicAlbumKind::Album
                })
                .as_str();
            let is_comp = i64::from(input.is_compilation || alb_kind == "compilation");
            tx.execute(
                "INSERT INTO music_albums (
                     id, title, sort_title, kind, year, art_url, audio_playlist_id,
                     track_count, is_compilation, primary_artist, sort_artist, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7, ?8, ?9, ?10)
                 ON CONFLICT(id) DO UPDATE SET
                     year = COALESCE(music_albums.year, excluded.year),
                     art_url = COALESCE(music_albums.art_url, excluded.art_url),
                     primary_artist = CASE WHEN music_albums.primary_artist = '' THEN excluded.primary_artist ELSE music_albums.primary_artist END,
                     sort_artist = CASE WHEN music_albums.sort_artist = '' THEN excluded.sort_artist ELSE music_albums.sort_artist END",
                params![
                    aid,
                    if alb_title.is_empty() {
                        "Untitled Album"
                    } else {
                        alb_title
                    },
                    music_sort_key(alb_title),
                    alb_kind,
                    input.year.map(i64::from),
                    clean_opt(input.art_url.as_deref()),
                    is_comp,
                    primary_artist_name,
                    sort_artist,
                    now,
                ],
            )?;
            Some(aid)
        } else {
            None
        }
    } else {
        None
    };

    let title = {
        let t = input.title.trim();
        if t.is_empty() {
            "Untitled Track"
        } else {
            t
        }
    };
    let sort_title = music_sort_key(title);

    let track_id = if let Some(id) = existing_id {
        // Backfill missing metadata onto the existing canonical track.
        tx.execute(
            "UPDATE music_tracks SET
                 title = CASE WHEN title = '' OR title = 'Untitled Track' THEN ?2 ELSE title END,
                 sort_title = CASE WHEN sort_title = '' THEN ?3 ELSE sort_title END,
                 sort_artist = CASE
                     WHEN NOT EXISTS (SELECT 1 FROM music_track_artists WHERE track_id = ?1)
                     THEN ?4 ELSE sort_artist
                 END,
                 album_id = COALESCE(album_id, ?5),
                 disc_no = CASE
                     WHEN album_id IS NULL OR album_id = ?5 THEN COALESCE(disc_no, ?6)
                     ELSE disc_no
                 END,
                 track_no = CASE
                     WHEN album_id IS NULL OR album_id = ?5 THEN COALESCE(track_no, ?7)
                     ELSE track_no
                 END,
                 duration_ms = COALESCE(duration_ms, ?8),
                 explicit = CASE WHEN explicit = 1 OR ?9 = 1 THEN 1 ELSE 0 END,
                 year = COALESCE(year, ?10),
                 genre = COALESCE(genre, ?11),
                 composer = COALESCE(composer, ?12),
                 art_url = COALESCE(art_url, ?13),
                 updated_at = ?14
             WHERE id = ?1",
            params![
                id,
                title,
                sort_title,
                sort_artist,
                album_id,
                input.disc_no.map(i64::from),
                input.track_no.map(i64::from),
                input.duration_ms.map(|d| d as i64),
                i64::from(input.explicit),
                input.year.map(i64::from),
                clean_opt(input.genre.as_deref()),
                clean_opt(input.composer.as_deref()),
                clean_opt(input.art_url.as_deref()),
                now,
            ],
        )?;
        id
    } else {
        let id = input
            .preferred_id
            .as_deref()
            .filter(|cid| cid.starts_with("trk_") && is_valid_music_track_ref(cid))
            .map(str::to_string)
            .unwrap_or_else(mint_track_id);
        tx.execute(
            "INSERT INTO music_tracks (
                 id, title, sort_title, sort_artist, album_id, disc_no, track_no,
                 duration_ms, explicit, year, genre, composer, art_url, unavailable_at,
                 created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, NULL, ?14, ?14)",
            params![
                id,
                title,
                sort_title,
                sort_artist,
                album_id,
                input.disc_no.map(i64::from),
                input.track_no.map(i64::from),
                input.duration_ms.map(|d| d as i64),
                i64::from(input.explicit),
                input.year.map(i64::from),
                clean_opt(input.genre.as_deref()),
                clean_opt(input.composer.as_deref()),
                clean_opt(input.art_url.as_deref()),
                now,
            ],
        )?;
        id
    };

    // 3b. Record this song's membership and position on `album_id` so one canonical track can
    //     belong to multiple releases (single, studio album, deluxe, compilation) with each
    //     release keeping its own disc/track numbering.
    if let Some(ref aid) = album_id {
        tx.execute(
            "INSERT INTO music_album_tracks (album_id, track_id, disc_no, track_no)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(album_id, track_id) DO UPDATE SET
                 disc_no = COALESCE(excluded.disc_no, music_album_tracks.disc_no),
                 track_no = COALESCE(excluded.track_no, music_album_tracks.track_no)",
            params![
                aid,
                &track_id,
                input.disc_no.map(i64::from),
                input.track_no.map(i64::from),
            ],
        )?;
    }

    // 4. Populate track artists if none are stored yet.
    if !input.artists.is_empty() {
        let existing_artist_count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM music_track_artists WHERE track_id = ?1",
            params![&track_id],
            |r| r.get(0),
        )?;
        if existing_artist_count == 0 {
            for (pos, artist) in input.artists.iter().enumerate() {
                let name = artist.name.trim();
                if name.is_empty() {
                    continue;
                }
                tx.execute(
                    "INSERT OR IGNORE INTO music_track_artists (track_id, position, artist_id, name, role)
                     VALUES (?1, ?2, ?3, ?4, 'primary')",
                    params![&track_id, pos as i64, clean_opt(artist.id.as_deref()), name],
                )?;
            }
        }
    }

    // 5. Attach any newly learned YouTube video IDs; prefer `atv` as primary.
    let has_new_atv_primary = sources
        .iter()
        .any(|s| s.kind == TrackSourceKind::Atv && s.is_primary);
    if has_new_atv_primary {
        tx.execute(
            "UPDATE music_track_sources SET is_primary = 0 WHERE track_id = ?1 AND kind <> 'atv'",
            params![&track_id],
        )?;
    }
    for s in &sources {
        tx.execute(
            "INSERT INTO music_track_sources (video_id, track_id, kind, duration_ms, is_primary, checked_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(video_id) DO UPDATE SET
                 kind = CASE WHEN excluded.kind = 'atv' THEN 'atv' ELSE music_track_sources.kind END,
                 duration_ms = COALESCE(excluded.duration_ms, music_track_sources.duration_ms),
                 is_primary = CASE WHEN excluded.is_primary = 1 THEN 1 ELSE music_track_sources.is_primary END,
                 checked_at = excluded.checked_at
             WHERE music_track_sources.track_id = excluded.track_id",
            params![
                &s.video_id,
                &track_id,
                s.kind.as_str(),
                s.duration_ms.map(|d| d as i64),
                i64::from(s.is_primary),
                now,
            ],
        )?;
    }

    Ok(track_id)
}

#[derive(Default)]
struct UserTrackOverlay {
    in_library: bool,
    added_at: Option<String>,
    favorite: bool,
    rating: Option<u8>,
    hidden: bool,
    play_count: u64,
    last_played_at: Option<String>,
    title_override: Option<String>,
    artist_override: Option<String>,
    album_override: Option<String>,
    genre_override: Option<String>,
    composer_override: Option<String>,
    year_override: Option<u16>,
    disc_no_override: Option<u16>,
    track_no_override: Option<u16>,
}

/// Batch-fills canonical `trk_` refs, known ATV/OMV source IDs, unavailability flags,
/// library membership, favorites, ratings, hidden state, play counts, and per-user Get Info
/// overrides for every track in `tracks` without N+1 queries.
pub fn annotate(conn: &Connection, user_id: &str, tracks: &mut [MusicTrack]) -> ApiResult<()> {
    if tracks.is_empty() {
        return Ok(());
    }

    // 1. Collect all video_ids referenced by the slice to map `yt:<id>` -> canonical `trk_<id>`.
    let mut video_ids: Vec<String> = Vec::new();
    let mut seen_vids: HashSet<String> = HashSet::new();
    for t in tracks.iter() {
        if let Some(vid) = t.track_ref.strip_prefix("yt:") {
            if is_valid_yt_video_id(vid) && seen_vids.insert(vid.to_string()) {
                video_ids.push(vid.to_string());
            }
        }
        if let Some(vid) = t.video_id.as_deref() {
            if is_valid_yt_video_id(vid) && seen_vids.insert(vid.to_string()) {
                video_ids.push(vid.to_string());
            }
        }
        if let Some(vid) = t.music_video_id.as_deref() {
            if is_valid_yt_video_id(vid) && seen_vids.insert(vid.to_string()) {
                video_ids.push(vid.to_string());
            }
        }
    }

    let mut vid_to_track: HashMap<String, String> = HashMap::new();
    for chunk in video_ids.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT video_id, track_id FROM music_track_sources WHERE video_id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (vid, tid) = row?;
            vid_to_track.insert(vid, tid);
        }
    }

    // Resolve each row's canonical `trk_<id>` if known in DB.
    let mut resolved_ids: Vec<Option<String>> = Vec::with_capacity(tracks.len());
    let mut unique_track_ids: Vec<String> = Vec::new();
    let mut seen_tids: HashSet<String> = HashSet::new();
    for t in tracks.iter() {
        let cid = if t.track_ref.starts_with("trk_") {
            Some(t.track_ref.clone())
        } else {
            t.track_ref
                .strip_prefix("yt:")
                .and_then(|v| vid_to_track.get(v).cloned())
                .or_else(|| {
                    t.video_id
                        .as_deref()
                        .and_then(|v| vid_to_track.get(v).cloned())
                })
                .or_else(|| {
                    t.music_video_id
                        .as_deref()
                        .and_then(|v| vid_to_track.get(v).cloned())
                })
        };
        if let Some(ref id) = cid {
            if seen_tids.insert(id.clone()) {
                unique_track_ids.push(id.clone());
            }
        }
        resolved_ids.push(cid);
    }

    // Fallback read-only match by recording identity for unminted `yt:` rows whose recording is
    // already stored under another YouTube video ID.
    if resolved_ids.iter().any(Option::is_none) {
        for id in
            crate::music::dedup::resolve_tracks_by_recording_ro(conn, tracks, &mut resolved_ids)?
        {
            if seen_tids.insert(id.clone()) {
                unique_track_ids.push(id);
            }
        }
    }

    if unique_track_ids.is_empty() {
        return Ok(());
    }

    // 2. Batch-fetch canonical track existence, unavailable_at, sources, library membership, and user state.
    let mut existing_tracks: HashMap<String, bool> = HashMap::new(); // id -> unavailable
    let mut atv_by_track: HashMap<String, String> = HashMap::new();
    let mut omv_by_track: HashMap<String, String> = HashMap::new();
    let mut overlays: HashMap<String, UserTrackOverlay> = HashMap::new();

    for chunk in unique_track_ids.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");

        // a) Track existence & unavailable_at
        {
            let sql = format!(
                "SELECT id, unavailable_at IS NOT NULL FROM music_tracks WHERE id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
            })?;
            for row in rows {
                let (id, unavail) = row?;
                existing_tracks.insert(id, unavail);
            }
        }

        // b) Known sources (ATV + OMV)
        {
            let sql = format!(
                "SELECT track_id, video_id, kind FROM music_track_sources
                 WHERE track_id IN ({placeholders})
                 ORDER BY is_primary DESC, checked_at DESC"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (tid, vid, kind) = row?;
                match kind.as_str() {
                    "atv" => {
                        atv_by_track.entry(tid).or_insert(vid);
                    }
                    "omv" => {
                        omv_by_track.entry(tid).or_insert(vid);
                    }
                    _ => {}
                }
            }
        }

        // c) Library membership
        {
            let sql = format!(
                "SELECT track_id, added_at FROM music_library_tracks
                 WHERE user_id = ?1 AND track_id IN ({placeholders})"
            );
            let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind.push(rusqlite::types::Value::Text(user_id.to_string()));
            for id in chunk {
                bind.push(rusqlite::types::Value::Text(id.clone()));
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in rows {
                let (tid, added_at) = row?;
                let ov = overlays.entry(tid).or_default();
                ov.in_library = true;
                ov.added_at = Some(added_at);
            }
        }

        // d) Per-user state & Get Info overrides
        {
            let sql = format!(
                "SELECT track_id, favorite, rating, hidden, play_count, last_played_at,
                        title_override, artist_override, album_override, genre_override,
                        composer_override, year_override, disc_no_override, track_no_override
                 FROM music_track_user
                 WHERE user_id = ?1 AND track_id IN ({placeholders})"
            );
            let mut bind: Vec<rusqlite::types::Value> = Vec::with_capacity(chunk.len() + 1);
            bind.push(rusqlite::types::Value::Text(user_id.to_string()));
            for id in chunk {
                bind.push(rusqlite::types::Value::Text(id.clone()));
            }
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(rusqlite::params_from_iter(bind.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)? != 0,
                    r.get::<_, Option<i64>>(2)?
                        .and_then(|v| u8::try_from(v).ok()),
                    r.get::<_, i64>(3)? != 0,
                    r.get::<_, i64>(4)?.max(0) as u64,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, Option<String>>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, Option<i64>>(11)?
                        .and_then(|v| u16::try_from(v).ok()),
                    r.get::<_, Option<i64>>(12)?
                        .and_then(|v| u16::try_from(v).ok()),
                    r.get::<_, Option<i64>>(13)?
                        .and_then(|v| u16::try_from(v).ok()),
                ))
            })?;
            for row in rows {
                let (
                    tid,
                    favorite,
                    rating,
                    hidden,
                    play_count,
                    last_played_at,
                    title_ov,
                    artist_ov,
                    album_ov,
                    genre_ov,
                    composer_ov,
                    year_ov,
                    disc_ov,
                    track_ov,
                ) = row?;
                let ov = overlays.entry(tid).or_default();
                ov.favorite = favorite;
                ov.rating = rating;
                ov.hidden = hidden;
                ov.play_count = play_count;
                ov.last_played_at = last_played_at;
                ov.title_override = title_ov;
                ov.artist_override = artist_ov;
                ov.album_override = album_ov;
                ov.genre_override = genre_ov;
                ov.composer_override = composer_ov;
                ov.year_override = year_ov;
                ov.disc_no_override = disc_ov;
                ov.track_no_override = track_ov;
            }
        }
    }

    // 3. Apply batch results in place.
    for (track, cid_opt) in tracks.iter_mut().zip(resolved_ids) {
        let Some(cid) = cid_opt else { continue };
        let Some(&unavailable) = existing_tracks.get(&cid) else {
            continue;
        };
        track.track_ref = cid.clone();
        if let Some(atv) = atv_by_track.get(&cid) {
            track.video_id = Some(atv.clone());
            track.is_video = false;
        }
        if let Some(omv) = omv_by_track.get(&cid) {
            if track.music_video_id.is_none() {
                track.music_video_id = Some(omv.clone());
            }
        }
        track.state.unavailable = track.state.unavailable || unavailable;
        if let Some(ov) = overlays.get(&cid) {
            track.state.in_library = ov.in_library;
            track.state.favorite = ov.favorite;
            track.state.rating = ov.rating;
            track.state.hidden = ov.hidden;
            if ov.added_at.is_some() {
                track.added_at = ov.added_at.clone();
            }
            if ov.play_count > 0 {
                track.play_count = ov.play_count;
            }
            if ov.last_played_at.is_some() {
                track.last_played_at = ov.last_played_at.clone();
            }
            if let Some(ref t) = ov.title_override {
                if !t.trim().is_empty() {
                    track.title = t.clone();
                }
            }
            if let Some(ref a) = ov.artist_override {
                if !a.trim().is_empty() {
                    let first_id = track.artists.first().and_then(|x| x.id.clone());
                    track.artists = vec![MusicArtistRef {
                        id: first_id,
                        name: a.clone(),
                    }];
                }
            }
            if let Some(ref alb) = ov.album_override {
                if !alb.trim().is_empty() {
                    let aid = track.album.as_ref().and_then(|x| x.id.clone());
                    track.album = Some(MusicAlbumRef {
                        id: aid,
                        name: alb.clone(),
                    });
                }
            }
            if ov.genre_override.is_some() {
                track.genre = ov.genre_override.clone();
            }
            if ov.composer_override.is_some() {
                track.composer = ov.composer_override.clone();
            }
            if ov.year_override.is_some() {
                track.year = ov.year_override;
            }
            if ov.disc_no_override.is_some() {
                track.disc_no = ov.disc_no_override;
            }
            if ov.track_no_override.is_some() {
                track.track_no = ov.track_no_override;
            }
        }
    }

    Ok(())
}

/// Atomically increments a user's `music_library_revision` and returns the new revision.
pub fn bump_library_revision(conn: &Connection, user_id: &str) -> ApiResult<i64> {
    let now = now_iso();
    let rev: i64 = conn.query_row(
        "INSERT INTO music_library_revision (user_id, revision, updated_at)
         VALUES (?1, 1, ?2)
         ON CONFLICT(user_id) DO UPDATE SET
             revision = music_library_revision.revision + 1,
             updated_at = excluded.updated_at
         RETURNING revision",
        params![user_id, now],
        |r| r.get(0),
    )?;
    Ok(rev)
}

/// Thin wrapper around [`Db`] exposing Music store helpers for async handlers (`spawn_blocking`).
#[derive(Clone)]
pub struct MusicStore {
    db: Db,
}

impl MusicStore {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// Marks a song that YouTube no longer plays. Returns `user_id`'s new library revision.
    pub fn mark_unavailable(&self, user_id: &str, track_id: &str) -> ApiResult<i64> {
        let conn = self.db.conn()?;
        conn.execute(
            "UPDATE music_tracks SET unavailable_at = ?2 WHERE id = ?1",
            params![track_id, now_iso()],
        )?;
        bump_library_revision(&conn, user_id)
    }

    /// Gives songs marked a day ago another chance: videos come back, and a wrong answer must not
    /// grey a song out for good. Returns how many.
    pub fn forget_old_unavailable(&self) -> ApiResult<usize> {
        let before = (chrono::Utc::now() - chrono::Duration::hours(24))
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true);
        Ok(self.db.conn()?.execute(
            "UPDATE music_tracks SET unavailable_at = NULL WHERE unavailable_at < ?1",
            params![before],
        )?)
    }

    /// Repairs any existing duplicate `music_tracks` rows atomically and idempotently.
    pub fn repair_duplicates(&self) -> ApiResult<crate::music::dedup::DuplicateRepairReport> {
        crate::music::dedup::repair_duplicate_tracks(&self.db)
    }

    /// Runs [`resolve_or_mint_track`] inside an `IMMEDIATE` transaction so concurrent writers
    /// serialize cleanly on SQLite without mint races.
    pub fn resolve_or_mint(&self, input: &TrackMintInput) -> ApiResult<String> {
        let mut conn = self.db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Music mint transaction failed: {e}")))?;
        let id = resolve_or_mint_track(&tx, input)?;
        tx.commit()?;
        Ok(id)
    }

    /// Batch-annotates `tracks` with canonical `trk_` refs and per-user state.
    pub fn annotate(&self, user_id: &str, tracks: &mut [MusicTrack]) -> ApiResult<()> {
        let conn = self.db.conn()?;
        annotate(&conn, user_id, tracks)
    }

    /// Increments and returns `user_id`'s library revision.
    pub fn bump_library_revision(&self, user_id: &str) -> ApiResult<i64> {
        let conn = self.db.conn()?;
        bump_library_revision(&conn, user_id)
    }

    /// Reads `user_id`'s current library revision (`0` if never modified).
    pub fn get_library_revision(&self, user_id: &str) -> ApiResult<i64> {
        let conn = self.db.conn()?;
        let rev = conn
            .query_row(
                "SELECT revision FROM music_library_revision WHERE user_id = ?1",
                params![user_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or(0);
        Ok(rev)
    }

    /// Looks up a canonical `trk_<id>` for `track_ref` (`trk_...` or `yt:<videoId>`) without minting.
    pub fn resolve_existing_track_id(&self, track_ref: &str) -> ApiResult<Option<String>> {
        let conn = self.db.conn()?;
        if let Some(vid) = track_ref.strip_prefix("yt:") {
            if !is_valid_yt_video_id(vid) {
                return Ok(None);
            }
            return Ok(conn
                .query_row(
                    "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
                    params![vid],
                    |r| r.get::<_, String>(0),
                )
                .optional()?);
        }
        if track_ref.starts_with("trk_") && is_valid_music_track_ref(track_ref) {
            return Ok(conn
                .query_row(
                    "SELECT id FROM music_tracks WHERE id = ?1",
                    params![track_ref],
                    |r| r.get::<_, String>(0),
                )
                .optional()?);
        }
        Ok(None)
    }

    /// Loads a single persisted track and annotates it for `user_id`.
    pub fn load_track(&self, user_id: &str, track_id: &str) -> ApiResult<Option<MusicTrack>> {
        let conn = self.db.conn()?;
        let row = conn
            .query_row(
                "SELECT t.id, t.title, t.album_id, a.title, t.disc_no, t.track_no, t.duration_ms,
                        t.explicit, t.year, t.genre, t.composer, t.art_url, t.unavailable_at IS NOT NULL
                 FROM music_tracks t
                 LEFT JOIN music_albums a ON a.id = t.album_id
                 WHERE t.id = ?1",
                params![track_id],
                |r| {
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
                    Ok(MusicTrack {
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
                        art: art_url.map(|url| MusicArt {
                            url,
                            thumb_url: None,
                            tint: None,
                        }),
                        is_video: false,
                        plays_text: None,
                        added_at: None,
                        last_played_at: None,
                        play_count: 0,
                        state: MusicTrackState {
                            unavailable: unavailable != 0,
                            ..Default::default()
                        },
                    })
                },
            )
            .optional()?;
        let Some(mut track) = row else {
            return Ok(None);
        };
        let mut stmt = conn.prepare(
            "SELECT artist_id, name FROM music_track_artists WHERE track_id = ?1 ORDER BY position ASC",
        )?;
        let artists = stmt
            .query_map(params![track_id], |r| {
                Ok(MusicArtistRef {
                    id: r.get(0)?,
                    name: r.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        track.artists = artists;
        annotate(&conn, user_id, std::slice::from_mut(&mut track))?;
        Ok(Some(track))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{LATEST_SCHEMA_VERSION, MIN_READER_SCHEMA_VERSION};
    use std::sync::{Arc, Barrier};
    use tempfile::tempdir;

    fn open_test_db() -> (tempfile::TempDir, Db) {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("mchub.sqlite");
        let db = Db::open(&path).expect("open db");
        (dir, db)
    }

    fn insert_test_user(db: &Db, id: &str, username: &str) {
        let conn = db.conn().expect("conn");
        let now = now_iso();
        conn.execute(
            "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES (?1, ?2, ?2, 0, NULL, ?3, ?3)",
            params![id, username, now],
        )
        .expect("insert user");
    }

    #[test]
    fn music_tables_are_added_to_databases_with_and_without_the_tube_signals() {
        for (from, keeps_signals) in [(16, false), (17, true)] {
            let dir = tempdir().expect("tempdir");
            let path = dir.path().join("mchub.sqlite");
            {
                let db = Db::open(&path).expect("initial open");
                assert_eq!(LATEST_SCHEMA_VERSION, 18);
                assert_eq!(MIN_READER_SCHEMA_VERSION, 10);
                insert_test_user(&db, "u_old", "old");
                let conn = db.conn().unwrap();
                let mut gone: Vec<String> = conn
                    .prepare(
                        "SELECT name FROM sqlite_master WHERE type='table' AND name LIKE 'music_%'",
                    )
                    .unwrap()
                    .query_map([], |r| r.get(0))
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                assert!(gone.len() >= 18);
                if keeps_signals {
                    conn.execute(
                        "INSERT INTO tube_signals (user_id, video_id, updated_at)
                         VALUES ('u_old', 'KeptSignal1', 1)",
                        [],
                    )
                    .unwrap();
                } else {
                    gone.push("tube_signals".to_string());
                }
                conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
                for tbl in &gone {
                    conn.execute(&format!("DROP TABLE IF EXISTS {tbl}"), [])
                        .unwrap();
                }
                conn.execute_batch(&format!(
                    "PRAGMA user_version = {from};
                     UPDATE schema_meta SET schema_version = {from}, min_reader_version = 10
                     WHERE id = 1;
                     PRAGMA foreign_keys = ON;"
                ))
                .unwrap();
            }
            let db = Db::open(&path).expect("re-open upgraded db");
            assert_eq!(db.schema_version().unwrap(), 18);
            assert_eq!(db.schema_min_reader_version().unwrap(), 10);
            let conn = db.conn().unwrap();
            let count = |sql: &str| -> i64 { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
            assert!(
                count(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name LIKE 'music_%'"
                ) >= 18
            );
            assert_eq!(
                count("SELECT COUNT(*) FROM tube_signals"),
                i64::from(keeps_signals)
            );
            drop(conn);
            db.delete_user_mchub_data("u_old")
                .expect("an upgraded database can delete an account");
        }
    }

    #[test]
    fn concurrent_mint_race_produces_single_canonical_track_id() {
        let (_dir, db) = open_test_db();
        let store = Arc::new(MusicStore::new(db));
        let threads = 8usize;
        let barrier = Arc::new(Barrier::new(threads));

        let mut handles = Vec::new();
        for _ in 0..threads {
            let s = Arc::clone(&store);
            let b = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                b.wait();
                let input = TrackMintInput {
                    track_ref: Some("yt:RaceTrack01".to_string()),
                    title: "Midnight Signal".to_string(),
                    artists: vec![MusicArtistRef {
                        id: Some("art_race_1".to_string()),
                        name: "The Midnight Signal".to_string(),
                    }],
                    duration_ms: Some(210_000),
                    sources: vec![TrackSourceInput {
                        video_id: "RaceTrack01".to_string(),
                        kind: TrackSourceKind::Atv,
                        duration_ms: Some(210_000),
                        is_primary: true,
                    }],
                    ..Default::default()
                };
                s.resolve_or_mint(&input).expect("resolve_or_mint")
            }));
        }

        let ids: HashSet<String> = handles
            .into_iter()
            .map(|h| h.join().expect("thread join"))
            .collect();
        assert_eq!(
            ids.len(),
            1,
            "concurrent writers must converge on one canonical trk_ id"
        );
        let canonical = ids.into_iter().next().unwrap();
        assert!(canonical.starts_with("trk_"));

        // Attaching an OMV counterpart later resolves to the same canonical track.
        let merged = store
            .resolve_or_mint(&TrackMintInput {
                track_ref: Some(canonical.clone()),
                title: "Midnight Signal".to_string(),
                sources: vec![TrackSourceInput {
                    video_id: "RaceOmvId01".to_string(),
                    kind: TrackSourceKind::Omv,
                    duration_ms: Some(265_000),
                    is_primary: false,
                }],
                ..Default::default()
            })
            .expect("attach omv");
        assert_eq!(merged, canonical);
        assert_eq!(
            store.resolve_existing_track_id("yt:RaceOmvId01").unwrap(),
            Some(canonical)
        );
    }

    #[test]
    fn batch_annotate_fills_canonical_refs_user_state_and_overrides() {
        let (_dir, db) = open_test_db();
        insert_test_user(&db, "u1", "alice");
        let store = MusicStore::new(db.clone());
        let tid = store
            .resolve_or_mint(&TrackMintInput {
                title: "Original Title".to_string(),
                artists: vec![MusicArtistRef {
                    id: Some("art_1".to_string()),
                    name: "Élan Noir".to_string(),
                }],
                sources: vec![
                    TrackSourceInput {
                        video_id: "AtvVideo001".to_string(),
                        kind: TrackSourceKind::Atv,
                        duration_ms: Some(180_000),
                        is_primary: true,
                    },
                    TrackSourceInput {
                        video_id: "OmvVideo001".to_string(),
                        kind: TrackSourceKind::Omv,
                        duration_ms: Some(240_000),
                        is_primary: false,
                    },
                ],
                ..Default::default()
            })
            .unwrap();

        {
            let conn = db.conn().unwrap();
            let now = now_iso();
            conn.execute(
                "INSERT INTO music_library_tracks (user_id, track_id, added_at) VALUES ('u1', ?1, ?2)",
                params![&tid, &now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_track_user (user_id, track_id, favorite, rating, hidden, play_count, title_override)
                 VALUES ('u1', ?1, 1, 5, 0, 12, 'Custom Edit')",
                params![&tid],
            )
            .unwrap();
        }

        let mut list = vec![
            MusicTrack {
                track_ref: "yt:OmvVideo001".to_string(),
                video_id: Some("OmvVideo001".to_string()),
                title: "Original Title".to_string(),
                ..Default::default()
            },
            MusicTrack {
                track_ref: "yt:UnknownVid1".to_string(),
                video_id: Some("UnknownVid1".to_string()),
                title: "Untracked Song".to_string(),
                ..Default::default()
            },
        ];
        store.annotate("u1", &mut list).unwrap();

        assert_eq!(list[0].track_ref, tid);
        assert_eq!(list[0].video_id.as_deref(), Some("AtvVideo001"));
        assert_eq!(list[0].music_video_id.as_deref(), Some("OmvVideo001"));
        assert_eq!(list[0].title, "Custom Edit");
        assert!(list[0].state.in_library);
        assert!(list[0].state.favorite);
        assert_eq!(list[0].state.rating, Some(5));
        assert_eq!(list[0].play_count, 12);

        // Unknown row stays untouched as `yt:`.
        assert_eq!(list[1].track_ref, "yt:UnknownVid1");
        assert!(!list[1].state.in_library);

        // Library revision increments monotonically.
        assert_eq!(store.get_library_revision("u1").unwrap(), 0);
        assert_eq!(store.bump_library_revision("u1").unwrap(), 1);
        assert_eq!(store.bump_library_revision("u1").unwrap(), 2);
    }

    #[test]
    fn deleting_user_succeeds_with_collaborative_playlist_contributions_and_nested_folders() {
        let (_dir, db) = open_test_db();
        insert_test_user(&db, "u_owner", "owner");
        insert_test_user(&db, "u_collab", "collab");
        let store = MusicStore::new(db.clone());
        let tid = store
            .resolve_or_mint(&TrackMintInput {
                title: "Shared Anthem".to_string(),
                sources: vec![TrackSourceInput {
                    video_id: "CollabVid01".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(195_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();

        {
            let conn = db.conn().unwrap();
            let now = now_iso();
            // Nested folders for u_collab
            conn.execute(
                "INSERT INTO music_playlist_folders (id, user_id, parent_id, title, sort_key, created_at, updated_at)
                 VALUES ('fld_root', 'u_collab', NULL, 'Root', 0, ?1, ?1)",
                params![&now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_playlist_folders (id, user_id, parent_id, title, sort_key, created_at, updated_at)
                 VALUES ('fld_child', 'u_collab', 'fld_root', 'Child', 1, ?1, ?1)",
                params![&now],
            )
            .unwrap();
            // Collaborative playlist owned by u_owner, with an item added by u_collab
            conn.execute(
                "INSERT INTO music_playlists (id, user_id, kind, title, collaborative, invite_code, revision, created_at, updated_at)
                 VALUES ('pl_collab', 'u_owner', 'user', 'Road Trip', 1, 'ROADTRIP', 1, ?1, ?1)",
                params![&now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_playlist_members (playlist_id, user_id, role, joined_at)
                 VALUES ('pl_collab', 'u_collab', 'editor', ?1)",
                params![&now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
                 VALUES ('pli_1', 'pl_collab', ?1, 1024, 'u_collab', ?2)",
                params![&tid, &now],
            )
            .unwrap();
            // Per-user library/plays/prefs/queue/pins/stations for u_collab
            conn.execute(
                "INSERT INTO music_library_tracks (user_id, track_id, added_at) VALUES ('u_collab', ?1, ?2)",
                params![&tid, &now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_plays (user_id, track_id, played_at, ms_played, completed)
                 VALUES ('u_collab', ?1, ?2, 180000, 1)",
                params![&tid, &now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_pins (user_id, kind, target_id, sort_key) VALUES ('u_collab', 'track', ?1, 0)",
                params![&tid],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_prefs (user_id, prefs_json, revision, updated_at) VALUES ('u_collab', '{}', 1, ?1)",
                params![&now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_queue_state (user_id, queue_json, revision, updated_by_device_id, updated_at)
                 VALUES ('u_collab', '{}', 1, 'dev1', ?1)",
                params![&now],
            )
            .unwrap();
        }

        // Deleting u_collab must succeed with foreign_keys = ON and preserve u_owner's playlist item with added_by = NULL.
        db.delete_user_mchub_data("u_collab")
            .expect("delete collaborator user");

        let conn = db.conn().unwrap();
        let added_by: Option<String> = conn
            .query_row(
                "SELECT added_by FROM music_playlist_items WHERE id = 'pli_1'",
                [],
                |r| r.get(0),
            )
            .expect("playlist item must remain");
        assert_eq!(added_by, None, "added_by must become NULL on user deletion");

        let member_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM music_playlist_members WHERE user_id = 'u_collab'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(member_count, 0);

        let plays_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM music_plays WHERE user_id = 'u_collab'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(plays_count, 0);
    }

    #[test]
    fn same_recording_converges_across_video_ids_while_distinct_versions_stay_separate() {
        let (_dir, db) = open_test_db();
        insert_test_user(&db, "u1", "alice");
        let store = MusicStore::new(db.clone());

        let base_artist = vec![MusicArtistRef {
            id: Some("UCartist00000000000001".to_string()),
            name: "The Midnight Signal".to_string(),
        }];

        // 1. First seen as a Single (vid A).
        let id_single = store
            .resolve_or_mint(&TrackMintInput {
                track_ref: Some("yt:SingleVid01".to_string()),
                title: "Beacon Over West Pier".to_string(),
                artists: base_artist.clone(),
                album: Some(MusicAlbumRef {
                    id: Some("MPREb_single01".to_string()),
                    name: "Beacon Over West Pier - Single".to_string(),
                }),
                album_kind: Some(MusicAlbumKind::Single),
                track_no: Some(1),
                duration_ms: Some(210_000),
                explicit: false,
                sources: vec![TrackSourceInput {
                    video_id: "SingleVid01".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(210_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();

        // Mark favorite and play count on the first id.
        {
            let conn = db.conn().unwrap();
            let now = now_iso();
            conn.execute(
                "INSERT INTO music_library_tracks (user_id, track_id, added_at) VALUES ('u1', ?1, ?2)",
                params![&id_single, &now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_track_user (user_id, track_id, favorite, play_count) VALUES ('u1', ?1, 1, 7)",
                params![&id_single],
            )
            .unwrap();
        }

        // 2. Reached again via studio album with a DIFFERENT YouTube video_id and +2s duration.
        let id_album = store
            .resolve_or_mint(&TrackMintInput {
                track_ref: Some("yt:AlbumVid001".to_string()),
                title: "Beacon Over West Pier".to_string(),
                artists: base_artist.clone(),
                album: Some(MusicAlbumRef {
                    id: Some("MPREb_studio01".to_string()),
                    name: "Frequency Atlas".to_string(),
                }),
                album_kind: Some(MusicAlbumKind::Album),
                track_no: Some(4),
                duration_ms: Some(212_000),
                explicit: false,
                sources: vec![TrackSourceInput {
                    video_id: "AlbumVid001".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(212_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            id_album, id_single,
            "same recording on album must converge onto the existing canonical track id"
        );

        // 3. Reached via Official Music Video title variant with a third video_id.
        let id_omv = store
            .resolve_or_mint(&TrackMintInput {
                track_ref: Some("yt:OmvVid00001".to_string()),
                title: "The Midnight Signal - Beacon Over West Pier (Official Music Video)"
                    .to_string(),
                artists: vec![MusicArtistRef {
                    id: None,
                    name: "The Midnight Signal - Topic".to_string(),
                }],
                duration_ms: Some(213_000),
                explicit: false,
                sources: vec![TrackSourceInput {
                    video_id: "OmvVid00001".to_string(),
                    kind: TrackSourceKind::Omv,
                    duration_ms: Some(213_000),
                    is_primary: false,
                }],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(
            id_omv, id_single,
            "official video variant of same recording must converge"
        );

        // 4. Unseen fourth video_id in search/radio annotates to the canonical track with favorite & plays.
        let mut radio = vec![MusicTrack {
            track_ref: "yt:RadioVid001".to_string(),
            video_id: Some("RadioVid001".to_string()),
            title: "Beacon Over West Pier".to_string(),
            artists: base_artist.clone(),
            duration_ms: Some(211_000),
            explicit: false,
            ..Default::default()
        }];
        store.annotate("u1", &mut radio).unwrap();
        assert_eq!(radio[0].track_ref, id_single);
        assert!(radio[0].state.favorite);
        assert_eq!(radio[0].play_count, 7);

        // 5. Distinct recordings MUST stay separate: live, remix, acoustic, explicit, clean, cover, missing duration.
        let distinct_cases = [
            (
                "LiveVid0001",
                "Beacon Over West Pier (Live)",
                base_artist.clone(),
                Some(210_000),
                false,
            ),
            (
                "RemixVid001",
                "Beacon Over West Pier (Club Remix)",
                base_artist.clone(),
                Some(210_000),
                false,
            ),
            (
                "AcoustVid01",
                "Beacon Over West Pier (Acoustic)",
                base_artist.clone(),
                Some(210_000),
                false,
            ),
            (
                "ExplVid0001",
                "Beacon Over West Pier",
                base_artist.clone(),
                Some(210_000),
                true,
            ),
            (
                "CleanVid001",
                "Beacon Over West Pier (Clean)",
                base_artist.clone(),
                Some(210_000),
                false,
            ),
            (
                "CoverVid001",
                "Beacon Over West Pier",
                vec![MusicArtistRef {
                    id: Some("UCartist00000000000002".to_string()),
                    name: "Other Cover Band".to_string(),
                }],
                Some(210_000),
                false,
            ),
            (
                "NoDurVid001",
                "Beacon Over West Pier",
                base_artist.clone(),
                None,
                false,
            ),
        ];
        let mut all_ids = HashSet::from([id_single.clone()]);
        for (vid, title, artists, dur, explicit) in distinct_cases {
            let tid = store
                .resolve_or_mint(&TrackMintInput {
                    track_ref: Some(format!("yt:{vid}")),
                    title: title.to_string(),
                    artists,
                    duration_ms: dur,
                    explicit,
                    sources: vec![TrackSourceInput {
                        video_id: vid.to_string(),
                        kind: TrackSourceKind::Atv,
                        duration_ms: dur,
                        is_primary: true,
                    }],
                    ..Default::default()
                })
                .unwrap();
            assert!(
                all_ids.insert(tid.clone()),
                "distinct recording '{title}' (vid={vid}, explicit={explicit}, dur={dur:?}) must not collide with an existing track"
            );
        }
    }
}
