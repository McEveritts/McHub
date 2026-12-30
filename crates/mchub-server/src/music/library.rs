//! Per-user Music Library routes (songs, albums, artists, genres, composers, compilations,
//! recently added, search, favorites, ratings, hidden, Get Info overrides, replacement with
//! duplicate merge, and export).

use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use crate::music::catalog;
use crate::music::playlists::{
    get_playlist_page_for_user, list_folders_for_user, list_pins_for_user, list_playlists_for_user,
    MAX_PLAYLIST_PAGE_LIMIT,
};
use crate::music::prefs::{load_prefs_envelope, user_add_favorites_to_library};
use crate::music::store::{self, TrackMintInput};
use crate::music::MusicAuthUser;
use crate::state::AppState;
use crate::tube;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::{SecondsFormat, Utc};
use mchub_models::{
    cmp_album_track_order, cmp_music_sort_keys, is_valid_music_entity_id, is_valid_music_track_ref,
    is_valid_yt_video_id, music_sort_bucket, music_sort_key, MusicAlbumKind, MusicAlbumPage,
    MusicAlbumRef, MusicAlbumSummary, MusicArt, MusicArtistPage, MusicArtistRef,
    MusicArtistSummary, MusicComposerSummary, MusicEntityFavoriteRequest, MusicGenreSummary,
    MusicItem, MusicLibraryExportPayload, MusicLibraryPage, MusicLibrarySearchResponse, MusicShelf,
    MusicShelfPage, MusicShelfStyle, MusicSort, MusicTrack, MusicTrackFavoriteRequest,
    MusicTrackHiddenRequest, MusicTrackRatingRequest, MusicTrackReplaceRequest, MusicTrackState,
    SortDir, WsServerEvent, MUSIC_QUEUE_MAX_ITEMS,
};
use mchub_youtube::Lane;
use rand::rngs::SysRng;
use rand::TryRng as _;
use rusqlite::types::Value as SqlValue;
use rusqlite::{
    params, params_from_iter, Connection, OptionalExtension, Transaction, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub const DEFAULT_PAGE_LIMIT: usize = 100;
pub const MAX_PAGE_LIMIT: usize = 500;
const MAX_CURSOR_BYTES: usize = 1_024;
const MAX_QUERY_CHARS: usize = 200;
const MAX_INFO_TEXT_CHARS: usize = 300;
const MAX_GENRE_CHARS: usize = 120;
const MIN_YEAR: u16 = 1_000;
const MAX_YEAR: u16 = 2_999;
const MAX_DISC_NO: u16 = 999;
const MAX_TRACK_NO: u16 = 9_999;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct MusicLibraryQuery {
    pub sort: Option<String>,
    pub dir: Option<String>,
    pub q: Option<String>,
    pub favorite: Option<String>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub bucket: Option<String>,
    pub cursor: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct MusicLibrarySongsQueueQuery {
    pub sort: Option<String>,
    pub dir: Option<String>,
    pub q: Option<String>,
    pub favorite: Option<String>,
    pub genre: Option<String>,
    pub composer: Option<String>,
    pub bucket: Option<String>,
    pub shuffle: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct LibrarySearchQuery {
    q: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RecentQuery {
    limit: Option<u32>,
}

fn deserialize_double_option<'de, T, D>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    T: Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Deserialize::deserialize(deserializer).map(Some)
}

/// Patch body for `PATCH /tracks/{ref}/info`.
/// Compatible with `MusicTrackInfoPatchRequest` while also accepting explicit JSON `null`
/// (or empty string on text fields) to clear an existing override.
#[derive(Debug, Default, Deserialize)]
struct PatchTrackInfoBody {
    #[serde(default, deserialize_with = "deserialize_double_option")]
    title: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    artist: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    album: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    genre: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    composer: Option<Option<String>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    year: Option<Option<u16>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    disc_no: Option<Option<u16>>,
    #[serde(default, deserialize_with = "deserialize_double_option")]
    track_no: Option<Option<u16>>,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route("/library/songs", get(songs_handler))
        .route("/library/songs/queue", get(songs_queue_handler))
        .route("/library/albums", get(albums_handler))
        .route("/library/artists", get(artists_handler))
        .route("/library/genres", get(genres_handler))
        .route("/library/composers", get(composers_handler))
        .route("/library/compilations", get(compilations_handler))
        .route("/library/recent", get(recent_handler))
        .route("/library/search", get(search_handler))
        .route("/library/export", get(export_handler))
        .route(
            "/library/albums/{id}",
            get(album_detail_handler)
                .put(add_album_handler)
                .delete(remove_album_handler),
        )
        .route(
            "/library/artists/{id}",
            get(artist_detail_handler)
                .put(add_artist_handler)
                .delete(remove_artist_handler),
        )
        .route(
            "/library/tracks/{track_ref}",
            put(add_track_handler).delete(remove_track_handler),
        )
        .route("/tracks/{track_ref}/favorite", put(track_favorite_handler))
        .route("/tracks/{track_ref}/rating", put(track_rating_handler))
        .route("/tracks/{track_ref}/hidden", put(track_hidden_handler))
        .route("/tracks/{track_ref}/info", patch(track_info_patch_handler))
        .route("/tracks/{track_ref}/replace", post(track_replace_handler))
        .route("/albums/{id}/favorite", put(album_favorite_handler))
        .route("/artists/{id}/favorite", put(artist_favorite_handler))
}

// =============================================================================================
// Shared utility & batch-hydration helpers (used across library, playlists, smart, importer)
// =============================================================================================

pub(crate) fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn clean_text(raw: &str, max_chars: usize) -> String {
    raw.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect::<String>()
        .trim()
        .chars()
        .take(max_chars)
        .collect()
}

pub(crate) async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> ApiResult<T> + Send + 'static,
) -> ApiResult<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| ApiError::Internal(format!("Blocking task failed: {e}")))?
}

fn rewrite_google_image_size(url: &str, suffix: &str) -> String {
    let is_google_img = url.contains("lh3.googleusercontent.com/")
        || url.contains("yt3.googleusercontent.com/")
        || url.contains("yt3.ggpht.com/");
    if !is_google_img {
        return url.to_string();
    }
    if let Some(eq_idx) = url.rfind('=') {
        let tail = &url[eq_idx + 1..];
        if !tail.contains('/') && !tail.contains('?') {
            return format!("{}{suffix}", &url[..eq_idx]);
        }
    }
    format!("{url}{suffix}")
}

/// Converts a stored `art_url` into a safe, same-origin [`MusicArt`] (passing through demo art,
/// playlist covers, and already-signed `/api/hub/tube/img/` URLs, or rewriting + signing
/// allowlisted upstream image URLs). Rejects non-allowlisted URLs.
pub(crate) fn build_music_art(crypto: &Crypto, raw: Option<&str>) -> Option<MusicArt> {
    let url = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if (url.starts_with("/api/hub/music/demo-art/") || url.starts_with("/api/hub/music/playlists/"))
        && !url.contains("..")
        && !url.contains('\\')
    {
        return Some(MusicArt {
            url: url.to_string(),
            thumb_url: Some(url.to_string()),
            tint: None,
        });
    }
    if tube::is_safe_local_img_url(url) {
        return Some(MusicArt {
            url: url.to_string(),
            thumb_url: Some(url.to_string()),
            tint: None,
        });
    }
    let normalized = tube::allowed_remote_img_url(url)?;
    let full_src = rewrite_google_image_size(&normalized, "=w544-h544-l90-rj");
    let thumb_src = rewrite_google_image_size(&normalized, "=w120-h120-l90-rj");
    let signed_full = tube::signed_remote_img_url(crypto, &full_src)?;
    let signed_thumb = tube::signed_remote_img_url(crypto, &thumb_src);
    Some(MusicArt {
        url: signed_full,
        thumb_url: signed_thumb,
        tint: None,
    })
}

/// Batch-hydrates [`MusicTrack`] rows for `track_ids` (preserving input order and duplicates)
/// without N+1 queries, then calls [`store::annotate`] for `user_id`.
pub(crate) fn hydrate_tracks_by_ids(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    track_ids: &[String],
) -> ApiResult<Vec<MusicTrack>> {
    if track_ids.is_empty() {
        return Ok(Vec::new());
    }

    let mut unique_ids: Vec<&str> = Vec::with_capacity(track_ids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(track_ids.len());
    for id in track_ids {
        if seen.insert(id.as_str()) {
            unique_ids.push(id.as_str());
        }
    }

    let mut base_by_id: HashMap<String, MusicTrack> = HashMap::with_capacity(unique_ids.len());
    let mut artists_by_id: HashMap<String, Vec<MusicArtistRef>> =
        HashMap::with_capacity(unique_ids.len());

    for chunk in unique_ids.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        {
            let sql = format!(
                "SELECT t.id, t.title, t.album_id, a.title, t.disc_no, t.track_no, t.duration_ms,
                        t.explicit, t.year, t.genre, t.composer, COALESCE(t.art_url, a.art_url),
                        t.unavailable_at IS NOT NULL
                 FROM music_tracks t
                 LEFT JOIN music_albums a ON a.id = t.album_id
                 WHERE t.id IN ({placeholders})"
            );
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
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
                    id.clone(),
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
                        art: build_music_art(crypto, art_url.as_deref()),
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
                ))
            })?;
            for row in rows {
                let (id, track) = row?;
                base_by_id.insert(id, track);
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
            let rows = stmt.query_map(params_from_iter(chunk.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    MusicArtistRef {
                        id: r.get(1)?,
                        name: r.get(2)?,
                    },
                ))
            })?;
            for row in rows {
                let (tid, art_ref) = row?;
                artists_by_id.entry(tid).or_default().push(art_ref);
            }
        }
    }

    let mut out: Vec<MusicTrack> = Vec::with_capacity(track_ids.len());
    for id in track_ids {
        if let Some(mut trk) = base_by_id.get(id).cloned() {
            if let Some(arts) = artists_by_id.get(id) {
                trk.artists = arts.clone();
            }
            out.push(trk);
        }
    }
    store::annotate(conn, user_id, &mut out)?;
    Ok(out)
}

/// Batch-loads [`MusicAlbumSummary`] records for `album_ids` (preserving input order) with
/// per-user `in_library`, `favorite`, `library_track_count`, `track_count`, and `explicit`.
pub(crate) fn load_album_summaries_by_ids(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    album_ids: &[String],
) -> ApiResult<Vec<MusicAlbumSummary>> {
    if album_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut unique: Vec<&str> = Vec::with_capacity(album_ids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(album_ids.len());
    for id in album_ids {
        if seen.insert(id.as_str()) {
            unique.push(id.as_str());
        }
    }

    let mut map: HashMap<String, MusicAlbumSummary> = HashMap::with_capacity(unique.len());
    for chunk in unique.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut bind: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 1);
        bind.push(SqlValue::Text(user_id.to_string()));
        for id in chunk {
            bind.push(SqlValue::Text((*id).to_string()));
        }
        let sql = format!(
            "SELECT a.id, a.title, a.kind, a.year, a.art_url, a.track_count, a.is_compilation,
                    a.primary_artist,
                    EXISTS(SELECT 1 FROM music_library_albums la WHERE la.user_id = ?1 AND la.album_id = a.id) AS in_lib,
                    COALESCE((SELECT eu.favorite FROM music_entity_user eu WHERE eu.user_id = ?1 AND eu.kind = 'album' AND eu.id = a.id), 0) AS fav,
                    (SELECT COUNT(*) FROM music_library_tracks lt JOIN music_tracks t ON t.id = lt.track_id
                     WHERE lt.user_id = ?1
                       AND (t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id))) AS lib_cnt,
                    (SELECT COUNT(*) FROM music_tracks t
                     WHERE t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id)) AS known_cnt,
                    EXISTS(SELECT 1 FROM music_tracks t
                     WHERE (t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id))
                       AND t.explicit = 1) AS has_explicit,
                    (SELECT mta.artist_id FROM music_tracks t
                     LEFT JOIN music_album_tracks mat ON mat.album_id = a.id AND mat.track_id = t.id
                     JOIN music_track_artists mta ON mta.track_id = t.id
                     WHERE (mat.album_id IS NOT NULL OR t.album_id = a.id) AND mta.artist_id IS NOT NULL
                     ORDER BY COALESCE(mat.disc_no, t.disc_no) ASC, COALESCE(mat.track_no, t.track_no) ASC, mta.position ASC LIMIT 1) AS primary_artist_id
             FROM music_albums a
             WHERE a.id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(bind.iter()), |r| {
            let id: String = r.get(0)?;
            let title: String = r.get(1)?;
            let kind_s: String = r.get(2)?;
            let year: Option<i64> = r.get(3)?;
            let art_url: Option<String> = r.get(4)?;
            let stored_track_count: Option<i64> = r.get(5)?;
            let is_comp: i64 = r.get(6)?;
            let primary_artist: String = r.get(7)?;
            let in_lib: i64 = r.get(8)?;
            let fav: i64 = r.get(9)?;
            let lib_cnt: i64 = r.get(10)?;
            let known_cnt: i64 = r.get(11)?;
            let explicit: i64 = r.get(12)?;
            let primary_artist_id: Option<String> = r.get(13)?;

            let kind = if is_comp != 0 {
                MusicAlbumKind::Compilation
            } else {
                MusicAlbumKind::parse(&kind_s)
            };
            let artist_name = if primary_artist.trim().is_empty() {
                if kind == MusicAlbumKind::Compilation {
                    "Various Artists".to_string()
                } else {
                    "Unknown Artist".to_string()
                }
            } else {
                primary_artist
            };
            let artist_id = if kind == MusicAlbumKind::Compilation {
                Some("art_various".to_string())
            } else {
                primary_artist_id
            };
            let total_tracks = stored_track_count
                .map(|c| c.max(known_cnt))
                .or_else(|| (known_cnt > 0).then_some(known_cnt))
                .map(|c| c.max(0) as u32);
            let lib_track_count = (in_lib != 0 || lib_cnt > 0).then_some(lib_cnt.max(0) as u32);

            Ok((
                id.clone(),
                MusicAlbumSummary {
                    id,
                    title,
                    artists: vec![MusicArtistRef {
                        id: artist_id,
                        name: artist_name,
                    }],
                    kind,
                    year: year.and_then(|v| u16::try_from(v).ok()),
                    art: build_music_art(crypto, art_url.as_deref()),
                    explicit: explicit != 0,
                    in_library: in_lib != 0 || lib_cnt > 0,
                    favorite: fav != 0,
                    library_track_count: lib_track_count,
                    track_count: total_tracks,
                },
            ))
        })?;
        for row in rows {
            let (id, summary) = row?;
            map.insert(id, summary);
        }
    }

    Ok(album_ids
        .iter()
        .filter_map(|id| map.get(id).cloned())
        .collect())
}

/// Batch-loads [`MusicArtistSummary`] records for `artist_ids` (preserving input order) with
/// per-user `in_library` and `favorite`.
pub(crate) fn load_artist_summaries_by_ids(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    artist_ids: &[String],
) -> ApiResult<Vec<MusicArtistSummary>> {
    if artist_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut unique: Vec<&str> = Vec::with_capacity(artist_ids.len());
    let mut seen: HashSet<&str> = HashSet::with_capacity(artist_ids.len());
    for id in artist_ids {
        if seen.insert(id.as_str()) {
            unique.push(id.as_str());
        }
    }

    let mut map: HashMap<String, MusicArtistSummary> = HashMap::with_capacity(unique.len());
    for chunk in unique.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let mut bind: Vec<SqlValue> = Vec::with_capacity(chunk.len() + 1);
        bind.push(SqlValue::Text(user_id.to_string()));
        for id in chunk {
            bind.push(SqlValue::Text((*id).to_string()));
        }
        let sql = format!(
            "SELECT ar.id, ar.name, ar.art_url,
                    EXISTS(SELECT 1 FROM music_library_artists la WHERE la.user_id = ?1 AND la.artist_id = ar.id) AS in_lib,
                    COALESCE((SELECT eu.favorite FROM music_entity_user eu WHERE eu.user_id = ?1 AND eu.kind = 'artist' AND eu.id = ar.id), 0) AS fav,
                    (SELECT COUNT(DISTINCT lt.track_id)
                     FROM music_library_tracks lt
                     JOIN music_track_artists mta ON mta.track_id = lt.track_id
                     WHERE lt.user_id = ?1 AND mta.artist_id = ar.id) AS lib_song_cnt
             FROM music_artists ar
             WHERE ar.id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(bind.iter()), |r| {
            let id: String = r.get(0)?;
            let name: String = r.get(1)?;
            let art_url: Option<String> = r.get(2)?;
            let in_lib: i64 = r.get(3)?;
            let fav: i64 = r.get(4)?;
            let lib_song_cnt: i64 = r.get(5)?;
            let subtitle = if lib_song_cnt > 0 {
                Some(if lib_song_cnt == 1 {
                    "1 song".to_string()
                } else {
                    format!("{lib_song_cnt} songs")
                })
            } else {
                None
            };
            Ok((
                id.clone(),
                MusicArtistSummary {
                    id,
                    name,
                    art: build_music_art(crypto, art_url.as_deref()),
                    subtitle,
                    in_library: in_lib != 0,
                    favorite: fav != 0,
                },
            ))
        })?;
        for row in rows {
            let (id, summary) = row?;
            map.insert(id, summary);
        }
    }

    Ok(artist_ids
        .iter()
        .filter_map(|id| map.get(id).cloned())
        .collect())
}

/// Resolves an existing canonical `trk_<id>` or mints one for an unknown `yt:<videoId>` ref.
pub(crate) async fn ensure_canonical_track(
    state: &Arc<AppState>,
    track_ref: &str,
) -> ApiResult<String> {
    if !is_valid_music_track_ref(track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }
    let st = Arc::clone(state);
    let tref = track_ref.to_string();
    if let Some(existing) =
        blocking(move || st.music.store.resolve_existing_track_id(&tref)).await?
    {
        return Ok(existing);
    }
    if track_ref.starts_with("trk_") {
        return Err(ApiError::NotFound("Song not found".into()));
    }

    // Song records are shared by everyone on this server, so their details only ever come from
    // the catalogue, never from the request.
    let mint_input = catalog::track_info(state, track_ref, Lane::Foreground).await?;

    let st = Arc::clone(state);
    blocking(move || st.music.store.resolve_or_mint(&mint_input)).await
}

/// Songs one request may ask YouTube about; all others must be known or come from a loaded page.
const MAX_LOOKUPS_PER_REQUEST: usize = 50;

/// [`ensure_canonical_track`] for a list of songs, in the order given.
pub(crate) async fn ensure_canonical_tracks(
    state: &Arc<AppState>,
    track_refs: &[String],
) -> ApiResult<Vec<String>> {
    if track_refs.iter().any(|r| !is_valid_music_track_ref(r)) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }
    let st = Arc::clone(state);
    let refs = track_refs.to_vec();
    let mut ids: HashMap<String, String> = blocking(move || {
        let store = &st.music.store;
        let mut ids = HashMap::with_capacity(refs.len());
        for track_ref in refs {
            if ids.contains_key(&track_ref) {
                continue;
            }
            let id = match store.resolve_existing_track_id(&track_ref)? {
                Some(id) => id,
                None if track_ref.starts_with("trk_") => {
                    return Err(ApiError::NotFound("Song not found".into()));
                }
                None => match catalog::seen_track_info(&st.tube.cache, &track_ref) {
                    Some(info) => store.resolve_or_mint(&info)?,
                    None => continue,
                },
            };
            ids.insert(track_ref, id);
        }
        Ok(ids)
    })
    .await?;

    let mut lookups = 0;
    for track_ref in track_refs {
        if ids.contains_key(track_ref) {
            continue;
        }
        // The songs found so far are kept, so asking again continues where this stopped.
        if lookups == MAX_LOOKUPS_PER_REQUEST {
            return Err(ApiError::with_code(
                StatusCode::SERVICE_UNAVAILABLE,
                "music_too_many_new_songs",
                "These are many songs McHub has not seen before. Try again to add them all.",
            ));
        }
        lookups += 1;
        let id = ensure_canonical_track(state, track_ref).await?;
        ids.insert(track_ref.clone(), id);
    }
    Ok(track_refs
        .iter()
        .filter_map(|r| ids.get(r).cloned())
        .collect())
}

/// Inserts `(user_id, track_id)` into `music_library_tracks`, its album into `music_library_albums`,
/// and (when the album is not a compilation) its non-"Various Artists" artists into `music_library_artists`.
pub(crate) fn add_track_to_user_library_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    track_id: &str,
    now: &str,
) -> ApiResult<()> {
    tx.execute(
        "INSERT OR IGNORE INTO music_library_tracks (user_id, track_id, added_at)
         VALUES (?1, ?2, ?3)",
        params![user_id, track_id, now],
    )?;

    let album_meta: Option<(Option<String>, i64, Option<String>)> = tx
        .query_row(
            "SELECT t.album_id, COALESCE(a.is_compilation, 0), a.kind
             FROM music_tracks t
             LEFT JOIN music_albums a ON a.id = t.album_id
             WHERE t.id = ?1",
            params![track_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;

    let mut is_compilation = false;
    if let Some((album_id, is_comp, kind_opt)) = album_meta {
        is_compilation = is_comp != 0 || kind_opt.as_deref() == Some("compilation");
        if let Some(aid) = album_id {
            tx.execute(
                "INSERT OR IGNORE INTO music_library_albums (user_id, album_id, added_at)
                 VALUES (?1, ?2, ?3)",
                params![user_id, aid, now],
            )?;
        }
    }

    if !is_compilation {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT mta.artist_id, COALESCE(ar.name, mta.name)
             FROM music_track_artists mta
             LEFT JOIN music_artists ar ON ar.id = mta.artist_id
             WHERE mta.track_id = ?1 AND mta.artist_id IS NOT NULL",
        )?;
        let artist_rows: Vec<(String, String)> = stmt
            .query_map(params![track_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (aid, name) in artist_rows {
            if aid != "art_various" && !name.trim().eq_ignore_ascii_case("various artists") {
                tx.execute(
                    "INSERT OR IGNORE INTO music_library_artists (user_id, artist_id, added_at)
                     VALUES (?1, ?2, ?3)",
                    params![user_id, aid, now],
                )?;
            }
        }
    }
    Ok(())
}

fn cleanup_orphan_artists_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    candidate_artist_ids: &[String],
) -> ApiResult<()> {
    for aid in candidate_artist_ids {
        let remaining: i64 = tx.query_row(
            "SELECT COUNT(*)
             FROM music_library_tracks lt
             JOIN music_tracks t ON t.id = lt.track_id
             JOIN music_track_artists mta ON mta.track_id = t.id
             LEFT JOIN music_albums a ON a.id = t.album_id
             WHERE lt.user_id = ?1 AND mta.artist_id = ?2
               AND (
                   a.id IS NULL
                   OR (a.is_compilation = 0 AND a.kind <> 'compilation')
                   OR EXISTS(
                       SELECT 1 FROM music_library_albums la2
                       JOIN music_albums a2 ON a2.id = la2.album_id
                       JOIN music_album_tracks mat2 ON mat2.album_id = a2.id
                       WHERE la2.user_id = lt.user_id AND mat2.track_id = t.id
                         AND a2.is_compilation = 0 AND a2.kind <> 'compilation'
                   )
               )",
            params![user_id, aid],
            |r| r.get(0),
        )?;
        if remaining == 0 {
            tx.execute(
                "DELETE FROM music_library_artists WHERE user_id = ?1 AND artist_id = ?2",
                params![user_id, aid],
            )?;
        }
    }
    Ok(())
}

// =============================================================================================
// Cursor & bucket helpers
// =============================================================================================

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
enum CursorVal {
    Int(i64),
    Str(String),
}

impl CursorVal {
    fn as_sql(&self) -> SqlValue {
        match self {
            Self::Int(v) => SqlValue::Integer(*v),
            Self::Str(s) => SqlValue::Text(s.clone()),
        }
    }

    fn cmp_val(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => a.cmp(b),
            (Self::Str(a), Self::Str(b)) => a.cmp(b),
            (Self::Int(_), Self::Str(_)) => Ordering::Less,
            (Self::Str(_), Self::Int(_)) => Ordering::Greater,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct LibraryCursor {
    v: u8,
    view: String,
    sort: String,
    dir: String,
    k: Vec<CursorVal>,
    id: String,
}

fn encode_cursor(cursor: &LibraryCursor) -> ApiResult<String> {
    let json = serde_json::to_vec(cursor)?;
    Ok(URL_SAFE_NO_PAD.encode(json))
}

fn decode_cursor(
    raw: &str,
    expected_view: &str,
    expected_sort: MusicSort,
    expected_dir: SortDir,
    expected_key_len: usize,
) -> ApiResult<LibraryCursor> {
    if raw.is_empty() || raw.len() > MAX_CURSOR_BYTES {
        return Err(ApiError::BadRequest("Invalid pagination cursor".into()));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .map_err(|_| ApiError::BadRequest("Invalid pagination cursor".into()))?;
    let cur: LibraryCursor = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::BadRequest("Invalid pagination cursor".into()))?;
    if cur.v != 1
        || cur.view != expected_view
        || cur.sort != expected_sort.as_str()
        || cur.dir != expected_dir.as_str()
        || cur.k.len() != expected_key_len
    {
        return Err(ApiError::BadRequest(
            "Pagination cursor does not match current query".into(),
        ));
    }
    Ok(cur)
}

fn parse_limit(raw: Option<u32>) -> usize {
    raw.map(|v| (v as usize).clamp(1, MAX_PAGE_LIMIT))
        .unwrap_or(DEFAULT_PAGE_LIMIT)
}

fn parse_favorite_filter(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn parse_bucket_filter(raw: Option<&str>) -> ApiResult<Option<String>> {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    let upper = val.to_ascii_uppercase();
    if upper == "#" || (upper.len() == 1 && upper.as_bytes()[0].is_ascii_uppercase()) {
        Ok(Some(upper))
    } else {
        Err(ApiError::BadRequest(format!(
            "Invalid bucket '{val}' (expected A-Z or #)"
        )))
    }
}

fn parse_search_query(raw: Option<&str>) -> Option<String> {
    raw.map(|s| clean_text(s, MAX_QUERY_CHARS))
        .filter(|s| !s.is_empty())
}

fn alpha_flag(sort_key: &str) -> i64 {
    if sort_key
        .as_bytes()
        .first()
        .is_some_and(|b| b.is_ascii_alphabetic())
    {
        0
    } else {
        1
    }
}

fn escape_like(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 4);
    for ch in input.chars() {
        match ch {
            '\\' | '%' | '_' => {
                out.push('\\');
                out.push(ch);
            }
            other => out.push(other),
        }
    }
    out
}

fn push_sql_param(params: &mut Vec<SqlValue>, val: SqlValue) -> String {
    params.push(val);
    format!("?{}", params.len())
}

fn ordered_buckets_vec(counts: &HashMap<String, u32>) -> Vec<(String, u32)> {
    let mut out = Vec::with_capacity(counts.len());
    for b in b'A'..=b'Z' {
        let key = (b as char).to_string();
        if let Some(&cnt) = counts.get(&key) {
            if cnt > 0 {
                out.push((key, cnt));
            }
        }
    }
    if let Some(&cnt) = counts.get("#") {
        if cnt > 0 {
            out.push(("#".to_string(), cnt));
        }
    }
    out
}

/// Builds a strictly-after SQL keyset predicate `(r_0, ..., r_n) >/< (c_0, ..., c_n)`
/// where every component has its own [`SortDir`] (`Asc` => `>`, `Desc` => `<`).
fn build_keyset_sql(
    components: &[(&str, SortDir, &CursorVal)],
    params: &mut Vec<SqlValue>,
) -> String {
    let mut param_refs = Vec::with_capacity(components.len());
    for (_, _, val) in components {
        param_refs.push(push_sql_param(params, val.as_sql()));
    }
    let mut branches = Vec::with_capacity(components.len());
    for i in 0..components.len() {
        let mut conj = Vec::with_capacity(i + 1);
        for j in 0..i {
            conj.push(format!("{} = {}", components[j].0, param_refs[j]));
        }
        let op = match components[i].1 {
            SortDir::Asc => ">",
            SortDir::Desc => "<",
        };
        conj.push(format!("{} {op} {}", components[i].0, param_refs[i]));
        branches.push(format!("({})", conj.join(" AND ")));
    }
    format!("({})", branches.join(" OR "))
}

fn cmp_key_tuple(
    a_k: &[CursorVal],
    a_id: &str,
    b_k: &[CursorVal],
    b_id: &str,
    dirs: &[SortDir],
    id_dir: SortDir,
) -> Ordering {
    for ((av, bv), &d) in a_k.iter().zip(b_k.iter()).zip(dirs.iter()) {
        let ord = av.cmp_val(bv);
        let ord = match d {
            SortDir::Asc => ord,
            SortDir::Desc => ord.reverse(),
        };
        if ord != Ordering::Equal {
            return ord;
        }
    }
    let id_ord = a_id.cmp(b_id);
    match id_dir {
        SortDir::Asc => id_ord,
        SortDir::Desc => id_ord.reverse(),
    }
}

// =============================================================================================
// GET /library/songs — fast two-stream keyset pagination (handles 20,000+ songs + Get Info!)
// =============================================================================================

struct SongSortMeta {
    dirs: Vec<SortDir>,
    id_dir: SortDir,
}

fn song_sort_meta(sort: MusicSort, dir: SortDir) -> SongSortMeta {
    match sort {
        MusicSort::Title => SongSortMeta {
            dirs: vec![dir, dir],
            id_dir: dir,
        },
        MusicSort::Artist => SongSortMeta {
            dirs: vec![dir, dir, dir, dir],
            id_dir: dir,
        },
        MusicSort::Album => SongSortMeta {
            // Album title respects `dir`; tracks within each album always stay disc -> track -> title.
            dirs: vec![
                dir,
                dir,
                SortDir::Asc,
                SortDir::Asc,
                SortDir::Asc,
                SortDir::Asc,
            ],
            id_dir: SortDir::Asc,
        },
        MusicSort::Year => SongSortMeta {
            dirs: vec![SortDir::Asc, dir, SortDir::Asc, SortDir::Asc],
            id_dir: SortDir::Asc,
        },
        MusicSort::RecentlyAdded => SongSortMeta {
            dirs: vec![dir],
            id_dir: dir,
        },
        MusicSort::RecentlyPlayed | MusicSort::Rating | MusicSort::Duration => SongSortMeta {
            dirs: vec![SortDir::Asc, dir],
            id_dir: dir,
        },
        MusicSort::Plays => SongSortMeta {
            dirs: vec![dir],
            id_dir: dir,
        },
    }
}

struct SongKeyRow {
    id: String,
    keys: Vec<CursorVal>,
}

const SONG_BASE_FROM: &str = "FROM music_library_tracks lt \
     JOIN music_tracks t ON t.id = lt.track_id \
     LEFT JOIN music_albums a ON a.id = t.album_id \
     LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id";

const NO_TEXT_OVERRIDE_PRED: &str = "(NULLIF(trim(u.title_override), '') IS NULL \
     AND NULLIF(trim(u.artist_override), '') IS NULL \
     AND NULLIF(trim(u.album_override), '') IS NULL)";

const HAS_TEXT_OVERRIDE_PRED: &str = "(NULLIF(trim(u.title_override), '') IS NOT NULL \
     OR NULLIF(trim(u.artist_override), '') IS NOT NULL \
     OR NULLIF(trim(u.album_override), '') IS NOT NULL)";

fn song_sql_exprs(sort: MusicSort) -> (Vec<&'static str>, &'static str) {
    let id_expr = "t.id";
    let exprs = match sort {
        MusicSort::Title => vec![
            "CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END",
            "t.sort_title",
        ],
        MusicSort::Artist => vec![
            "CASE WHEN substr(t.sort_artist, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END",
            "t.sort_artist",
            "CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END",
            "t.sort_title",
        ],
        MusicSort::Album => vec![
            "CASE WHEN substr(COALESCE(a.sort_title, ''), 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END",
            "COALESCE(a.sort_title, '')",
            "COALESCE(u.disc_no_override, t.disc_no, 1)",
            "COALESCE(u.track_no_override, t.track_no, 999999)",
            "CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END",
            "t.sort_title",
        ],
        MusicSort::Year => vec![
            "CASE WHEN COALESCE(u.year_override, t.year) IS NULL THEN 1 ELSE 0 END",
            "COALESCE(u.year_override, t.year, 0)",
            "CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END",
            "t.sort_title",
        ],
        MusicSort::RecentlyAdded => vec!["lt.added_at"],
        MusicSort::RecentlyPlayed => vec![
            "CASE WHEN u.last_played_at IS NULL THEN 1 ELSE 0 END",
            "COALESCE(u.last_played_at, '')",
        ],
        MusicSort::Plays => vec!["COALESCE(u.play_count, 0)"],
        MusicSort::Rating => vec![
            "CASE WHEN u.rating IS NULL THEN 1 ELSE 0 END",
            "COALESCE(u.rating, 0)",
        ],
        MusicSort::Duration => vec![
            "CASE WHEN t.duration_ms IS NULL THEN 1 ELSE 0 END",
            "COALESCE(t.duration_ms, 0)",
        ],
    };
    (exprs, id_expr)
}

fn song_bucket_sql_col(sort: MusicSort) -> &'static str {
    match sort {
        MusicSort::Artist => "t.sort_artist",
        MusicSort::Album => "COALESCE(a.sort_title, '')",
        _ => "t.sort_title",
    }
}

fn append_common_song_filters(
    clauses: &mut Vec<String>,
    params: &mut Vec<SqlValue>,
    fav_only: bool,
    genre: Option<&str>,
    composer: Option<&str>,
) {
    if fav_only {
        clauses.push("COALESCE(u.favorite, 0) = 1".to_string());
    }
    if let Some(g) = genre {
        let g_lower = g.to_ascii_lowercase();
        if g_lower == "other" {
            clauses.push(
                "(NULLIF(trim(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, '')), '') IS NULL \
                  OR lower(trim(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, ''))) = 'other')"
                    .to_string(),
            );
        } else {
            let p = push_sql_param(params, SqlValue::Text(g_lower));
            clauses.push(format!(
                "lower(trim(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, ''))) = {p}"
            ));
        }
    }
    if let Some(c) = composer {
        let p = push_sql_param(params, SqlValue::Text(c.to_ascii_lowercase()));
        clauses.push(format!(
            "lower(trim(COALESCE(NULLIF(trim(u.composer_override), ''), t.composer, ''))) = {p}"
        ));
    }
}

pub(crate) fn query_library_songs(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    q: &MusicLibraryQuery,
) -> ApiResult<MusicLibraryPage<MusicTrack>> {
    let sort = q
        .sort
        .as_deref()
        .map(MusicSort::parse)
        .unwrap_or(MusicSort::Title);
    let dir = q.dir.as_deref().map(SortDir::parse).unwrap_or(SortDir::Asc);
    let limit = parse_limit(q.limit);
    let fav_only = parse_favorite_filter(q.favorite.as_deref());
    let genre_filter = q
        .genre
        .as_deref()
        .map(|s| clean_text(s, MAX_GENRE_CHARS))
        .filter(|s| !s.is_empty());
    let composer_filter = q
        .composer
        .as_deref()
        .map(|s| clean_text(s, MAX_INFO_TEXT_CHARS))
        .filter(|s| !s.is_empty());
    let bucket_filter = parse_bucket_filter(q.bucket.as_deref())?;
    let search_q = parse_search_query(q.q.as_deref());

    let meta = song_sort_meta(sort, dir);
    let cursor = match q.cursor.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => Some(decode_cursor(raw, "songs", sort, dir, meta.dirs.len())?),
        None => None,
    };

    let mut bucket_counts: HashMap<String, u32> = HashMap::new();
    let bucket_col = song_bucket_sql_col(sort);

    // -------------------------------------------------------------------------
    // Stream B: Text-overridden songs (INNER JOIN music_track_user so SQLite only
    // inspects rows with overrides instead of scanning all 20,000 library rows).
    // -------------------------------------------------------------------------
    let mut b_params = vec![SqlValue::Text(user_id.to_string())];
    let mut b_clauses = vec![
        "u.user_id = ?1".to_string(),
        HAS_TEXT_OVERRIDE_PRED.to_string(),
    ];
    append_common_song_filters(
        &mut b_clauses,
        &mut b_params,
        fav_only,
        genre_filter.as_deref(),
        composer_filter.as_deref(),
    );

    let stream_b_artist_col = if search_q.is_some() {
        "COALESCE((SELECT group_concat(name, ', ' ORDER BY position ASC) \
                   FROM music_track_artists mta WHERE mta.track_id = t.id), '')"
    } else {
        "''"
    };
    let stream_b_sql = format!(
        "SELECT t.id, t.title, t.sort_title, t.sort_artist, COALESCE(a.title, ''), COALESCE(a.sort_title, ''),
                u.title_override, u.artist_override, u.album_override,
                COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, ''),
                COALESCE(NULLIF(trim(u.composer_override), ''), t.composer, ''),
                COALESCE(u.year_override, t.year),
                COALESCE(u.disc_no_override, t.disc_no, 1),
                COALESCE(u.track_no_override, t.track_no, 999999),
                lt.added_at, u.last_played_at, COALESCE(u.play_count, 0), u.rating, t.duration_ms,
                {stream_b_artist_col}
         FROM music_track_user u
         JOIN music_library_tracks lt ON lt.user_id = u.user_id AND lt.track_id = u.track_id
         JOIN music_tracks t ON t.id = u.track_id
         LEFT JOIN music_albums a ON a.id = t.album_id
         WHERE {}",
        b_clauses.join(" AND ")
    );

    let search_folded = search_q.as_deref().map(music_sort_key);
    let search_raw_lower = search_q.as_deref().map(str::to_ascii_lowercase);
    let mut stream_b: Vec<SongKeyRow> = Vec::new();
    let mut overridden_ids: Vec<String> = Vec::new();
    {
        let mut stmt = conn.prepare(&stream_b_sql)?;
        let rows = stmt.query_map(params_from_iter(b_params.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, i64>(12)?,
                r.get::<_, i64>(13)?,
                r.get::<_, String>(14)?,
                r.get::<_, Option<String>>(15)?,
                r.get::<_, i64>(16)?,
                r.get::<_, Option<i64>>(17)?,
                r.get::<_, Option<i64>>(18)?,
                r.get::<_, String>(19)?,
            ))
        })?;
        for row in rows {
            let (
                id,
                base_title,
                base_sort_title,
                base_sort_artist,
                base_album,
                base_sort_album,
                title_ov,
                artist_ov,
                album_ov,
                eff_genre,
                eff_composer,
                eff_year,
                eff_disc,
                eff_track,
                added_at,
                last_played_at,
                play_count,
                rating,
                duration_ms,
                base_artists_joined,
            ) = row?;

            overridden_ids.push(id.clone());

            let eff_title = title_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&base_title);
            let eff_sort_title = title_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(music_sort_key)
                .unwrap_or(base_sort_title);
            let eff_artist_str = artist_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let eff_sort_artist = eff_artist_str
                .map(music_sort_key)
                .unwrap_or(base_sort_artist);
            let eff_album = album_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&base_album);
            let eff_sort_album = album_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(music_sort_key)
                .unwrap_or(base_sort_album);

            if let (Some(ref fold_n), Some(ref raw_n)) = (&search_folded, &search_raw_lower) {
                let matched = eff_sort_title.contains(fold_n.as_str())
                    || eff_sort_artist.contains(fold_n.as_str())
                    || eff_sort_album.contains(fold_n.as_str())
                    || eff_title.to_ascii_lowercase().contains(raw_n.as_str())
                    || eff_artist_str
                        .unwrap_or(&base_artists_joined)
                        .to_ascii_lowercase()
                        .contains(raw_n.as_str())
                    || eff_album.to_ascii_lowercase().contains(raw_n.as_str())
                    || eff_genre.to_ascii_lowercase().contains(raw_n.as_str())
                    || eff_composer.to_ascii_lowercase().contains(raw_n.as_str());
                if !matched {
                    continue;
                }
            }

            let row_bucket = match sort {
                MusicSort::Artist => music_sort_bucket(&eff_sort_artist),
                MusicSort::Album => music_sort_bucket(&eff_sort_album),
                _ => music_sort_bucket(&eff_sort_title),
            };
            *bucket_counts.entry(row_bucket.to_string()).or_insert(0) += 1;

            if let Some(ref want_b) = bucket_filter {
                if row_bucket != want_b.as_str() {
                    continue;
                }
            }

            let keys = match sort {
                MusicSort::Title => vec![
                    CursorVal::Int(alpha_flag(&eff_sort_title)),
                    CursorVal::Str(eff_sort_title),
                ],
                MusicSort::Artist => vec![
                    CursorVal::Int(alpha_flag(&eff_sort_artist)),
                    CursorVal::Str(eff_sort_artist),
                    CursorVal::Int(alpha_flag(&eff_sort_title)),
                    CursorVal::Str(eff_sort_title),
                ],
                MusicSort::Album => vec![
                    CursorVal::Int(alpha_flag(&eff_sort_album)),
                    CursorVal::Str(eff_sort_album),
                    CursorVal::Int(eff_disc),
                    CursorVal::Int(eff_track),
                    CursorVal::Int(alpha_flag(&eff_sort_title)),
                    CursorVal::Str(eff_sort_title),
                ],
                MusicSort::Year => vec![
                    CursorVal::Int(i64::from(eff_year.is_none())),
                    CursorVal::Int(eff_year.unwrap_or(0)),
                    CursorVal::Int(alpha_flag(&eff_sort_title)),
                    CursorVal::Str(eff_sort_title),
                ],
                MusicSort::RecentlyAdded => vec![CursorVal::Str(added_at)],
                MusicSort::RecentlyPlayed => vec![
                    CursorVal::Int(i64::from(last_played_at.is_none())),
                    CursorVal::Str(last_played_at.unwrap_or_default()),
                ],
                MusicSort::Plays => vec![CursorVal::Int(play_count)],
                MusicSort::Rating => vec![
                    CursorVal::Int(i64::from(rating.is_none())),
                    CursorVal::Int(rating.unwrap_or(0)),
                ],
                MusicSort::Duration => vec![
                    CursorVal::Int(i64::from(duration_ms.is_none())),
                    CursorVal::Int(duration_ms.unwrap_or(0)),
                ],
            };

            if let Some(ref cur) = cursor {
                if cmp_key_tuple(&keys, &id, &cur.k, &cur.id, &meta.dirs, meta.id_dir)
                    != Ordering::Greater
                {
                    continue;
                }
            }
            stream_b.push(SongKeyRow { id, keys });
        }
    }

    if !stream_b.is_empty() {
        stream_b
            .sort_by(|a, b| cmp_key_tuple(&a.keys, &a.id, &b.keys, &b.id, &meta.dirs, meta.id_dir));
        stream_b.truncate(limit + 1);
    }

    // -------------------------------------------------------------------------
    // Stream A: Non-text-overridden songs (skip unused JOINs for 20k-song speed!)
    // -------------------------------------------------------------------------
    let use_not_in_exclusion = !overridden_ids.is_empty() && overridden_ids.len() <= 200;
    let need_override_pred_in_a = !overridden_ids.is_empty() && !use_not_in_exclusion;
    let need_user_for_filters = fav_only
        || genre_filter.is_some()
        || composer_filter.is_some()
        || search_q.is_some()
        || need_override_pred_in_a;
    let need_user_for_sort = matches!(
        sort,
        MusicSort::Album
            | MusicSort::Year
            | MusicSort::RecentlyPlayed
            | MusicSort::Plays
            | MusicSort::Rating
    );
    let need_album_join_a = search_q.is_some() || sort == MusicSort::Album;

    let build_from = |with_album: bool, with_user: bool| -> String {
        let mut s =
            String::from("FROM music_library_tracks lt JOIN music_tracks t ON t.id = lt.track_id");
        if with_album {
            s.push_str(" LEFT JOIN music_albums a ON a.id = t.album_id");
        }
        if with_user {
            s.push_str(
                " LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id",
            );
        }
        s
    };

    let mut base_params = vec![SqlValue::Text(user_id.to_string())];
    let mut base_clauses = vec!["lt.user_id = ?1".to_string()];
    if use_not_in_exclusion {
        let mut phs = Vec::with_capacity(overridden_ids.len());
        for oid in &overridden_ids {
            phs.push(push_sql_param(
                &mut base_params,
                SqlValue::Text(oid.clone()),
            ));
        }
        base_clauses.push(format!("t.id NOT IN ({})", phs.join(", ")));
    } else if need_override_pred_in_a {
        base_clauses.push(NO_TEXT_OVERRIDE_PRED.to_string());
    }
    append_common_song_filters(
        &mut base_clauses,
        &mut base_params,
        fav_only,
        genre_filter.as_deref(),
        composer_filter.as_deref(),
    );
    if let Some(ref needle_raw) = search_q {
        let folded = music_sort_key(needle_raw);
        let raw_lower = needle_raw.to_ascii_lowercase();
        let p_fold = push_sql_param(
            &mut base_params,
            SqlValue::Text(format!("%{}%", escape_like(&folded))),
        );
        let p_raw = push_sql_param(
            &mut base_params,
            SqlValue::Text(format!("%{}%", escape_like(&raw_lower))),
        );
        base_clauses.push(format!(
            "(t.sort_title LIKE {p_fold} ESCAPE '\\' \
              OR t.sort_artist LIKE {p_fold} ESCAPE '\\' \
              OR COALESCE(a.sort_title, '') LIKE {p_fold} ESCAPE '\\' \
              OR lower(t.title) LIKE {p_raw} ESCAPE '\\' \
              OR lower(COALESCE(a.title, '')) LIKE {p_raw} ESCAPE '\\' \
              OR lower(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, '')) LIKE {p_raw} ESCAPE '\\' \
              OR lower(COALESCE(NULLIF(trim(u.composer_override), ''), t.composer, '')) LIKE {p_raw} ESCAPE '\\' \
              OR EXISTS(SELECT 1 FROM music_track_artists mta WHERE mta.track_id = t.id AND lower(mta.name) LIKE {p_raw} ESCAPE '\\'))"
        ));
    }

    let bucket_from_a = build_from(need_album_join_a, need_user_for_filters);
    let stream_a_where = base_clauses.join(" AND ");
    {
        let bucket_sql = format!(
            "SELECT CASE WHEN substr({bucket_col}, 1, 1) BETWEEN 'a' AND 'z' \
                         THEN upper(substr({bucket_col}, 1, 1)) ELSE '#' END AS b, \
                    COUNT(*) \
             {bucket_from_a} \
             WHERE {stream_a_where} \
             GROUP BY b"
        );
        let mut stmt = conn.prepare(&bucket_sql)?;
        let rows = stmt.query_map(params_from_iter(base_params.iter()), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (b, cnt) = row?;
            *bucket_counts.entry(b).or_insert(0) += cnt.max(0) as u32;
        }
    }

    let mut page_a_clauses = base_clauses;
    let mut page_a_params = base_params;
    if let Some(ref want_b) = bucket_filter {
        if want_b == "#" {
            page_a_clauses.push(format!(
                "NOT (substr({bucket_col}, 1, 1) BETWEEN 'a' AND 'z')"
            ));
        } else {
            let pb = push_sql_param(
                &mut page_a_params,
                SqlValue::Text(want_b.to_ascii_lowercase()),
            );
            page_a_clauses.push(format!("substr({bucket_col}, 1, 1) = {pb}"));
        }
    }

    let (exprs, id_expr) = song_sql_exprs(sort);
    if let Some(ref cur) = cursor {
        let cur_id_val = CursorVal::Str(cur.id.clone());
        let mut comps: Vec<(&str, SortDir, &CursorVal)> = Vec::with_capacity(exprs.len() + 1);
        for (i, expr) in exprs.iter().enumerate() {
            comps.push((*expr, meta.dirs[i], &cur.k[i]));
        }
        comps.push((id_expr, meta.id_dir, &cur_id_val));
        page_a_clauses.push(build_keyset_sql(&comps, &mut page_a_params));
    }

    let mut order_parts: Vec<String> = Vec::with_capacity(exprs.len() + 1);
    for (expr, &d) in exprs.iter().zip(meta.dirs.iter()) {
        let dir_kw = match d {
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        };
        order_parts.push(format!("{expr} {dir_kw}"));
    }
    order_parts.push(format!(
        "{id_expr} {}",
        match meta.id_dir {
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        }
    ));

    let page_from_a = build_from(
        need_album_join_a,
        need_user_for_filters || need_user_for_sort,
    );
    let p_lim = push_sql_param(&mut page_a_params, SqlValue::Integer((limit + 1) as i64));
    let select_cols = exprs.join(", ");
    let page_a_sql = format!(
        "SELECT {id_expr}, {select_cols} \
         {page_from_a} \
         WHERE {} \
         ORDER BY {} \
         LIMIT {p_lim}",
        page_a_clauses.join(" AND "),
        order_parts.join(", "),
    );

    let mut stream_a: Vec<SongKeyRow> = Vec::new();
    {
        let mut stmt = conn.prepare(&page_a_sql)?;
        let rows = stmt.query_map(params_from_iter(page_a_params.iter()), |r| {
            let id: String = r.get(0)?;
            let mut keys = Vec::with_capacity(exprs.len());
            for i in 0..exprs.len() {
                let raw = r.get_ref(i + 1)?;
                let cv = match raw {
                    rusqlite::types::ValueRef::Integer(v) => CursorVal::Int(v),
                    rusqlite::types::ValueRef::Text(bytes) => {
                        CursorVal::Str(String::from_utf8_lossy(bytes).into_owned())
                    }
                    rusqlite::types::ValueRef::Null => CursorVal::Str(String::new()),
                    rusqlite::types::ValueRef::Real(f) => CursorVal::Int(f as i64),
                    rusqlite::types::ValueRef::Blob(_) => CursorVal::Str(String::new()),
                };
                keys.push(cv);
            }
            Ok(SongKeyRow { id, keys })
        })?;
        for row in rows {
            stream_a.push(row?);
        }
    }

    // Merge sorted Stream A and Stream B up to `limit + 1`.
    let mut merged: Vec<SongKeyRow> = Vec::with_capacity(limit + 1);
    let mut ia = 0usize;
    let mut ib = 0usize;
    while merged.len() < limit + 1 {
        match (stream_a.get(ia), stream_b.get(ib)) {
            (Some(a), Some(b)) => {
                if cmp_key_tuple(&a.keys, &a.id, &b.keys, &b.id, &meta.dirs, meta.id_dir)
                    != Ordering::Greater
                {
                    merged.push(SongKeyRow {
                        id: a.id.clone(),
                        keys: a.keys.clone(),
                    });
                    ia += 1;
                } else {
                    merged.push(SongKeyRow {
                        id: b.id.clone(),
                        keys: b.keys.clone(),
                    });
                    ib += 1;
                }
            }
            (Some(a), None) => {
                merged.push(SongKeyRow {
                    id: a.id.clone(),
                    keys: a.keys.clone(),
                });
                ia += 1;
            }
            (None, Some(b)) => {
                merged.push(SongKeyRow {
                    id: b.id.clone(),
                    keys: b.keys.clone(),
                });
                ib += 1;
            }
            (None, None) => break,
        }
    }

    let has_more = merged.len() > limit;
    if has_more {
        merged.truncate(limit);
    }

    let next_cursor = if has_more {
        merged.last().map(|last| {
            encode_cursor(&LibraryCursor {
                v: 1,
                view: "songs".to_string(),
                sort: sort.as_str().to_string(),
                dir: dir.as_str().to_string(),
                k: last.keys.clone(),
                id: last.id.clone(),
            })
        })
    } else {
        None
    }
    .transpose()?;

    let total: u64 = match bucket_filter.as_deref() {
        Some(b) => u64::from(*bucket_counts.get(b).unwrap_or(&0)),
        None => bucket_counts.values().map(|&v| u64::from(v)).sum(),
    };
    let buckets = ordered_buckets_vec(&bucket_counts);

    let win_ids: Vec<String> = merged.into_iter().map(|r| r.id).collect();
    let items = hydrate_tracks_by_ids(conn, crypto, user_id, &win_ids)?;

    Ok(MusicLibraryPage {
        items,
        total,
        buckets,
        next_cursor,
    })
}

async fn songs_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<MusicLibraryQuery>,
) -> ApiResult<Json<MusicLibraryPage<MusicTrack>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || {
        let conn = db.conn()?;
        query_library_songs(&conn, &crypto, &uid, &q)
    })
    .await?;
    Ok(Json(page))
}

/// Unbiased partial Fisher-Yates shuffle over `ids` using OS entropy (`SysRng`),
/// keeping up to `limit` uniformly sampled distinct IDs in random order.
fn sample_random_track_ids(ids: &mut Vec<String>, limit: usize) {
    let take = ids.len().min(limit);
    let mut rng = SysRng;
    for i in 0..take {
        let remaining = (ids.len() - i) as u64;
        if remaining <= 1 {
            break;
        }
        let thresh = u64::MAX - (u64::MAX % remaining);
        let offset = loop {
            let v = rng.try_next_u64().unwrap_or(0);
            if v < thresh {
                break (v % remaining) as usize;
            }
        };
        ids.swap(i, i + offset);
    }
    ids.truncate(take);
}

/// Builds a full-library queue (up to `MUSIC_QUEUE_MAX_ITEMS` = 1,000) matching the current Songs
/// filter, hidden, and explicit rules: either in the exact shown sort order (`shuffle=false`) or
/// uniformly sampled at random across ALL matching songs (`shuffle=true`).
pub(crate) fn query_library_songs_queue(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    q: &MusicLibrarySongsQueueQuery,
) -> ApiResult<Vec<MusicTrack>> {
    let sort = q
        .sort
        .as_deref()
        .map(MusicSort::parse)
        .unwrap_or(MusicSort::Title);
    let dir = q.dir.as_deref().map(SortDir::parse).unwrap_or(SortDir::Asc);
    let limit = q
        .limit
        .map(|v| (v as usize).clamp(1, MUSIC_QUEUE_MAX_ITEMS))
        .unwrap_or(MUSIC_QUEUE_MAX_ITEMS);
    let fav_only = parse_favorite_filter(q.favorite.as_deref());
    let shuffle = parse_favorite_filter(q.shuffle.as_deref());
    let genre_filter = q
        .genre
        .as_deref()
        .map(|s| clean_text(s, MAX_GENRE_CHARS))
        .filter(|s| !s.is_empty());
    let composer_filter = q
        .composer
        .as_deref()
        .map(|s| clean_text(s, MAX_INFO_TEXT_CHARS))
        .filter(|s| !s.is_empty());
    let bucket_filter = parse_bucket_filter(q.bucket.as_deref())?;
    let search_q = parse_search_query(q.q.as_deref());
    let allow_explicit = load_prefs_envelope(conn, user_id)?.prefs.allow_explicit;

    let meta = song_sort_meta(sort, dir);
    let bucket_col = song_bucket_sql_col(sort);

    // Stream B: text-overridden songs (same matching/sorting semantics as `query_library_songs`).
    let mut b_params = vec![SqlValue::Text(user_id.to_string())];
    let mut b_clauses = vec![
        "u.user_id = ?1".to_string(),
        HAS_TEXT_OVERRIDE_PRED.to_string(),
        "t.unavailable_at IS NULL".to_string(),
    ];
    append_common_song_filters(
        &mut b_clauses,
        &mut b_params,
        fav_only,
        genre_filter.as_deref(),
        composer_filter.as_deref(),
    );

    let stream_b_artist_col = if search_q.is_some() {
        "COALESCE((SELECT group_concat(name, ', ' ORDER BY position ASC) \
                   FROM music_track_artists mta WHERE mta.track_id = t.id), '')"
    } else {
        "''"
    };
    let stream_b_sql = format!(
        "SELECT t.id, t.title, t.sort_title, t.sort_artist, COALESCE(a.title, ''), COALESCE(a.sort_title, ''),
                u.title_override, u.artist_override, u.album_override,
                COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, ''),
                COALESCE(NULLIF(trim(u.composer_override), ''), t.composer, ''),
                COALESCE(u.year_override, t.year),
                COALESCE(u.disc_no_override, t.disc_no, 1),
                COALESCE(u.track_no_override, t.track_no, 999999),
                lt.added_at, u.last_played_at, COALESCE(u.play_count, 0), u.rating, t.duration_ms,
                {stream_b_artist_col}, t.explicit
         FROM music_track_user u
         JOIN music_library_tracks lt ON lt.user_id = u.user_id AND lt.track_id = u.track_id
         JOIN music_tracks t ON t.id = u.track_id
         LEFT JOIN music_albums a ON a.id = t.album_id
         WHERE {}",
        b_clauses.join(" AND ")
    );

    let search_folded = search_q.as_deref().map(music_sort_key);
    let search_raw_lower = search_q.as_deref().map(str::to_ascii_lowercase);
    let mut stream_b: Vec<SongKeyRow> = Vec::new();
    let mut overridden_ids: Vec<String> = Vec::new();
    let mut explicit_fallback_id: Option<String> = None;
    {
        let mut stmt = conn.prepare(&stream_b_sql)?;
        let rows = stmt.query_map(params_from_iter(b_params.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, Option<String>>(8)?,
                r.get::<_, String>(9)?,
                r.get::<_, String>(10)?,
                r.get::<_, Option<i64>>(11)?,
                r.get::<_, i64>(12)?,
                r.get::<_, i64>(13)?,
                r.get::<_, String>(14)?,
                r.get::<_, Option<String>>(15)?,
                r.get::<_, i64>(16)?,
                r.get::<_, Option<i64>>(17)?,
                r.get::<_, Option<i64>>(18)?,
                r.get::<_, String>(19)?,
                r.get::<_, i64>(20)?,
            ))
        })?;
        for row in rows {
            let (
                id,
                base_title,
                base_sort_title,
                base_sort_artist,
                base_album,
                base_sort_album,
                title_ov,
                artist_ov,
                album_ov,
                eff_genre,
                eff_composer,
                eff_year,
                eff_disc,
                eff_track,
                added_at,
                last_played_at,
                play_count,
                rating,
                duration_ms,
                base_artists_joined,
                explicit_i,
            ) = row?;

            overridden_ids.push(id.clone());

            let eff_title = title_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&base_title);
            let eff_sort_title = title_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(music_sort_key)
                .unwrap_or(base_sort_title);
            let eff_artist_str = artist_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let eff_sort_artist = eff_artist_str
                .map(music_sort_key)
                .unwrap_or(base_sort_artist);
            let eff_album = album_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&base_album);
            let eff_sort_album = album_ov
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(music_sort_key)
                .unwrap_or(base_sort_album);

            if let (Some(ref fold_n), Some(ref raw_n)) = (&search_folded, &search_raw_lower) {
                let matched = eff_sort_title.contains(fold_n.as_str())
                    || eff_sort_artist.contains(fold_n.as_str())
                    || eff_sort_album.contains(fold_n.as_str())
                    || eff_title.to_ascii_lowercase().contains(raw_n.as_str())
                    || eff_artist_str
                        .unwrap_or(&base_artists_joined)
                        .to_ascii_lowercase()
                        .contains(raw_n.as_str())
                    || eff_album.to_ascii_lowercase().contains(raw_n.as_str())
                    || eff_genre.to_ascii_lowercase().contains(raw_n.as_str())
                    || eff_composer.to_ascii_lowercase().contains(raw_n.as_str());
                if !matched {
                    continue;
                }
            }

            let row_bucket = match sort {
                MusicSort::Artist => music_sort_bucket(&eff_sort_artist),
                MusicSort::Album => music_sort_bucket(&eff_sort_album),
                _ => music_sort_bucket(&eff_sort_title),
            };
            if let Some(ref want_b) = bucket_filter {
                if row_bucket != want_b.as_str() {
                    continue;
                }
            }

            if !allow_explicit && explicit_i != 0 {
                if explicit_fallback_id.is_none() {
                    explicit_fallback_id = Some(id);
                }
                continue;
            }

            let keys = if shuffle {
                Vec::new()
            } else {
                match sort {
                    MusicSort::Title => vec![
                        CursorVal::Int(alpha_flag(&eff_sort_title)),
                        CursorVal::Str(eff_sort_title),
                    ],
                    MusicSort::Artist => vec![
                        CursorVal::Int(alpha_flag(&eff_sort_artist)),
                        CursorVal::Str(eff_sort_artist),
                        CursorVal::Int(alpha_flag(&eff_sort_title)),
                        CursorVal::Str(eff_sort_title),
                    ],
                    MusicSort::Album => vec![
                        CursorVal::Int(alpha_flag(&eff_sort_album)),
                        CursorVal::Str(eff_sort_album),
                        CursorVal::Int(eff_disc),
                        CursorVal::Int(eff_track),
                        CursorVal::Int(alpha_flag(&eff_sort_title)),
                        CursorVal::Str(eff_sort_title),
                    ],
                    MusicSort::Year => vec![
                        CursorVal::Int(i64::from(eff_year.is_none())),
                        CursorVal::Int(eff_year.unwrap_or(0)),
                        CursorVal::Int(alpha_flag(&eff_sort_title)),
                        CursorVal::Str(eff_sort_title),
                    ],
                    MusicSort::RecentlyAdded => vec![CursorVal::Str(added_at)],
                    MusicSort::RecentlyPlayed => vec![
                        CursorVal::Int(i64::from(last_played_at.is_none())),
                        CursorVal::Str(last_played_at.unwrap_or_default()),
                    ],
                    MusicSort::Plays => vec![CursorVal::Int(play_count)],
                    MusicSort::Rating => vec![
                        CursorVal::Int(i64::from(rating.is_none())),
                        CursorVal::Int(rating.unwrap_or(0)),
                    ],
                    MusicSort::Duration => vec![
                        CursorVal::Int(i64::from(duration_ms.is_none())),
                        CursorVal::Int(duration_ms.unwrap_or(0)),
                    ],
                }
            };
            stream_b.push(SongKeyRow { id, keys });
        }
    }

    // Stream A: non-text-overridden songs.
    let use_not_in_exclusion = !overridden_ids.is_empty() && overridden_ids.len() <= 200;
    let need_override_pred_in_a = !overridden_ids.is_empty() && !use_not_in_exclusion;
    let need_user_for_filters = fav_only
        || genre_filter.is_some()
        || composer_filter.is_some()
        || search_q.is_some()
        || need_override_pred_in_a;
    let need_user_for_sort = !shuffle
        && matches!(
            sort,
            MusicSort::Album
                | MusicSort::Year
                | MusicSort::RecentlyPlayed
                | MusicSort::Plays
                | MusicSort::Rating
        );
    let need_album_join_a =
        search_q.is_some() || sort == MusicSort::Album && (!shuffle || bucket_filter.is_some());

    let mut base_params = vec![SqlValue::Text(user_id.to_string())];
    let mut base_clauses = vec![
        "lt.user_id = ?1".to_string(),
        "t.unavailable_at IS NULL".to_string(),
    ];
    if use_not_in_exclusion {
        let mut phs = Vec::with_capacity(overridden_ids.len());
        for oid in &overridden_ids {
            phs.push(push_sql_param(
                &mut base_params,
                SqlValue::Text(oid.clone()),
            ));
        }
        base_clauses.push(format!("t.id NOT IN ({})", phs.join(", ")));
    } else if need_override_pred_in_a {
        base_clauses.push(NO_TEXT_OVERRIDE_PRED.to_string());
    }
    append_common_song_filters(
        &mut base_clauses,
        &mut base_params,
        fav_only,
        genre_filter.as_deref(),
        composer_filter.as_deref(),
    );
    if let Some(ref needle_raw) = search_q {
        let folded = music_sort_key(needle_raw);
        let raw_lower = needle_raw.to_ascii_lowercase();
        let p_fold = push_sql_param(
            &mut base_params,
            SqlValue::Text(format!("%{}%", escape_like(&folded))),
        );
        let p_raw = push_sql_param(
            &mut base_params,
            SqlValue::Text(format!("%{}%", escape_like(&raw_lower))),
        );
        base_clauses.push(format!(
            "(t.sort_title LIKE {p_fold} ESCAPE '\\' \
              OR t.sort_artist LIKE {p_fold} ESCAPE '\\' \
              OR COALESCE(a.sort_title, '') LIKE {p_fold} ESCAPE '\\' \
              OR lower(t.title) LIKE {p_raw} ESCAPE '\\' \
              OR lower(COALESCE(a.title, '')) LIKE {p_raw} ESCAPE '\\' \
              OR lower(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, '')) LIKE {p_raw} ESCAPE '\\' \
              OR lower(COALESCE(NULLIF(trim(u.composer_override), ''), t.composer, '')) LIKE {p_raw} ESCAPE '\\' \
              OR EXISTS(SELECT 1 FROM music_track_artists mta WHERE mta.track_id = t.id AND lower(mta.name) LIKE {p_raw} ESCAPE '\\'))"
        ));
    }
    if let Some(ref want_b) = bucket_filter {
        if want_b == "#" {
            base_clauses.push(format!(
                "NOT (substr({bucket_col}, 1, 1) BETWEEN 'a' AND 'z')"
            ));
        } else {
            let pb = push_sql_param(
                &mut base_params,
                SqlValue::Text(want_b.to_ascii_lowercase()),
            );
            base_clauses.push(format!("substr({bucket_col}, 1, 1) = {pb}"));
        }
    }

    let mut from_a =
        String::from("FROM music_library_tracks lt JOIN music_tracks t ON t.id = lt.track_id");
    if need_album_join_a {
        from_a.push_str(" LEFT JOIN music_albums a ON a.id = t.album_id");
    }
    if need_user_for_filters || need_user_for_sort {
        from_a.push_str(
            " LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id",
        );
    }

    let mut playable_clauses = base_clauses.clone();
    if !allow_explicit {
        playable_clauses.push("t.explicit = 0".to_string());
    }

    let mut chosen_ids: Vec<String> = if shuffle {
        let sql = format!(
            "SELECT t.id {from_a} WHERE {}",
            playable_clauses.join(" AND ")
        );
        let mut all_ids: Vec<String> = stream_b.into_iter().map(|r| r.id).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(base_params.iter()), |r| {
            r.get::<_, String>(0)
        })?;
        for row in rows {
            all_ids.push(row?);
        }
        sample_random_track_ids(&mut all_ids, limit);
        all_ids
    } else {
        if !stream_b.is_empty() {
            stream_b.sort_by(|a, b| {
                cmp_key_tuple(&a.keys, &a.id, &b.keys, &b.id, &meta.dirs, meta.id_dir)
            });
            stream_b.truncate(limit);
        }
        let (exprs, id_expr) = song_sql_exprs(sort);
        let mut order_parts: Vec<String> = Vec::with_capacity(exprs.len() + 1);
        for (expr, &d) in exprs.iter().zip(meta.dirs.iter()) {
            let dir_kw = match d {
                SortDir::Asc => "ASC",
                SortDir::Desc => "DESC",
            };
            order_parts.push(format!("{expr} {dir_kw}"));
        }
        order_parts.push(format!(
            "{id_expr} {}",
            match meta.id_dir {
                SortDir::Asc => "ASC",
                SortDir::Desc => "DESC",
            }
        ));
        let mut ordered_params = base_params.clone();
        let p_lim = push_sql_param(&mut ordered_params, SqlValue::Integer(limit as i64));
        let select_cols = exprs.join(", ");
        let sql = format!(
            "SELECT {id_expr}, {select_cols} {from_a} WHERE {} ORDER BY {} LIMIT {p_lim}",
            playable_clauses.join(" AND "),
            order_parts.join(", "),
        );
        let mut stream_a: Vec<SongKeyRow> = Vec::new();
        {
            let mut stmt = conn.prepare(&sql)?;
            let rows = stmt.query_map(params_from_iter(ordered_params.iter()), |r| {
                let id: String = r.get(0)?;
                let mut keys = Vec::with_capacity(exprs.len());
                for i in 0..exprs.len() {
                    let raw = r.get_ref(i + 1)?;
                    let cv = match raw {
                        rusqlite::types::ValueRef::Integer(v) => CursorVal::Int(v),
                        rusqlite::types::ValueRef::Text(bytes) => {
                            CursorVal::Str(String::from_utf8_lossy(bytes).into_owned())
                        }
                        rusqlite::types::ValueRef::Null => CursorVal::Str(String::new()),
                        rusqlite::types::ValueRef::Real(f) => CursorVal::Int(f as i64),
                        rusqlite::types::ValueRef::Blob(_) => CursorVal::Str(String::new()),
                    };
                    keys.push(cv);
                }
                Ok(SongKeyRow { id, keys })
            })?;
            for row in rows {
                stream_a.push(row?);
            }
        }
        let mut merged_ids: Vec<String> = Vec::with_capacity(limit);
        let mut ia = 0usize;
        let mut ib = 0usize;
        while merged_ids.len() < limit {
            match (stream_a.get(ia), stream_b.get(ib)) {
                (Some(a), Some(b)) => {
                    if cmp_key_tuple(&a.keys, &a.id, &b.keys, &b.id, &meta.dirs, meta.id_dir)
                        != Ordering::Greater
                    {
                        merged_ids.push(a.id.clone());
                        ia += 1;
                    } else {
                        merged_ids.push(b.id.clone());
                        ib += 1;
                    }
                }
                (Some(a), None) => {
                    merged_ids.push(a.id.clone());
                    ia += 1;
                }
                (None, Some(b)) => {
                    merged_ids.push(b.id.clone());
                    ib += 1;
                }
                (None, None) => break,
            }
        }
        merged_ids
    };

    // If all matching playable songs were filtered out solely by `allow_explicit = false`,
    // return a single matching explicit track so the client displays its explicit-blocked notice.
    if chosen_ids.is_empty() && !allow_explicit {
        if let Some(eid) = explicit_fallback_id {
            chosen_ids.push(eid);
        } else {
            let mut exp_clauses = base_clauses;
            exp_clauses.push("t.explicit = 1".to_string());
            let sql = format!(
                "SELECT t.id {from_a} WHERE {} LIMIT 1",
                exp_clauses.join(" AND ")
            );
            if let Some(eid) = conn
                .query_row(&sql, params_from_iter(base_params.iter()), |r| {
                    r.get::<_, String>(0)
                })
                .optional()?
            {
                chosen_ids.push(eid);
            }
        }
    }

    hydrate_tracks_by_ids(conn, crypto, user_id, &chosen_ids)
}

async fn songs_queue_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<MusicLibrarySongsQueueQuery>,
) -> ApiResult<Json<Vec<MusicTrack>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let tracks = blocking(move || {
        let conn = db.conn()?;
        query_library_songs_queue(&conn, &crypto, &uid, &q)
    })
    .await?;
    Ok(Json(tracks))
}

// =============================================================================================
// GET /library/albums & /library/compilations
// =============================================================================================

struct AlbumRow {
    id: String,
    sort_title: String,
    sort_artist: String,
    year: Option<i64>,
    added_at: String,
    last_played_at: Option<String>,
    plays: i64,
    rating: Option<i64>,
    duration_ms: Option<i64>,
}

fn album_sort_meta(sort: MusicSort, dir: SortDir) -> (Vec<SortDir>, SortDir) {
    match sort {
        MusicSort::Title | MusicSort::Album => (vec![dir, dir], dir),
        MusicSort::Artist => (vec![dir, dir, dir, dir], dir),
        MusicSort::Year => (
            vec![SortDir::Asc, dir, SortDir::Asc, SortDir::Asc],
            SortDir::Asc,
        ),
        MusicSort::RecentlyAdded | MusicSort::Plays => (vec![dir], dir),
        MusicSort::RecentlyPlayed | MusicSort::Rating | MusicSort::Duration => {
            (vec![SortDir::Asc, dir], dir)
        }
    }
}

fn album_keys(row: &AlbumRow, sort: MusicSort) -> Vec<CursorVal> {
    match sort {
        MusicSort::Title | MusicSort::Album => vec![
            CursorVal::Int(alpha_flag(&row.sort_title)),
            CursorVal::Str(row.sort_title.clone()),
        ],
        MusicSort::Artist => vec![
            CursorVal::Int(alpha_flag(&row.sort_artist)),
            CursorVal::Str(row.sort_artist.clone()),
            CursorVal::Int(alpha_flag(&row.sort_title)),
            CursorVal::Str(row.sort_title.clone()),
        ],
        MusicSort::Year => vec![
            CursorVal::Int(i64::from(row.year.is_none())),
            CursorVal::Int(row.year.unwrap_or(0)),
            CursorVal::Int(alpha_flag(&row.sort_title)),
            CursorVal::Str(row.sort_title.clone()),
        ],
        MusicSort::RecentlyAdded => vec![CursorVal::Str(row.added_at.clone())],
        MusicSort::RecentlyPlayed => vec![
            CursorVal::Int(i64::from(row.last_played_at.is_none())),
            CursorVal::Str(row.last_played_at.clone().unwrap_or_default()),
        ],
        MusicSort::Plays => vec![CursorVal::Int(row.plays)],
        MusicSort::Rating => vec![
            CursorVal::Int(i64::from(row.rating.is_none())),
            CursorVal::Int(row.rating.unwrap_or(0)),
        ],
        MusicSort::Duration => vec![
            CursorVal::Int(i64::from(row.duration_ms.is_none())),
            CursorVal::Int(row.duration_ms.unwrap_or(0)),
        ],
    }
}

pub(crate) fn query_library_albums(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    q: &MusicLibraryQuery,
    compilations_only: bool,
) -> ApiResult<MusicLibraryPage<MusicAlbumSummary>> {
    let view = if compilations_only {
        "compilations"
    } else {
        "albums"
    };
    let sort = q
        .sort
        .as_deref()
        .map(MusicSort::parse)
        .unwrap_or(MusicSort::Title);
    let dir = q.dir.as_deref().map(SortDir::parse).unwrap_or(SortDir::Asc);
    let limit = parse_limit(q.limit);
    let fav_only = parse_favorite_filter(q.favorite.as_deref());
    let genre_filter = q
        .genre
        .as_deref()
        .map(|s| clean_text(s, MAX_GENRE_CHARS))
        .filter(|s| !s.is_empty());
    let bucket_filter = parse_bucket_filter(q.bucket.as_deref())?;
    let search_q = parse_search_query(q.q.as_deref());

    let (dirs, id_dir) = album_sort_meta(sort, dir);
    let cursor = match q.cursor.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => Some(decode_cursor(raw, view, sort, dir, dirs.len())?),
        None => None,
    };

    let mut params = vec![SqlValue::Text(user_id.to_string())];
    let mut clauses = vec!["la.user_id = ?1".to_string()];
    if compilations_only {
        clauses.push("(a.is_compilation = 1 OR a.kind = 'compilation')".to_string());
    }
    if fav_only {
        clauses.push(
            "EXISTS(SELECT 1 FROM music_entity_user eu WHERE eu.user_id = ?1 AND eu.kind = 'album' AND eu.id = a.id AND eu.favorite = 1)"
                .to_string(),
        );
    }
    if let Some(ref g) = genre_filter {
        let g_lower = g.to_ascii_lowercase();
        if g_lower == "other" {
            clauses.push(
                "EXISTS(SELECT 1 FROM music_library_tracks lt JOIN music_tracks t ON t.id = lt.track_id \
                 LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id \
                 WHERE lt.user_id = ?1 \
                   AND (t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id)) \
                   AND (NULLIF(trim(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, '')), '') IS NULL \
                        OR lower(trim(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, ''))) = 'other'))"
                    .to_string(),
            );
        } else {
            let pg = push_sql_param(&mut params, SqlValue::Text(g_lower));
            clauses.push(format!(
                "EXISTS(SELECT 1 FROM music_library_tracks lt JOIN music_tracks t ON t.id = lt.track_id \
                 LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id \
                 WHERE lt.user_id = ?1 \
                   AND (t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id)) \
                   AND lower(trim(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, ''))) = {pg})"
            ));
        }
    }
    if let Some(ref needle_raw) = search_q {
        let folded = music_sort_key(needle_raw);
        let raw_lower = needle_raw.to_ascii_lowercase();
        let p_fold = push_sql_param(
            &mut params,
            SqlValue::Text(format!("%{}%", escape_like(&folded))),
        );
        let p_raw = push_sql_param(
            &mut params,
            SqlValue::Text(format!("%{}%", escape_like(&raw_lower))),
        );
        clauses.push(format!(
            "(a.sort_title LIKE {p_fold} ESCAPE '\\' \
              OR a.sort_artist LIKE {p_fold} ESCAPE '\\' \
              OR lower(a.title) LIKE {p_raw} ESCAPE '\\' \
              OR lower(a.primary_artist) LIKE {p_raw} ESCAPE '\\')"
        ));
    }

    let sql = format!(
        "SELECT a.id, a.sort_title, a.sort_artist, a.year, la.added_at,
                (SELECT MAX(u.last_played_at) FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id
                 WHERE lt.user_id = ?1 AND (t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id))),
                COALESCE((SELECT SUM(u.play_count) FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id
                 WHERE lt.user_id = ?1 AND (t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id))), 0),
                (SELECT MAX(u.rating) FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id
                 WHERE lt.user_id = ?1 AND (t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id))),
                (SELECT SUM(t.duration_ms) FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 WHERE lt.user_id = ?1 AND (t.album_id = a.id OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id)))
         FROM music_library_albums la
         JOIN music_albums a ON a.id = la.album_id
         WHERE {}",
        clauses.join(" AND ")
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params.iter()), |r| {
        Ok(AlbumRow {
            id: r.get(0)?,
            sort_title: r.get(1)?,
            sort_artist: r.get(2)?,
            year: r.get(3)?,
            added_at: r.get(4)?,
            last_played_at: r.get(5)?,
            plays: r.get(6)?,
            rating: r.get(7)?,
            duration_ms: r.get(8)?,
        })
    })?;

    let mut bucket_counts: HashMap<String, u32> = HashMap::new();
    let mut keyed: Vec<(String, Vec<CursorVal>)> = Vec::new();
    for row in rows {
        let row = row?;
        let bucket = match sort {
            MusicSort::Artist => music_sort_bucket(&row.sort_artist),
            _ => music_sort_bucket(&row.sort_title),
        };
        *bucket_counts.entry(bucket.to_string()).or_insert(0) += 1;
        if let Some(ref want_b) = bucket_filter {
            if bucket != want_b.as_str() {
                continue;
            }
        }
        let keys = album_keys(&row, sort);
        if let Some(ref cur) = cursor {
            if cmp_key_tuple(&keys, &row.id, &cur.k, &cur.id, &dirs, id_dir) != Ordering::Greater {
                continue;
            }
        }
        keyed.push((row.id, keys));
    }

    keyed.sort_by(|a, b| cmp_key_tuple(&a.1, &a.0, &b.1, &b.0, &dirs, id_dir));
    let has_more = keyed.len() > limit;
    if has_more {
        keyed.truncate(limit);
    }

    let next_cursor = if has_more {
        keyed.last().map(|(id, keys)| {
            encode_cursor(&LibraryCursor {
                v: 1,
                view: view.to_string(),
                sort: sort.as_str().to_string(),
                dir: dir.as_str().to_string(),
                k: keys.clone(),
                id: id.clone(),
            })
        })
    } else {
        None
    }
    .transpose()?;

    let total: u64 = match bucket_filter.as_deref() {
        Some(b) => u64::from(*bucket_counts.get(b).unwrap_or(&0)),
        None => bucket_counts.values().map(|&v| u64::from(v)).sum(),
    };
    let ids: Vec<String> = keyed.into_iter().map(|(id, _)| id).collect();
    let items = load_album_summaries_by_ids(conn, crypto, user_id, &ids)?;

    Ok(MusicLibraryPage {
        items,
        total,
        buckets: ordered_buckets_vec(&bucket_counts),
        next_cursor,
    })
}

async fn albums_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<MusicLibraryQuery>,
) -> ApiResult<Json<MusicLibraryPage<MusicAlbumSummary>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || {
        let conn = db.conn()?;
        query_library_albums(&conn, &crypto, &uid, &q, false)
    })
    .await?;
    Ok(Json(page))
}

async fn compilations_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<MusicLibraryQuery>,
) -> ApiResult<Json<MusicLibraryPage<MusicAlbumSummary>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || {
        let conn = db.conn()?;
        query_library_albums(&conn, &crypto, &uid, &q, true)
    })
    .await?;
    Ok(Json(page))
}

// =============================================================================================
// GET /library/artists (Apple Music rule: compilations stay out of Artists)
// =============================================================================================

struct ArtistRow {
    id: String,
    sort_name: String,
    added_at: String,
    last_played_at: Option<String>,
    plays: i64,
    rating: Option<i64>,
    duration_ms: Option<i64>,
    year: Option<i64>,
}

fn artist_sort_meta(sort: MusicSort, dir: SortDir) -> (Vec<SortDir>, SortDir) {
    match sort {
        MusicSort::Title | MusicSort::Artist | MusicSort::Album => (vec![dir, dir], dir),
        MusicSort::RecentlyAdded | MusicSort::Plays => (vec![dir], dir),
        MusicSort::RecentlyPlayed | MusicSort::Rating | MusicSort::Duration | MusicSort::Year => {
            (vec![SortDir::Asc, dir], dir)
        }
    }
}

fn artist_keys(row: &ArtistRow, sort: MusicSort) -> Vec<CursorVal> {
    match sort {
        MusicSort::Title | MusicSort::Artist | MusicSort::Album => vec![
            CursorVal::Int(alpha_flag(&row.sort_name)),
            CursorVal::Str(row.sort_name.clone()),
        ],
        MusicSort::RecentlyAdded => vec![CursorVal::Str(row.added_at.clone())],
        MusicSort::RecentlyPlayed => vec![
            CursorVal::Int(i64::from(row.last_played_at.is_none())),
            CursorVal::Str(row.last_played_at.clone().unwrap_or_default()),
        ],
        MusicSort::Plays => vec![CursorVal::Int(row.plays)],
        MusicSort::Rating => vec![
            CursorVal::Int(i64::from(row.rating.is_none())),
            CursorVal::Int(row.rating.unwrap_or(0)),
        ],
        MusicSort::Duration => vec![
            CursorVal::Int(i64::from(row.duration_ms.is_none())),
            CursorVal::Int(row.duration_ms.unwrap_or(0)),
        ],
        MusicSort::Year => vec![
            CursorVal::Int(i64::from(row.year.is_none())),
            CursorVal::Int(row.year.unwrap_or(0)),
        ],
    }
}

pub(crate) fn query_library_artists(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    q: &MusicLibraryQuery,
) -> ApiResult<MusicLibraryPage<MusicArtistSummary>> {
    let sort = q
        .sort
        .as_deref()
        .map(MusicSort::parse)
        .unwrap_or(MusicSort::Title);
    let dir = q.dir.as_deref().map(SortDir::parse).unwrap_or(SortDir::Asc);
    let limit = parse_limit(q.limit);
    let fav_only = parse_favorite_filter(q.favorite.as_deref());
    let genre_filter = q
        .genre
        .as_deref()
        .map(|s| clean_text(s, MAX_GENRE_CHARS))
        .filter(|s| !s.is_empty());
    let bucket_filter = parse_bucket_filter(q.bucket.as_deref())?;
    let search_q = parse_search_query(q.q.as_deref());

    let (dirs, id_dir) = artist_sort_meta(sort, dir);
    let cursor = match q.cursor.as_deref().filter(|s| !s.is_empty()) {
        Some(raw) => Some(decode_cursor(raw, "artists", sort, dir, dirs.len())?),
        None => None,
    };

    let mut params = vec![SqlValue::Text(user_id.to_string())];
    // Compilations stay out of Artists: exclude Various Artists and any artist whose library
    // presence comes solely from compilation tracks.
    let mut clauses = vec![
        "la.user_id = ?1".to_string(),
        "ar.id <> 'art_various'".to_string(),
        "lower(trim(ar.name)) <> 'various artists'".to_string(),
        "NOT (
             EXISTS(
                 SELECT 1 FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 JOIN music_track_artists mta ON mta.track_id = t.id
                 JOIN music_albums a ON a.id = t.album_id
                 WHERE lt.user_id = la.user_id AND mta.artist_id = ar.id
                   AND (a.is_compilation = 1 OR a.kind = 'compilation')
             )
             AND NOT EXISTS(
                 SELECT 1 FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 JOIN music_track_artists mta ON mta.track_id = t.id
                 LEFT JOIN music_albums a ON a.id = t.album_id
                 WHERE lt.user_id = la.user_id AND mta.artist_id = ar.id
                   AND (
                       a.id IS NULL
                       OR (a.is_compilation = 0 AND a.kind <> 'compilation')
                       OR EXISTS(
                           SELECT 1 FROM music_library_albums la2
                           JOIN music_albums a2 ON a2.id = la2.album_id
                           JOIN music_album_tracks mat2 ON mat2.album_id = a2.id
                           WHERE la2.user_id = la.user_id AND mat2.track_id = t.id
                             AND a2.is_compilation = 0 AND a2.kind <> 'compilation'
                       )
                   )
             )
         )"
        .to_string(),
    ];

    if fav_only {
        clauses.push(
            "EXISTS(SELECT 1 FROM music_entity_user eu WHERE eu.user_id = ?1 AND eu.kind = 'artist' AND eu.id = ar.id AND eu.favorite = 1)"
                .to_string(),
        );
    }
    if let Some(ref g) = genre_filter {
        let pg = push_sql_param(&mut params, SqlValue::Text(g.to_ascii_lowercase()));
        clauses.push(format!(
            "EXISTS(SELECT 1 FROM music_library_tracks lt JOIN music_tracks t ON t.id = lt.track_id \
             JOIN music_track_artists mta ON mta.track_id = t.id \
             LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id \
             WHERE lt.user_id = ?1 AND mta.artist_id = ar.id \
             AND lower(trim(COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, ''))) = {pg})"
        ));
    }
    if let Some(ref needle_raw) = search_q {
        let folded = music_sort_key(needle_raw);
        let raw_lower = needle_raw.to_ascii_lowercase();
        let p_fold = push_sql_param(
            &mut params,
            SqlValue::Text(format!("%{}%", escape_like(&folded))),
        );
        let p_raw = push_sql_param(
            &mut params,
            SqlValue::Text(format!("%{}%", escape_like(&raw_lower))),
        );
        clauses.push(format!(
            "(ar.sort_name LIKE {p_fold} ESCAPE '\\' OR lower(ar.name) LIKE {p_raw} ESCAPE '\\')"
        ));
    }

    let sql = format!(
        "SELECT ar.id, ar.sort_name, la.added_at,
                (SELECT MAX(u.last_played_at) FROM music_library_tracks lt
                 JOIN music_track_artists mta ON mta.track_id = lt.track_id
                 JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = lt.track_id
                 WHERE lt.user_id = ?1 AND mta.artist_id = ar.id),
                COALESCE((SELECT SUM(u.play_count) FROM music_library_tracks lt
                 JOIN music_track_artists mta ON mta.track_id = lt.track_id
                 JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = lt.track_id
                 WHERE lt.user_id = ?1 AND mta.artist_id = ar.id), 0),
                (SELECT MAX(u.rating) FROM music_library_tracks lt
                 JOIN music_track_artists mta ON mta.track_id = lt.track_id
                 JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = lt.track_id
                 WHERE lt.user_id = ?1 AND mta.artist_id = ar.id),
                (SELECT SUM(t.duration_ms) FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 JOIN music_track_artists mta ON mta.track_id = t.id
                 WHERE lt.user_id = ?1 AND mta.artist_id = ar.id),
                (SELECT MAX(COALESCE(u.year_override, t.year)) FROM music_library_tracks lt
                 JOIN music_tracks t ON t.id = lt.track_id
                 JOIN music_track_artists mta ON mta.track_id = t.id
                 LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id
                 WHERE lt.user_id = ?1 AND mta.artist_id = ar.id)
         FROM music_library_artists la
         JOIN music_artists ar ON ar.id = la.artist_id
         WHERE {}",
        clauses.join(" AND ")
    );

    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params_from_iter(params.iter()), |r| {
        Ok(ArtistRow {
            id: r.get(0)?,
            sort_name: r.get(1)?,
            added_at: r.get(2)?,
            last_played_at: r.get(3)?,
            plays: r.get(4)?,
            rating: r.get(5)?,
            duration_ms: r.get(6)?,
            year: r.get(7)?,
        })
    })?;

    let mut bucket_counts: HashMap<String, u32> = HashMap::new();
    let mut keyed: Vec<(String, Vec<CursorVal>)> = Vec::new();
    for row in rows {
        let row = row?;
        let bucket = music_sort_bucket(&row.sort_name);
        *bucket_counts.entry(bucket.to_string()).or_insert(0) += 1;
        if let Some(ref want_b) = bucket_filter {
            if bucket != want_b.as_str() {
                continue;
            }
        }
        let keys = artist_keys(&row, sort);
        if let Some(ref cur) = cursor {
            if cmp_key_tuple(&keys, &row.id, &cur.k, &cur.id, &dirs, id_dir) != Ordering::Greater {
                continue;
            }
        }
        keyed.push((row.id, keys));
    }

    keyed.sort_by(|a, b| cmp_key_tuple(&a.1, &a.0, &b.1, &b.0, &dirs, id_dir));
    let has_more = keyed.len() > limit;
    if has_more {
        keyed.truncate(limit);
    }

    let next_cursor = if has_more {
        keyed.last().map(|(id, keys)| {
            encode_cursor(&LibraryCursor {
                v: 1,
                view: "artists".to_string(),
                sort: sort.as_str().to_string(),
                dir: dir.as_str().to_string(),
                k: keys.clone(),
                id: id.clone(),
            })
        })
    } else {
        None
    }
    .transpose()?;

    let total: u64 = match bucket_filter.as_deref() {
        Some(b) => u64::from(*bucket_counts.get(b).unwrap_or(&0)),
        None => bucket_counts.values().map(|&v| u64::from(v)).sum(),
    };
    let ids: Vec<String> = keyed.into_iter().map(|(id, _)| id).collect();
    let items = load_artist_summaries_by_ids(conn, crypto, user_id, &ids)?;

    Ok(MusicLibraryPage {
        items,
        total,
        buckets: ordered_buckets_vec(&bucket_counts),
        next_cursor,
    })
}

async fn artists_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<MusicLibraryQuery>,
) -> ApiResult<Json<MusicLibraryPage<MusicArtistSummary>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || {
        let conn = db.conn()?;
        query_library_artists(&conn, &crypto, &uid, &q)
    })
    .await?;
    Ok(Json(page))
}

// =============================================================================================
// GET /library/genres & /library/composers
// =============================================================================================

async fn genres_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<MusicLibraryQuery>,
) -> ApiResult<Json<MusicLibraryPage<MusicGenreSummary>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || -> ApiResult<_> {
        let conn = db.conn()?;
        let sort = q
            .sort
            .as_deref()
            .map(MusicSort::parse)
            .unwrap_or(MusicSort::Title);
        let dir = q
            .dir
            .as_deref()
            .map(SortDir::parse)
            .unwrap_or(SortDir::Asc);
        let limit = parse_limit(q.limit);
        let fav_only = parse_favorite_filter(q.favorite.as_deref());
        let bucket_filter = parse_bucket_filter(q.bucket.as_deref())?;
        let search_q = parse_search_query(q.q.as_deref());
        let dirs = match sort {
            MusicSort::Plays => vec![dir],
            _ => vec![dir, dir],
        };
        let cursor = match q.cursor.as_deref().filter(|s| !s.is_empty()) {
            Some(raw) => Some(decode_cursor(raw, "genres", sort, dir, dirs.len())?),
            None => None,
        };

        let fav_clause = if fav_only {
            " AND COALESCE(u.favorite, 0) = 1"
        } else {
            ""
        };
        let sql = format!(
            "SELECT COALESCE(NULLIF(trim(u.genre_override), ''), NULLIF(trim(t.genre), ''), 'Other') AS genre_name,
                    COUNT(*) AS track_cnt,
                    COUNT(DISTINCT t.album_id) AS album_cnt,
                    MIN(COALESCE(t.art_url, a.art_url)) AS sample_art,
                    COALESCE(SUM(u.play_count), 0) AS plays
             {SONG_BASE_FROM}
             WHERE lt.user_id = ?1{fav_clause}
             GROUP BY lower(genre_name)"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![&uid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, i64>(4)?,
            ))
        })?;

        let needle_folded = search_q.as_deref().map(music_sort_key);
        let needle_raw = search_q.as_deref().map(str::to_ascii_lowercase);
        let mut bucket_counts: HashMap<String, u32> = HashMap::new();
        let mut keyed: Vec<(MusicGenreSummary, Vec<CursorVal>, String)> = Vec::new();

        for row in rows {
            let (name, track_cnt, album_cnt, sample_art, plays) = row?;
            let sk = music_sort_key(&name);
            if let (Some(ref nf), Some(ref nr)) = (&needle_folded, &needle_raw) {
                if !sk.contains(nf.as_str()) && !name.to_ascii_lowercase().contains(nr.as_str()) {
                    continue;
                }
            }
            let bucket = music_sort_bucket(&sk);
            *bucket_counts.entry(bucket.to_string()).or_insert(0) += 1;
            if let Some(ref want_b) = bucket_filter {
                if bucket != want_b.as_str() {
                    continue;
                }
            }
            let keys = match sort {
                MusicSort::Plays => vec![CursorVal::Int(plays)],
                _ => vec![CursorVal::Int(alpha_flag(&sk)), CursorVal::Str(sk)],
            };
            let id_key = name.to_ascii_lowercase();
            if let Some(ref cur) = cursor {
                if cmp_key_tuple(&keys, &id_key, &cur.k, &cur.id, &dirs, dir) != Ordering::Greater {
                    continue;
                }
            }
            keyed.push((
                MusicGenreSummary {
                    name,
                    track_count: track_cnt.max(0) as u32,
                    album_count: album_cnt.max(0) as u32,
                    art: build_music_art(&crypto, sample_art.as_deref()),
                },
                keys,
                id_key,
            ));
        }

        keyed.sort_by(|a, b| cmp_key_tuple(&a.1, &a.2, &b.1, &b.2, &dirs, dir));
        let has_more = keyed.len() > limit;
        if has_more {
            keyed.truncate(limit);
        }
        let next_cursor = if has_more {
            keyed.last().map(|(_, keys, id_key)| {
                encode_cursor(&LibraryCursor {
                    v: 1,
                    view: "genres".to_string(),
                    sort: sort.as_str().to_string(),
                    dir: dir.as_str().to_string(),
                    k: keys.clone(),
                    id: id_key.clone(),
                })
            })
        } else {
            None
        }
        .transpose()?;

        let total: u64 = match bucket_filter.as_deref() {
            Some(b) => u64::from(*bucket_counts.get(b).unwrap_or(&0)),
            None => bucket_counts.values().map(|&v| u64::from(v)).sum(),
        };
        Ok(MusicLibraryPage {
            items: keyed.into_iter().map(|(item, _, _)| item).collect(),
            total,
            buckets: ordered_buckets_vec(&bucket_counts),
            next_cursor,
        })
    })
    .await?;
    Ok(Json(page))
}

async fn composers_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<MusicLibraryQuery>,
) -> ApiResult<Json<MusicLibraryPage<MusicComposerSummary>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || -> ApiResult<_> {
        let conn = db.conn()?;
        let sort = q
            .sort
            .as_deref()
            .map(MusicSort::parse)
            .unwrap_or(MusicSort::Title);
        let dir = q
            .dir
            .as_deref()
            .map(SortDir::parse)
            .unwrap_or(SortDir::Asc);
        let limit = parse_limit(q.limit);
        let fav_only = parse_favorite_filter(q.favorite.as_deref());
        let bucket_filter = parse_bucket_filter(q.bucket.as_deref())?;
        let search_q = parse_search_query(q.q.as_deref());
        let dirs = match sort {
            MusicSort::Plays => vec![dir],
            _ => vec![dir, dir],
        };
        let cursor = match q.cursor.as_deref().filter(|s| !s.is_empty()) {
            Some(raw) => Some(decode_cursor(raw, "composers", sort, dir, dirs.len())?),
            None => None,
        };

        let fav_clause = if fav_only {
            " AND COALESCE(u.favorite, 0) = 1"
        } else {
            ""
        };
        let sql = format!(
            "SELECT COALESCE(NULLIF(trim(u.composer_override), ''), NULLIF(trim(t.composer), '')) AS comp_name,
                    COUNT(*) AS track_cnt,
                    MIN(COALESCE(t.art_url, a.art_url)) AS sample_art,
                    COALESCE(SUM(u.play_count), 0) AS plays
             {SONG_BASE_FROM}
             WHERE lt.user_id = ?1{fav_clause}
               AND COALESCE(NULLIF(trim(u.composer_override), ''), NULLIF(trim(t.composer), '')) IS NOT NULL
             GROUP BY lower(comp_name)"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(params![&uid], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;

        let needle_folded = search_q.as_deref().map(music_sort_key);
        let needle_raw = search_q.as_deref().map(str::to_ascii_lowercase);
        let mut bucket_counts: HashMap<String, u32> = HashMap::new();
        let mut keyed: Vec<(MusicComposerSummary, Vec<CursorVal>, String)> = Vec::new();

        for row in rows {
            let (name, track_cnt, sample_art, plays) = row?;
            let sk = music_sort_key(&name);
            if let (Some(ref nf), Some(ref nr)) = (&needle_folded, &needle_raw) {
                if !sk.contains(nf.as_str()) && !name.to_ascii_lowercase().contains(nr.as_str()) {
                    continue;
                }
            }
            let bucket = music_sort_bucket(&sk);
            *bucket_counts.entry(bucket.to_string()).or_insert(0) += 1;
            if let Some(ref want_b) = bucket_filter {
                if bucket != want_b.as_str() {
                    continue;
                }
            }
            let keys = match sort {
                MusicSort::Plays => vec![CursorVal::Int(plays)],
                _ => vec![CursorVal::Int(alpha_flag(&sk)), CursorVal::Str(sk)],
            };
            let id_key = name.to_ascii_lowercase();
            if let Some(ref cur) = cursor {
                if cmp_key_tuple(&keys, &id_key, &cur.k, &cur.id, &dirs, dir) != Ordering::Greater {
                    continue;
                }
            }
            keyed.push((
                MusicComposerSummary {
                    name,
                    track_count: track_cnt.max(0) as u32,
                    art: build_music_art(&crypto, sample_art.as_deref()),
                },
                keys,
                id_key,
            ));
        }

        keyed.sort_by(|a, b| cmp_key_tuple(&a.1, &a.2, &b.1, &b.2, &dirs, dir));
        let has_more = keyed.len() > limit;
        if has_more {
            keyed.truncate(limit);
        }
        let next_cursor = if has_more {
            keyed.last().map(|(_, keys, id_key)| {
                encode_cursor(&LibraryCursor {
                    v: 1,
                    view: "composers".to_string(),
                    sort: sort.as_str().to_string(),
                    dir: dir.as_str().to_string(),
                    k: keys.clone(),
                    id: id_key.clone(),
                })
            })
        } else {
            None
        }
        .transpose()?;

        let total: u64 = match bucket_filter.as_deref() {
            Some(b) => u64::from(*bucket_counts.get(b).unwrap_or(&0)),
            None => bucket_counts.values().map(|&v| u64::from(v)).sum(),
        };
        Ok(MusicLibraryPage {
            items: keyed.into_iter().map(|(item, _, _)| item).collect(),
            total,
            buckets: ordered_buckets_vec(&bucket_counts),
            next_cursor,
        })
    })
    .await?;
    Ok(Json(page))
}

// =============================================================================================
// GET /library/recent & /library/search & /library/albums/{id} & /library/artists/{id}
// =============================================================================================

async fn recent_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(rq): Query<RecentQuery>,
) -> ApiResult<Json<MusicShelfPage>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let cap = rq.limit.unwrap_or(24).clamp(1, 100);
    let page = blocking(move || -> ApiResult<_> {
        let conn = db.conn()?;
        let albums = query_library_albums(
            &conn,
            &crypto,
            &uid,
            &MusicLibraryQuery {
                sort: Some("recently_added".to_string()),
                dir: Some("desc".to_string()),
                limit: Some(cap),
                ..Default::default()
            },
            false,
        )?;
        let songs = query_library_songs(
            &conn,
            &crypto,
            &uid,
            &MusicLibraryQuery {
                sort: Some("recently_added".to_string()),
                dir: Some("desc".to_string()),
                limit: Some(cap),
                ..Default::default()
            },
        )?;
        let mut shelves = vec![
            MusicShelf {
                id: "lib_recent_albums".to_string(),
                title: "Recently Added Albums".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SquareGrid,
                items: albums.items.into_iter().map(MusicItem::Album).collect(),
                see_all: None,
            },
            MusicShelf {
                id: "lib_recent_songs".to_string(),
                title: "Recently Added Songs".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SongRows,
                items: songs.items.into_iter().map(MusicItem::Track).collect(),
                see_all: None,
            },
        ];
        let playlists = list_playlists_for_user(&conn, &crypto, &uid)?;
        let user_pls: Vec<MusicItem> = playlists
            .into_iter()
            .filter(|p| p.id != "favorites")
            .take(cap as usize)
            .map(MusicItem::Playlist)
            .collect();
        if !user_pls.is_empty() {
            shelves.push(MusicShelf {
                id: "lib_recent_playlists".to_string(),
                title: "Recently Updated Playlists".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Cards,
                items: user_pls,
                see_all: None,
            });
        }
        Ok(MusicShelfPage {
            title: Some("Recently Added".to_string()),
            shelves,
            next_cursor: None,
        })
    })
    .await?;
    Ok(Json(page))
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Query(q): Query<LibrarySearchQuery>,
) -> ApiResult<Json<MusicLibrarySearchResponse>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let needle = clean_text(q.q.as_deref().unwrap_or(""), MAX_QUERY_CHARS);
    let resp = blocking(move || -> ApiResult<_> {
        let conn = db.conn()?;
        let songs_q = MusicLibraryQuery {
            q: (!needle.is_empty()).then(|| needle.clone()),
            limit: Some(50),
            ..Default::default()
        };
        let other_q = MusicLibraryQuery {
            q: (!needle.is_empty()).then(|| needle.clone()),
            limit: Some(25),
            ..Default::default()
        };
        let songs = query_library_songs(&conn, &crypto, &uid, &songs_q)?.items;
        let albums = query_library_albums(&conn, &crypto, &uid, &other_q, false)?.items;
        let artists = query_library_artists(&conn, &crypto, &uid, &other_q)?.items;

        let needle_folded = music_sort_key(&needle);
        let needle_raw = needle.to_ascii_lowercase();
        let playlists = list_playlists_for_user(&conn, &crypto, &uid)?
            .into_iter()
            .filter(|p| {
                needle.is_empty()
                    || music_sort_key(&p.title).contains(&needle_folded)
                    || p.title.to_ascii_lowercase().contains(&needle_raw)
                    || p.description.to_ascii_lowercase().contains(&needle_raw)
            })
            .take(25)
            .collect();

        Ok(MusicLibrarySearchResponse {
            query: needle,
            songs,
            albums,
            artists,
            playlists,
        })
    })
    .await?;
    Ok(Json(resp))
}

pub(crate) fn load_library_album_page(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    album_id: &str,
) -> ApiResult<MusicAlbumPage> {
    if !is_valid_music_entity_id(album_id) {
        return Err(ApiError::BadRequest("Invalid album id".into()));
    }
    let audio_playlist_id: Option<String> = conn
        .query_row(
            "SELECT audio_playlist_id FROM music_albums WHERE id = ?1",
            params![album_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();

    let in_library_albums: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM music_library_albums WHERE user_id = ?1 AND album_id = ?2)",
        params![user_id, album_id],
        |r| r.get(0),
    )?;
    if !in_library_albums {
        return Err(ApiError::NotFound("Album not found in your library".into()));
    }
    let album_list = load_album_summaries_by_ids(conn, crypto, user_id, &[album_id.to_string()])?;
    let album = album_list
        .into_iter()
        .next()
        .ok_or_else(|| ApiError::NotFound("Album not found in your library".into()))?;

    struct AlbumTrackEntry {
        track_id: String,
        has_mat: bool,
        mat_disc_no: Option<u16>,
        mat_track_no: Option<u16>,
        primary_album_matches: bool,
        has_album_override: bool,
        has_disc_override: bool,
        has_track_override: bool,
    }

    let mut stmt = conn.prepare(
        "SELECT t.id, mat.album_id IS NOT NULL, mat.disc_no, mat.track_no,
                t.album_id = ?2,
                NULLIF(trim(COALESCE(u.album_override, '')), '') IS NOT NULL,
                u.disc_no_override IS NOT NULL,
                u.track_no_override IS NOT NULL
         FROM music_library_tracks lt
         JOIN music_tracks t ON t.id = lt.track_id
         LEFT JOIN music_album_tracks mat ON mat.album_id = ?2 AND mat.track_id = t.id
         LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id
         WHERE lt.user_id = ?1 AND (mat.album_id IS NOT NULL OR t.album_id = ?2)
         ORDER BY COALESCE(u.disc_no_override, CASE WHEN mat.album_id IS NOT NULL THEN mat.disc_no ELSE t.disc_no END, 1) ASC,
                  COALESCE(u.track_no_override, CASE WHEN mat.album_id IS NOT NULL THEN mat.track_no ELSE t.track_no END, 999999) ASC,
                  t.sort_title ASC, t.id ASC",
    )?;
    let entries: Vec<AlbumTrackEntry> = stmt
        .query_map(params![user_id, album_id], |r| {
            Ok(AlbumTrackEntry {
                track_id: r.get(0)?,
                has_mat: r.get::<_, i64>(1)? != 0,
                mat_disc_no: r
                    .get::<_, Option<i64>>(2)?
                    .and_then(|v| u16::try_from(v).ok()),
                mat_track_no: r
                    .get::<_, Option<i64>>(3)?
                    .and_then(|v| u16::try_from(v).ok()),
                primary_album_matches: r.get::<_, Option<i64>>(4)?.unwrap_or(0) != 0,
                has_album_override: r.get::<_, i64>(5)? != 0,
                has_disc_override: r.get::<_, i64>(6)? != 0,
                has_track_override: r.get::<_, i64>(7)? != 0,
            })
        })?
        .collect::<Result<Vec<_>, _>>()?;
    let track_ids: Vec<String> = entries.iter().map(|e| e.track_id.clone()).collect();
    let entry_by_id: HashMap<&str, &AlbumTrackEntry> =
        entries.iter().map(|e| (e.track_id.as_str(), e)).collect();
    let mut tracks = hydrate_tracks_by_ids(conn, crypto, user_id, &track_ids)?;
    for trk in &mut tracks {
        if let Some(entry) = entry_by_id.get(trk.track_ref.as_str()) {
            if !entry.has_album_override {
                trk.album = Some(MusicAlbumRef {
                    id: Some(album.id.clone()),
                    name: album.title.clone(),
                });
            }
            if !entry.has_disc_override
                && entry.has_mat
                && (entry.mat_disc_no.is_some() || !entry.primary_album_matches)
            {
                trk.disc_no = entry.mat_disc_no;
            }
            if !entry.has_track_override
                && entry.has_mat
                && (entry.mat_track_no.is_some() || !entry.primary_album_matches)
            {
                trk.track_no = entry.mat_track_no;
            }
        }
    }
    tracks.sort_by(cmp_album_track_order);

    let duration_ms: u64 = tracks.iter().filter_map(|t| t.duration_ms).sum();
    let total_known = album.track_count.unwrap_or(tracks.len() as u32) as usize;
    let complete_available = total_known > tracks.len();

    let more_ids: Vec<String> = if let Some(primary_artist_id) =
        album.artists.first().and_then(|a| a.id.as_deref())
    {
        if primary_artist_id != "art_various" {
            let mut mstmt = conn.prepare(
                    "SELECT DISTINCT la.album_id
                 FROM music_library_albums la
                 JOIN music_albums a ON a.id = la.album_id
                 JOIN music_tracks t ON t.album_id = a.id
                     OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id)
                 JOIN music_track_artists mta ON mta.track_id = t.id
                 WHERE la.user_id = ?1 AND la.album_id <> ?2 AND mta.artist_id = ?3
                 ORDER BY a.year DESC, a.sort_title ASC
                 LIMIT 12",
                )?;
            let out = mstmt
                .query_map(params![user_id, album_id, primary_artist_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            out
        } else {
            Vec::new()
        }
    } else {
        Vec::new()
    };
    let more_by_artist = load_album_summaries_by_ids(conn, crypto, user_id, &more_ids)?;

    Ok(MusicAlbumPage {
        album,
        tracks,
        description: None,
        duration_ms: Some(duration_ms),
        audio_playlist_id,
        other_versions: Vec::new(),
        more_by_artist,
        complete_available,
    })
}

async fn album_detail_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<MusicAlbumPage>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || {
        let conn = db.conn()?;
        load_library_album_page(&conn, &crypto, &uid, &id)
    })
    .await?;
    Ok(Json(page))
}

async fn artist_detail_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<MusicArtistPage>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid artist id".into()));
    }
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || -> ApiResult<_> {
        let conn = db.conn()?;
        let artists =
            load_artist_summaries_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&id))?;
        let artist = artists
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::NotFound("Artist not found in your library".into()))?;

        // Every library song by this artist, compilations included; the count in the artist list matches.
        let mut tstmt = conn.prepare(
            "SELECT DISTINCT lt.track_id
             FROM music_library_tracks lt
             JOIN music_tracks t ON t.id = lt.track_id
             JOIN music_track_artists mta ON mta.track_id = t.id
             LEFT JOIN music_albums a ON a.id = t.album_id
             LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id
             WHERE lt.user_id = ?1 AND mta.artist_id = ?2
             ORDER BY COALESCE(a.year, 0) DESC, COALESCE(a.sort_title, '') ASC,
                      COALESCE(u.disc_no_override, t.disc_no, 1) ASC,
                      COALESCE(u.track_no_override, t.track_no, 999999) ASC,
                      t.sort_title ASC",
        )?;
        let track_ids: Vec<String> = tstmt
            .query_map(params![&uid, &id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;

        if !artist.in_library && track_ids.is_empty() {
            return Err(ApiError::NotFound(
                "Artist not found in your library".into(),
            ));
        }

        let tracks = hydrate_tracks_by_ids(&conn, &crypto, &uid, &track_ids)?;

        let mut astmt = conn.prepare(
            "SELECT DISTINCT la.album_id
             FROM music_library_albums la
             JOIN music_albums a ON a.id = la.album_id
             JOIN music_tracks t ON t.album_id = a.id
                 OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id)
             JOIN music_track_artists mta ON mta.track_id = t.id
             WHERE la.user_id = ?1 AND mta.artist_id = ?2
               AND a.is_compilation = 0 AND a.kind <> 'compilation'
             ORDER BY COALESCE(a.year, 0) DESC, a.sort_title ASC",
        )?;
        let album_ids: Vec<String> = astmt
            .query_map(params![&uid, &id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let albums = load_album_summaries_by_ids(&conn, &crypto, &uid, &album_ids)?;

        let mut shelves = Vec::new();
        if !albums.is_empty() {
            shelves.push(MusicShelf {
                id: format!("lib_artist_{id}_albums"),
                title: "Albums in Library".to_string(),
                subtitle: None,
                style: MusicShelfStyle::Cards,
                items: albums.into_iter().map(MusicItem::Album).collect(),
                see_all: None,
            });
        }
        if !tracks.is_empty() {
            shelves.push(MusicShelf {
                id: format!("lib_artist_{id}_songs"),
                title: "Songs in Library".to_string(),
                subtitle: None,
                style: MusicShelfStyle::SongRows,
                items: tracks.into_iter().map(MusicItem::Track).collect(),
                see_all: None,
            });
        }

        Ok(MusicArtistPage {
            banner: artist.art.clone(),
            artist,
            listeners_text: None,
            bio: None,
            shelves,
            radio_seed: Some(format!("artist:{id}")),
        })
    })
    .await?;
    Ok(Json(page))
}

// =============================================================================================
// Library Mutations: Add / Remove Tracks, Albums, Artists
// =============================================================================================

async fn add_track_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
) -> ApiResult<Json<MusicTrack>> {
    let track_id = ensure_canonical_track(&state, &track_ref).await?;

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let tid = track_id.clone();
    let (track, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Library add track tx failed: {e}")))?;
        let now = now_iso();
        add_track_to_user_library_tx(&tx, &uid, &tid, &now)?;
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        let mut list = hydrate_tracks_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&tid))?;
        let track = list
            .pop()
            .ok_or_else(|| ApiError::NotFound("Song not found".into()))?;
        Ok((track, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(track))
}

async fn remove_track_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
) -> ApiResult<Json<Value>> {
    if !is_valid_music_track_ref(&track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }
    let db = state.db.clone();
    let store_ref = state.music.store.clone();
    let uid = auth.user_id.clone();
    let (removed, rev) = blocking(move || -> ApiResult<_> {
        let Some(track_id) = store_ref.resolve_existing_track_id(&track_ref)? else {
            return Ok((false, store_ref.get_library_revision(&uid)?));
        };
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Library remove track tx failed: {e}")))?;

        let album_ids: Vec<String> = {
            let mut alstmt = tx.prepare(
                "SELECT album_id FROM music_tracks WHERE id = ?1 AND album_id IS NOT NULL
                 UNION
                 SELECT album_id FROM music_album_tracks WHERE track_id = ?1",
            )?;
            let out = alstmt
                .query_map(params![&track_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            out
        };

        let artist_ids: Vec<String> = {
            let mut astmt = tx.prepare(
                "SELECT DISTINCT artist_id FROM music_track_artists WHERE track_id = ?1 AND artist_id IS NOT NULL",
            )?;
            let out = astmt
                .query_map(params![&track_id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            out
        };

        let deleted = tx.execute(
            "DELETE FROM music_library_tracks WHERE user_id = ?1 AND track_id = ?2",
            params![&uid, &track_id],
        )?;

        if deleted > 0 {
            for aid in album_ids {
                let remaining_album_tracks: i64 = tx.query_row(
                    "SELECT COUNT(*)
                     FROM music_library_tracks lt
                     JOIN music_tracks t ON t.id = lt.track_id
                     WHERE lt.user_id = ?1
                       AND (t.album_id = ?2 OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = ?2 AND mat.track_id = t.id))",
                    params![&uid, &aid],
                    |r| r.get(0),
                )?;
                // Removing some tracks leaves a partial album; removing the last removes the album.
                if remaining_album_tracks == 0 {
                    tx.execute(
                        "DELETE FROM music_library_albums WHERE user_id = ?1 AND album_id = ?2",
                        params![&uid, &aid],
                    )?;
                }
            }
            cleanup_orphan_artists_tx(&tx, &uid, &artist_ids)?;
            let rev = store::bump_library_revision(&tx, &uid)?;
            tx.commit()?;
            Ok((true, rev))
        } else {
            tx.commit()?;
            Ok((false, store_ref.get_library_revision(&uid)?))
        }
    })
    .await?;

    if removed {
        state.chat.send_to_user(
            &auth.user_id,
            WsServerEvent::MusicLibraryChanged { revision: rev },
        );
    }
    Ok(Json(json!({ "removed": removed, "revision": rev })))
}

/// Upserts every track on an album page into `music_tracks` / `music_album_tracks` in order.
///
/// Pre-excludes canonical track IDs already owned by other rows' video IDs on the same album
/// page (mirroring [`crate::music::dedup::resolve_tracks_by_recording_ro`]), so an earlier track
/// with a shared title cannot claim a positionless stored row that belongs to a later track's
/// video ID.
pub(crate) fn upsert_album_tracks_tx(
    tx: &Transaction<'_>,
    alb: &MusicAlbumSummary,
    tracks: &[MusicTrack],
) -> ApiResult<Vec<String>> {
    let mut row_owned_ids: Vec<HashSet<String>> = Vec::with_capacity(tracks.len());
    for trk in tracks {
        let mut owned: HashSet<String> = HashSet::new();
        if trk.track_ref.starts_with("trk_") && is_valid_music_track_ref(&trk.track_ref) {
            if let Some(found) = tx
                .query_row(
                    "SELECT id FROM music_tracks WHERE id = ?1",
                    params![&trk.track_ref],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                owned.insert(found);
            }
        }
        for vid in [
            trk.track_ref.strip_prefix("yt:"),
            trk.video_id.as_deref(),
            trk.music_video_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            let vid = vid.trim();
            if is_valid_yt_video_id(vid) {
                if let Some(found) = tx
                    .query_row(
                        "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
                        params![vid],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()?
                {
                    owned.insert(found);
                }
            }
        }
        row_owned_ids.push(owned);
    }

    let mut seen_track_ids: HashSet<String> = HashSet::with_capacity(tracks.len());
    let mut out: Vec<String> = Vec::with_capacity(tracks.len());
    for (idx, trk) in tracks.iter().enumerate() {
        let mut input = TrackMintInput::from_track(trk);
        input.album = Some(MusicAlbumRef {
            id: Some(alb.id.clone()),
            name: alb.title.clone(),
        });
        input.album_kind = Some(alb.kind);
        input.is_compilation = alb.kind == MusicAlbumKind::Compilation;
        if input.track_no.is_none() {
            input.track_no = u16::try_from(idx + 1).ok();
        }
        let mut exclude = seen_track_ids.clone();
        for (other_idx, owned) in row_owned_ids.iter().enumerate() {
            if other_idx == idx {
                continue;
            }
            for tid in owned {
                if !row_owned_ids[idx].contains(tid) {
                    exclude.insert(tid.clone());
                }
            }
        }
        let tid = store::resolve_or_mint_track_excluding(tx, &input, &exclude)?;
        seen_track_ids.insert(tid.clone());
        out.push(tid);
    }
    Ok(out)
}

async fn ensure_album_and_tracks_in_db(state: &Arc<AppState>, album_id: &str) -> ApiResult<()> {
    let db = state.db.clone();
    let aid = album_id.to_string();
    let need_fetch = blocking(move || -> ApiResult<bool> {
        let conn = db.conn()?;
        let row: Option<(Option<i64>, i64)> = conn
            .query_row(
                "SELECT a.track_count,
                        (SELECT COUNT(*) FROM music_tracks t
                         WHERE t.album_id = a.id
                            OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = a.id AND mat.track_id = t.id))
                 FROM music_albums a WHERE a.id = ?1",
                params![&aid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(match row {
            None => true,
            Some((Some(expected), actual)) => actual == 0 || actual < expected,
            Some((None, actual)) => actual == 0,
        })
    })
    .await?;

    if !need_fetch {
        return Ok(());
    }

    match catalog::album_page_for(state, store::SHARED_VIEWER, album_id, Lane::Foreground).await {
        Ok(page) => {
            let db = state.db.clone();
            blocking(move || -> ApiResult<()> {
                let mut conn = db.conn()?;
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| ApiError::Internal(format!("Album upsert tx failed: {e}")))?;
                let now = now_iso();
                let alb = &page.album;
                let primary_artist = alb
                    .artists
                    .first()
                    .map(|a| a.name.as_str())
                    .unwrap_or("Unknown Artist");
                let is_comp = i64::from(alb.kind == MusicAlbumKind::Compilation);
                tx.execute(
                    "INSERT INTO music_albums (
                         id, title, sort_title, kind, year, art_url, audio_playlist_id,
                         track_count, is_compilation, primary_artist, sort_artist, updated_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
                     ON CONFLICT(id) DO UPDATE SET
                         title = CASE WHEN music_albums.title = '' THEN excluded.title ELSE music_albums.title END,
                         kind = excluded.kind,
                         year = COALESCE(music_albums.year, excluded.year),
                         art_url = COALESCE(music_albums.art_url, excluded.art_url),
                         audio_playlist_id = COALESCE(music_albums.audio_playlist_id, excluded.audio_playlist_id),
                         track_count = COALESCE(excluded.track_count, music_albums.track_count),
                         is_compilation = MAX(music_albums.is_compilation, excluded.is_compilation),
                         updated_at = excluded.updated_at",
                    params![
                        &alb.id,
                        &alb.title,
                        music_sort_key(&alb.title),
                        alb.kind.as_str(),
                        alb.year.map(i64::from),
                        store::storable_art_url(alb.art.as_ref()),
                        page.audio_playlist_id.as_deref(),
                        alb.track_count
                            .or(Some(page.tracks.len() as u32))
                            .map(i64::from),
                        is_comp,
                        primary_artist,
                        music_sort_key(primary_artist),
                        &now,
                    ],
                )?;
                let _ = upsert_album_tracks_tx(&tx, alb, &page.tracks)?;
                tx.commit()?;
                Ok(())
            })
            .await?;
            Ok(())
        }
        Err(err) if err.status_code() == StatusCode::NOT_IMPLEMENTED => {
            // Check whether album already exists in local SQLite (e.g. non-demo tests).
            let db = state.db.clone();
            let aid = album_id.to_string();
            let exists: bool = blocking(move || {
                let conn = db.conn()?;
                Ok(conn
                    .query_row(
                        "SELECT 1 FROM music_albums WHERE id = ?1",
                        params![&aid],
                        |_| Ok(()),
                    )
                    .optional()?
                    .is_some())
            })
            .await?;
            if exists {
                Ok(())
            } else {
                Err(ApiError::NotFound("Album not found".into()))
            }
        }
        Err(err) => Err(err),
    }
}

fn add_album_to_user_library_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    album_id: &str,
    now: &str,
) -> ApiResult<()> {
    let album_meta: Option<(i64, String)> = tx
        .query_row(
            "SELECT is_compilation, kind FROM music_albums WHERE id = ?1",
            params![album_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((is_comp, kind)) = album_meta else {
        return Err(ApiError::NotFound("Album not found".into()));
    };
    let is_compilation = is_comp != 0 || kind == "compilation";

    tx.execute(
        "INSERT OR IGNORE INTO music_library_albums (user_id, album_id, added_at)
         VALUES (?1, ?2, ?3)",
        params![user_id, album_id, now],
    )?;

    let mut tstmt = tx.prepare(
        "SELECT id FROM music_tracks WHERE album_id = ?1
         UNION
         SELECT track_id FROM music_album_tracks WHERE album_id = ?1",
    )?;
    let track_ids: Vec<String> = tstmt
        .query_map(params![album_id], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    for tid in &track_ids {
        tx.execute(
            "INSERT OR IGNORE INTO music_library_tracks (user_id, track_id, added_at)
             VALUES (?1, ?2, ?3)",
            params![user_id, tid, now],
        )?;
    }

    if !is_compilation {
        let mut astmt = tx.prepare(
            "SELECT DISTINCT mta.artist_id, COALESCE(ar.name, mta.name)
             FROM music_tracks t
             JOIN music_track_artists mta ON mta.track_id = t.id
             LEFT JOIN music_artists ar ON ar.id = mta.artist_id
             WHERE (t.album_id = ?1 OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = ?1 AND mat.track_id = t.id))
               AND mta.artist_id IS NOT NULL",
        )?;
        let artists: Vec<(String, String)> = astmt
            .query_map(params![album_id], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<Result<Vec<_>, _>>()?;
        for (aid, name) in artists {
            if aid != "art_various" && !name.trim().eq_ignore_ascii_case("various artists") {
                tx.execute(
                    "INSERT OR IGNORE INTO music_library_artists (user_id, artist_id, added_at)
                     VALUES (?1, ?2, ?3)",
                    params![user_id, aid, now],
                )?;
            }
        }
    }
    Ok(())
}

async fn add_album_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<MusicAlbumPage>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid album id".into()));
    }
    ensure_album_and_tracks_in_db(&state, &id).await?;

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let aid = id.clone();
    let (page, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Add album tx failed: {e}")))?;
        let now = now_iso();
        add_album_to_user_library_tx(&tx, &uid, &aid, &now)?;
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        let page = load_library_album_page(&conn, &crypto, &uid, &aid)?;
        Ok((page, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(page))
}

async fn remove_album_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid album id".into()));
    }
    let db = state.db.clone();
    let store_ref = state.music.store.clone();
    let uid = auth.user_id.clone();
    let (removed, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Remove album tx failed: {e}")))?;

        let artist_ids: Vec<String> = {
            let mut astmt = tx.prepare(
                "SELECT DISTINCT mta.artist_id
                 FROM music_tracks t
                 JOIN music_track_artists mta ON mta.track_id = t.id
                 WHERE (t.album_id = ?1 OR EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = ?1 AND mat.track_id = t.id))
                   AND mta.artist_id IS NOT NULL",
            )?;
            let out = astmt
                .query_map(params![&id], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()?;
            out
        };

        let del_album = tx.execute(
            "DELETE FROM music_library_albums WHERE user_id = ?1 AND album_id = ?2",
            params![&uid, &id],
        )?;
        let del_tracks = tx.execute(
            "DELETE FROM music_library_tracks
             WHERE user_id = ?1
               AND track_id IN (
                   SELECT id FROM music_tracks WHERE album_id = ?2
                   UNION
                   SELECT track_id FROM music_album_tracks WHERE album_id = ?2
               )
               AND NOT EXISTS (
                   SELECT 1 FROM music_library_albums la
                   WHERE la.user_id = ?1 AND la.album_id <> ?2
                     AND (
                         EXISTS(SELECT 1 FROM music_album_tracks mat WHERE mat.album_id = la.album_id AND mat.track_id = music_library_tracks.track_id)
                         OR EXISTS(SELECT 1 FROM music_tracks t2 WHERE t2.id = music_library_tracks.track_id AND t2.album_id = la.album_id)
                     )
               )",
            params![&uid, &id],
        )?;

        if del_tracks > 0 || del_album > 0 {
            cleanup_orphan_artists_tx(&tx, &uid, &artist_ids)?;
            let rev = store::bump_library_revision(&tx, &uid)?;
            tx.commit()?;
            Ok((true, rev))
        } else {
            tx.commit()?;
            Ok((false, store_ref.get_library_revision(&uid)?))
        }
    })
    .await?;

    if removed {
        state.chat.send_to_user(
            &auth.user_id,
            WsServerEvent::MusicLibraryChanged { revision: rev },
        );
    }
    Ok(Json(json!({ "removed": removed, "revision": rev })))
}

async fn ensure_artist_in_db(
    state: &Arc<AppState>,
    user_id: &str,
    artist_id: &str,
) -> ApiResult<()> {
    let db = state.db.clone();
    let aid = artist_id.to_string();
    let exists: bool = blocking(move || {
        let conn = db.conn()?;
        Ok(conn
            .query_row(
                "SELECT 1 FROM music_artists WHERE id = ?1",
                params![&aid],
                |_| Ok(()),
            )
            .optional()?
            .is_some())
    })
    .await?;
    if exists {
        return Ok(());
    }
    match catalog::artist_page_for(state, user_id, artist_id, Lane::Foreground).await {
        Ok(page) => {
            let db = state.db.clone();
            blocking(move || -> ApiResult<()> {
                let conn = db.conn()?;
                let now = now_iso();
                conn.execute(
                    "INSERT INTO music_artists (id, name, sort_name, art_url, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(id) DO UPDATE SET
                         name = excluded.name,
                         sort_name = excluded.sort_name,
                         art_url = COALESCE(excluded.art_url, music_artists.art_url),
                         updated_at = excluded.updated_at",
                    params![
                        &page.artist.id,
                        &page.artist.name,
                        music_sort_key(&page.artist.name),
                        store::storable_art_url(page.artist.art.as_ref()),
                        &now,
                    ],
                )?;
                Ok(())
            })
            .await?;
            Ok(())
        }
        Err(err) if err.status_code() == StatusCode::NOT_IMPLEMENTED => {
            Err(ApiError::NotFound("Artist not found".into()))
        }
        Err(err) => Err(err),
    }
}

async fn add_artist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<MusicArtistSummary>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid artist id".into()));
    }
    ensure_artist_in_db(&state, &auth.user_id, &id).await?;

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let aid = id.clone();
    let (artist, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Add artist tx failed: {e}")))?;
        let now = now_iso();
        tx.execute(
            "INSERT OR IGNORE INTO music_library_artists (user_id, artist_id, added_at)
             VALUES (?1, ?2, ?3)",
            params![&uid, &aid, &now],
        )?;
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        let list = load_artist_summaries_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&aid))?;
        let artist = list
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::NotFound("Artist not found".into()))?;
        Ok((artist, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(artist))
}

async fn remove_artist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid artist id".into()));
    }
    let db = state.db.clone();
    let store_ref = state.music.store.clone();
    let uid = auth.user_id.clone();
    let (removed, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Remove artist tx failed: {e}")))?;
        let deleted = tx.execute(
            "DELETE FROM music_library_artists WHERE user_id = ?1 AND artist_id = ?2",
            params![&uid, &id],
        )?;
        if deleted > 0 {
            let rev = store::bump_library_revision(&tx, &uid)?;
            tx.commit()?;
            Ok((true, rev))
        } else {
            tx.commit()?;
            Ok((false, store_ref.get_library_revision(&uid)?))
        }
    })
    .await?;

    if removed {
        state.chat.send_to_user(
            &auth.user_id,
            WsServerEvent::MusicLibraryChanged { revision: rev },
        );
    }
    Ok(Json(json!({ "removed": removed, "revision": rev })))
}

// =============================================================================================
// Per-Track & Per-Entity User State: Favorite, Rating, Hidden, Get Info, Find Replacement
// =============================================================================================

async fn track_favorite_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
    Json(req): Json<MusicTrackFavoriteRequest>,
) -> ApiResult<Json<MusicTrack>> {
    let track_id = ensure_canonical_track(&state, &track_ref).await?;
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let (track, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Favorite track tx failed: {e}")))?;
        let now = now_iso();
        let fav_int = i64::from(req.favorite);
        let fav_at = req.favorite.then_some(now.as_str());
        tx.execute(
            "INSERT INTO music_track_user (user_id, track_id, favorite, favorited_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(user_id, track_id) DO UPDATE SET
                 favorite = excluded.favorite,
                 favorited_at = excluded.favorited_at",
            params![&uid, &track_id, fav_int, fav_at],
        )?;
        // Apple Music rule: favouriting adds to the library when the pref says so.
        if req.favorite && user_add_favorites_to_library(&tx, &uid)? {
            add_track_to_user_library_tx(&tx, &uid, &track_id, &now)?;
        }
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        let mut list =
            hydrate_tracks_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&track_id))?;
        let track = list
            .pop()
            .ok_or_else(|| ApiError::NotFound("Song not found".into()))?;
        Ok((track, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicPlaylistChanged {
            playlist_id: "favorites".to_string(),
            revision: rev,
        },
    );
    Ok(Json(track))
}

async fn track_rating_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
    Json(req): Json<MusicTrackRatingRequest>,
) -> ApiResult<Json<MusicTrack>> {
    if let Some(r) = req.rating {
        if !(1..=5).contains(&r) {
            return Err(ApiError::BadRequest(
                "Rating must be between 1 and 5, or null to clear".into(),
            ));
        }
    }
    let track_id = ensure_canonical_track(&state, &track_ref).await?;
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let (track, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Rate track tx failed: {e}")))?;
        tx.execute(
            "INSERT INTO music_track_user (user_id, track_id, rating)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(user_id, track_id) DO UPDATE SET rating = excluded.rating",
            params![&uid, &track_id, req.rating.map(i64::from)],
        )?;
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        let mut list =
            hydrate_tracks_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&track_id))?;
        let track = list
            .pop()
            .ok_or_else(|| ApiError::NotFound("Song not found".into()))?;
        Ok((track, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(track))
}

async fn track_hidden_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
    Json(req): Json<MusicTrackHiddenRequest>,
) -> ApiResult<Json<MusicTrack>> {
    let track_id = ensure_canonical_track(&state, &track_ref).await?;
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let (track, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Hide track tx failed: {e}")))?;
        // Apple Music rule: hidden songs leave recommendations but stay in the library.
        tx.execute(
            "INSERT INTO music_track_user (user_id, track_id, hidden)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(user_id, track_id) DO UPDATE SET hidden = excluded.hidden",
            params![&uid, &track_id, i64::from(req.hidden)],
        )?;
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        let mut list =
            hydrate_tracks_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&track_id))?;
        let track = list
            .pop()
            .ok_or_else(|| ApiError::NotFound("Song not found".into()))?;
        Ok((track, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(track))
}

async fn album_favorite_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Json(req): Json<MusicEntityFavoriteRequest>,
) -> ApiResult<Json<MusicAlbumSummary>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid album id".into()));
    }
    ensure_album_and_tracks_in_db(&state, &id).await?;
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let aid = id.clone();
    let (album, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Favorite album tx failed: {e}")))?;
        let now = now_iso();
        let fav_int = i64::from(req.favorite);
        let fav_at = req.favorite.then_some(now.as_str());
        tx.execute(
            "INSERT INTO music_entity_user (user_id, kind, id, favorite, favorited_at)
             VALUES (?1, 'album', ?2, ?3, ?4)
             ON CONFLICT(user_id, kind, id) DO UPDATE SET
                 favorite = excluded.favorite,
                 favorited_at = excluded.favorited_at",
            params![&uid, &aid, fav_int, fav_at],
        )?;
        if req.favorite && user_add_favorites_to_library(&tx, &uid)? {
            add_album_to_user_library_tx(&tx, &uid, &aid, &now)?;
        }
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        let list = load_album_summaries_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&aid))?;
        let album = list
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::NotFound("Album not found".into()))?;
        Ok((album, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(album))
}

async fn artist_favorite_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Json(req): Json<MusicEntityFavoriteRequest>,
) -> ApiResult<Json<MusicArtistSummary>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid artist id".into()));
    }
    ensure_artist_in_db(&state, &auth.user_id, &id).await?;
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let aid = id.clone();
    let (artist, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Favorite artist tx failed: {e}")))?;
        let now = now_iso();
        let fav_int = i64::from(req.favorite);
        let fav_at = req.favorite.then_some(now.as_str());
        tx.execute(
            "INSERT INTO music_entity_user (user_id, kind, id, favorite, favorited_at)
             VALUES (?1, 'artist', ?2, ?3, ?4)
             ON CONFLICT(user_id, kind, id) DO UPDATE SET
                 favorite = excluded.favorite,
                 favorited_at = excluded.favorited_at",
            params![&uid, &aid, fav_int, fav_at],
        )?;
        if req.favorite && user_add_favorites_to_library(&tx, &uid)? {
            tx.execute(
                "INSERT OR IGNORE INTO music_library_artists (user_id, artist_id, added_at)
                 VALUES (?1, ?2, ?3)",
                params![&uid, &aid, &now],
            )?;
        }
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        let list = load_artist_summaries_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&aid))?;
        let artist = list
            .into_iter()
            .next()
            .ok_or_else(|| ApiError::NotFound("Artist not found".into()))?;
        Ok((artist, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(artist))
}

fn validate_text_override(
    field: Option<Option<String>>,
    max_chars: usize,
    field_name: &str,
) -> ApiResult<Option<Option<String>>> {
    match field {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(raw)) => {
            if raw.chars().count() > max_chars {
                return Err(ApiError::BadRequest(format!(
                    "{field_name} exceeds {max_chars} characters"
                )));
            }
            let cleaned = clean_text(&raw, max_chars);
            if cleaned.is_empty() {
                Ok(Some(None))
            } else {
                Ok(Some(Some(cleaned)))
            }
        }
    }
}

async fn track_info_patch_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
    Json(body): Json<PatchTrackInfoBody>,
) -> ApiResult<Json<MusicTrack>> {
    let title = validate_text_override(body.title, MAX_INFO_TEXT_CHARS, "title")?;
    let artist = validate_text_override(body.artist, MAX_INFO_TEXT_CHARS, "artist")?;
    let album = validate_text_override(body.album, MAX_INFO_TEXT_CHARS, "album")?;
    let genre = validate_text_override(body.genre, MAX_GENRE_CHARS, "genre")?;
    let composer = validate_text_override(body.composer, MAX_INFO_TEXT_CHARS, "composer")?;

    if let Some(Some(y)) = body.year {
        if !(MIN_YEAR..=MAX_YEAR).contains(&y) {
            return Err(ApiError::BadRequest(format!(
                "year must be between {MIN_YEAR} and {MAX_YEAR}"
            )));
        }
    }
    if let Some(Some(d)) = body.disc_no {
        if d == 0 || d > MAX_DISC_NO {
            return Err(ApiError::BadRequest(format!(
                "disc_no must be between 1 and {MAX_DISC_NO}"
            )));
        }
    }
    if let Some(Some(t)) = body.track_no {
        if t == 0 || t > MAX_TRACK_NO {
            return Err(ApiError::BadRequest(format!(
                "track_no must be between 1 and {MAX_TRACK_NO}"
            )));
        }
    }

    let track_id = ensure_canonical_track(&state, &track_ref).await?;
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let (track, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Track info patch tx failed: {e}")))?;

        tx.execute(
            "INSERT OR IGNORE INTO music_track_user (user_id, track_id) VALUES (?1, ?2)",
            params![&uid, &track_id],
        )?;

        if let Some(val) = title {
            tx.execute(
                "UPDATE music_track_user SET title_override = ?3 WHERE user_id = ?1 AND track_id = ?2",
                params![&uid, &track_id, val],
            )?;
        }
        if let Some(val) = artist {
            tx.execute(
                "UPDATE music_track_user SET artist_override = ?3 WHERE user_id = ?1 AND track_id = ?2",
                params![&uid, &track_id, val],
            )?;
        }
        if let Some(val) = album {
            tx.execute(
                "UPDATE music_track_user SET album_override = ?3 WHERE user_id = ?1 AND track_id = ?2",
                params![&uid, &track_id, val],
            )?;
        }
        if let Some(val) = genre {
            tx.execute(
                "UPDATE music_track_user SET genre_override = ?3 WHERE user_id = ?1 AND track_id = ?2",
                params![&uid, &track_id, val],
            )?;
        }
        if let Some(val) = composer {
            tx.execute(
                "UPDATE music_track_user SET composer_override = ?3 WHERE user_id = ?1 AND track_id = ?2",
                params![&uid, &track_id, val],
            )?;
        }
        if let Some(val) = body.year {
            tx.execute(
                "UPDATE music_track_user SET year_override = ?3 WHERE user_id = ?1 AND track_id = ?2",
                params![&uid, &track_id, val.map(i64::from)],
            )?;
        }
        if let Some(val) = body.disc_no {
            tx.execute(
                "UPDATE music_track_user SET disc_no_override = ?3 WHERE user_id = ?1 AND track_id = ?2",
                params![&uid, &track_id, val.map(i64::from)],
            )?;
        }
        if let Some(val) = body.track_no {
            tx.execute(
                "UPDATE music_track_user SET track_no_override = ?3 WHERE user_id = ?1 AND track_id = ?2",
                params![&uid, &track_id, val.map(i64::from)],
            )?;
        }

        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;

        let mut list =
            hydrate_tracks_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&track_id))?;
        let track = list
            .pop()
            .ok_or_else(|| ApiError::NotFound("Song not found".into()))?;
        Ok((track, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(track))
}

/// Moves everything `user_id` holds of song `from_id` onto `to_id` inside an active `IMMEDIATE`
/// transaction: library row, plays, skips, rating, favorite, overrides, pin, stations, saved queue,
/// and the exact item ids and positions in every playlist the user may edit. Both songs stay in the
/// shared catalogue and nobody else's rows are touched. Returns the playlists that changed.
fn move_user_song_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    from_id: &str,
    to_id: &str,
    now: &str,
) -> ApiResult<Vec<String>> {
    tx.execute(
        "UPDATE music_plays SET track_id = ?1 WHERE track_id = ?2 AND user_id = ?3",
        params![to_id, from_id, user_id],
    )?;
    tx.execute(
        "UPDATE music_skips SET track_id = ?1 WHERE track_id = ?2 AND user_id = ?3",
        params![to_id, from_id, user_id],
    )?;

    let playlist_ids: Vec<String> = {
        let mut stmt = tx.prepare(
            "SELECT DISTINCT mpi.playlist_id
             FROM music_playlist_items mpi
             JOIN music_playlists mp ON mp.id = mpi.playlist_id
             LEFT JOIN music_playlist_members mpm
                 ON mpm.playlist_id = mp.id AND mpm.user_id = ?1
             WHERE mpi.track_id = ?2
               AND (mp.user_id = ?1
                    OR (mp.collaborative = 1 AND mpm.role IN ('owner', 'editor')))",
        )?;
        let rows = stmt.query_map(params![user_id, from_id], |r| r.get::<_, String>(0))?;
        rows.collect::<Result<Vec<_>, _>>()?
    };
    for playlist_id in &playlist_ids {
        tx.execute(
            "UPDATE music_playlist_items SET track_id = ?1
             WHERE track_id = ?2 AND playlist_id = ?3",
            params![to_id, from_id, playlist_id],
        )?;
        tx.execute(
            "UPDATE music_playlists SET revision = revision + 1, updated_at = ?2 WHERE id = ?1",
            params![playlist_id, now],
        )?;
    }

    // Keep the earliest date when the user already had both songs.
    tx.execute(
        "INSERT INTO music_library_tracks (user_id, track_id, added_at)
         SELECT user_id, ?1, added_at FROM music_library_tracks
         WHERE track_id = ?2 AND user_id = ?3
         ON CONFLICT(user_id, track_id) DO UPDATE SET
             added_at = MIN(music_library_tracks.added_at, excluded.added_at)",
        params![to_id, from_id, user_id],
    )?;
    tx.execute(
        "DELETE FROM music_library_tracks WHERE track_id = ?1 AND user_id = ?2",
        params![from_id, user_id],
    )?;

    tx.execute(
        "INSERT INTO music_track_user (
             user_id, track_id, favorite, favorited_at, rating, hidden,
             play_count, skip_count, last_played_at,
             title_override, artist_override, album_override, genre_override,
             composer_override, year_override, disc_no_override, track_no_override
         )
         SELECT user_id, ?1, favorite, favorited_at, rating, hidden,
                play_count, skip_count, last_played_at,
                title_override, artist_override, album_override, genre_override,
                composer_override, year_override, disc_no_override, track_no_override
         FROM music_track_user
         WHERE track_id = ?2 AND user_id = ?3
         ON CONFLICT(user_id, track_id) DO UPDATE SET
             favorite = MAX(music_track_user.favorite, excluded.favorite),
             favorited_at = COALESCE(music_track_user.favorited_at, excluded.favorited_at),
             rating = COALESCE(music_track_user.rating, excluded.rating),
             hidden = MIN(music_track_user.hidden, excluded.hidden),
             play_count = music_track_user.play_count + excluded.play_count,
             skip_count = music_track_user.skip_count + excluded.skip_count,
             last_played_at = CASE
                 WHEN music_track_user.last_played_at IS NULL THEN excluded.last_played_at
                 WHEN excluded.last_played_at IS NULL THEN music_track_user.last_played_at
                 WHEN music_track_user.last_played_at >= excluded.last_played_at THEN music_track_user.last_played_at
                 ELSE excluded.last_played_at
             END,
             title_override = COALESCE(music_track_user.title_override, excluded.title_override),
             artist_override = COALESCE(music_track_user.artist_override, excluded.artist_override),
             album_override = COALESCE(music_track_user.album_override, excluded.album_override),
             genre_override = COALESCE(music_track_user.genre_override, excluded.genre_override),
             composer_override = COALESCE(music_track_user.composer_override, excluded.composer_override),
             year_override = COALESCE(music_track_user.year_override, excluded.year_override),
             disc_no_override = COALESCE(music_track_user.disc_no_override, excluded.disc_no_override),
             track_no_override = COALESCE(music_track_user.track_no_override, excluded.track_no_override)",
        params![to_id, from_id, user_id],
    )?;
    tx.execute(
        "DELETE FROM music_track_user WHERE track_id = ?1 AND user_id = ?2",
        params![from_id, user_id],
    )?;

    tx.execute(
        "INSERT OR IGNORE INTO music_pins (user_id, kind, target_id, sort_key)
         SELECT user_id, 'track', ?1, sort_key FROM music_pins
         WHERE kind = 'track' AND target_id = ?2 AND user_id = ?3",
        params![to_id, from_id, user_id],
    )?;
    tx.execute(
        "DELETE FROM music_pins WHERE kind = 'track' AND target_id = ?1 AND user_id = ?2",
        params![from_id, user_id],
    )?;
    tx.execute(
        "UPDATE music_stations SET seed_id = ?1
         WHERE seed_kind = 'track' AND seed_id = ?2 AND user_id = ?3",
        params![to_id, from_id, user_id],
    )?;
    // Song ids are opaque and only appear as whole JSON strings, so the quotes keep this exact.
    tx.execute(
        "UPDATE music_queue_state
         SET queue_json = REPLACE(queue_json, '\"' || ?2 || '\"', '\"' || ?1 || '\"')
         WHERE user_id = ?3 AND instr(queue_json, '\"' || ?2 || '\"') > 0",
        params![to_id, from_id, user_id],
    )?;
    Ok(playlist_ids)
}

/// `POST /tracks/{ref}/replace`: gives a song that no longer plays a working source.
///
/// The catalogue is shared by everyone on this server, so a song that still plays cannot be
/// replaced, and a source that already belongs to another song moves only the caller to that song.
async fn track_replace_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(track_ref): Path<String>,
    Json(req): Json<MusicTrackReplaceRequest>,
) -> ApiResult<Json<MusicTrack>> {
    if !is_valid_music_track_ref(&track_ref) {
        return Err(ApiError::BadRequest("Invalid track reference".into()));
    }
    let new_vid = req.video_id.trim().to_string();
    if !is_valid_yt_video_id(&new_vid) {
        return Err(ApiError::BadRequest(
            "Replacement video_id must be a valid 11-character YouTube video id".into(),
        ));
    }
    // The song is shared by everyone here, so a mistyped id must not take it over.
    if !state.config.demo_mode {
        catalog::track_info(&state, &format!("yt:{new_vid}"), Lane::Foreground)
            .await
            .map_err(|err| match err {
                ApiError::NotFound(_) => {
                    ApiError::BadRequest("YouTube has no song under this link.".into())
                }
                other => other,
            })?;
    }

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let store_ref = state.music.store.clone();
    let uid = auth.user_id.clone();

    let (track, affected_users, changed_playlists) = blocking(move || -> ApiResult<_> {
        let Some(track_id) = store_ref.resolve_existing_track_id(&track_ref)? else {
            return Err(ApiError::NotFound("Song not found".into()));
        };

        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Replace track tx failed: {e}")))?;

        // Ownership/access check: caller must hold this song in their library or an editable playlist.
        let has_access: i64 = tx.query_row(
            "SELECT EXISTS(
                 SELECT 1 FROM music_library_tracks WHERE user_id = ?1 AND track_id = ?2
             ) OR EXISTS(
                 SELECT 1 FROM music_playlist_items mpi
                 JOIN music_playlists mp ON mp.id = mpi.playlist_id
                 LEFT JOIN music_playlist_members mpm ON mpm.playlist_id = mp.id AND mpm.user_id = ?1
                 WHERE mpi.track_id = ?2
                   AND (mp.user_id = ?1 OR (mp.collaborative = 1 AND mpm.role IN ('owner', 'editor')))
             )",
            params![&uid, &track_id],
            |r| r.get(0),
        )?;
        if has_access == 0 {
            return Err(ApiError::Forbidden(
                "You can only replace songs in your library or editable playlists".into(),
            ));
        }
        let still_plays: bool = tx.query_row(
            "SELECT unavailable_at IS NULL FROM music_tracks WHERE id = ?1",
            params![&track_id],
            |r| r.get(0),
        )?;
        if still_plays {
            return Err(ApiError::Conflict(
                "This song still plays, so it does not need a replacement.".into(),
            ));
        }

        let now = now_iso();
        let mut result_id = track_id.clone();
        let mut changed_playlist_ids: Vec<String> = Vec::new();
        let existing_owner: Option<String> = tx
            .query_row(
                "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
                params![&new_vid],
                |r| r.get(0),
            )
            .optional()?;

        match existing_owner {
            Some(other_id) if other_id != track_id => {
                changed_playlist_ids = move_user_song_tx(&tx, &uid, &track_id, &other_id, &now)?;
                // A song that was marked broken itself comes back with the source just picked; one
                // that plays keeps the source it has.
                let revived = tx.execute(
                    "UPDATE music_tracks SET unavailable_at = NULL, updated_at = ?2
                     WHERE id = ?1 AND unavailable_at IS NOT NULL",
                    params![&other_id, &now],
                )?;
                if revived > 0 {
                    tx.execute(
                        "UPDATE music_track_sources SET is_primary = (video_id = ?2)
                         WHERE track_id = ?1",
                        params![&other_id, &new_vid],
                    )?;
                }
                result_id = other_id;
            }
            Some(_) => {
                tx.execute(
                    "UPDATE music_track_sources SET is_primary = 0 WHERE track_id = ?1",
                    params![&track_id],
                )?;
                tx.execute(
                    "UPDATE music_track_sources
                     SET kind = 'atv', is_primary = 1, checked_at = ?3
                     WHERE video_id = ?1 AND track_id = ?2",
                    params![&new_vid, &track_id, &now],
                )?;
                tx.execute(
                    "UPDATE music_tracks SET unavailable_at = NULL, updated_at = ?2 WHERE id = ?1",
                    params![&track_id, &now],
                )?;
            }
            None => {
                let dur: Option<i64> = tx
                    .query_row(
                        "SELECT duration_ms FROM music_tracks WHERE id = ?1",
                        params![&track_id],
                        |r| r.get(0),
                    )
                    .optional()?
                    .flatten();
                tx.execute(
                    "UPDATE music_track_sources SET is_primary = 0 WHERE track_id = ?1",
                    params![&track_id],
                )?;
                tx.execute(
                    "INSERT INTO music_track_sources (video_id, track_id, kind, duration_ms, is_primary, checked_at)
                     VALUES (?1, ?2, 'atv', ?3, 1, ?4)",
                    params![&new_vid, &track_id, dur, &now],
                )?;
                tx.execute(
                    "UPDATE music_tracks SET unavailable_at = NULL, updated_at = ?2 WHERE id = ?1",
                    params![&track_id, &now],
                )?;
            }
        }

        // Notify the caller plus everyone who holds the resulting song in their library.
        let mut notify_ids: HashSet<String> = HashSet::new();
        notify_ids.insert(uid.clone());
        {
            let mut ustmt = tx.prepare(
                "SELECT user_id FROM music_library_tracks WHERE track_id = ?1",
            )?;
            let urows = ustmt.query_map(params![&result_id], |r| r.get::<_, String>(0))?;
            for r in urows {
                notify_ids.insert(r?);
            }
        }
        let mut affected = Vec::with_capacity(notify_ids.len());
        for target_uid in notify_ids {
            let rev = store::bump_library_revision(&tx, &target_uid)?;
            affected.push((target_uid, rev));
        }

        let mut changed_playlists = Vec::with_capacity(changed_playlist_ids.len());
        for playlist_id in changed_playlist_ids {
            let revision: i64 = tx.query_row(
                "SELECT revision FROM music_playlists WHERE id = ?1",
                params![&playlist_id],
                |r| r.get(0),
            )?;
            let audience = super::playlists::playlist_audience_user_ids(&tx, &playlist_id)?;
            changed_playlists.push((playlist_id, revision, audience));
        }

        tx.commit()?;
        let mut list =
            hydrate_tracks_by_ids(&conn, &crypto, &uid, std::slice::from_ref(&result_id))?;
        let track = list
            .pop()
            .ok_or_else(|| ApiError::NotFound("Song not found".into()))?;
        Ok((track, affected, changed_playlists))
    })
    .await?;

    for (target_uid, rev) in affected_users {
        state.chat.send_to_user(
            &target_uid,
            WsServerEvent::MusicLibraryChanged { revision: rev },
        );
    }
    for (playlist_id, revision, audience) in changed_playlists {
        super::playlists::broadcast_playlist_changed(&state, &playlist_id, revision, &audience);
    }
    Ok(Json(track))
}

// =============================================================================================
// GET /library/export
// =============================================================================================

async fn export_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<MusicLibraryExportPayload>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let payload = blocking(move || -> ApiResult<_> {
        let conn = db.conn()?;

        // Export ALL songs in the user's library (not capped to a single page).
        let mut sstmt = conn.prepare(
            "SELECT lt.track_id
             FROM music_library_tracks lt
             JOIN music_tracks t ON t.id = lt.track_id
             WHERE lt.user_id = ?1
             ORDER BY CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC,
                      t.sort_title ASC, t.id ASC",
        )?;
        let song_ids: Vec<String> = sstmt
            .query_map(params![&uid], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let mut songs = hydrate_tracks_by_ids(&conn, &crypto, &uid, &song_ids)?;
        songs.sort_by(|a, b| {
            cmp_music_sort_keys(&music_sort_key(&a.title), &music_sort_key(&b.title))
                .then_with(|| a.track_ref.cmp(&b.track_ref))
        });

        let mut astmt = conn.prepare(
            "SELECT la.album_id
             FROM music_library_albums la
             JOIN music_albums a ON a.id = la.album_id
             WHERE la.user_id = ?1
             ORDER BY CASE WHEN substr(a.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC,
                      a.sort_title ASC, a.id ASC",
        )?;
        let album_ids: Vec<String> = astmt
            .query_map(params![&uid], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let albums = load_album_summaries_by_ids(&conn, &crypto, &uid, &album_ids)?;

        let mut rstmt = conn.prepare(
            "SELECT la.artist_id
             FROM music_library_artists la
             JOIN music_artists ar ON ar.id = la.artist_id
             WHERE la.user_id = ?1
               AND ar.id <> 'art_various'
               AND lower(trim(ar.name)) <> 'various artists'
               AND NOT (
                   EXISTS(
                       SELECT 1 FROM music_library_tracks lt
                       JOIN music_tracks t ON t.id = lt.track_id
                       JOIN music_track_artists mta ON mta.track_id = t.id
                       JOIN music_albums a ON a.id = t.album_id
                       WHERE lt.user_id = la.user_id AND mta.artist_id = ar.id
                         AND (a.is_compilation = 1 OR a.kind = 'compilation')
                   )
                   AND NOT EXISTS(
                       SELECT 1 FROM music_library_tracks lt
                       JOIN music_tracks t ON t.id = lt.track_id
                       JOIN music_track_artists mta ON mta.track_id = t.id
                       LEFT JOIN music_albums a ON a.id = t.album_id
                       WHERE lt.user_id = la.user_id AND mta.artist_id = ar.id
                         AND (a.id IS NULL OR (a.is_compilation = 0 AND a.kind <> 'compilation'))
                   )
               )
             ORDER BY CASE WHEN substr(ar.sort_name, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC,
                      ar.sort_name ASC, ar.id ASC",
        )?;
        let artist_ids: Vec<String> = rstmt
            .query_map(params![&uid], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        let artists = load_artist_summaries_by_ids(&conn, &crypto, &uid, &artist_ids)?;

        let pl_summaries = list_playlists_for_user(&conn, &crypto, &uid)?;
        let mut playlists = Vec::with_capacity(pl_summaries.len());
        for summary in pl_summaries {
            let page = |cursor: Option<&str>| {
                get_playlist_page_for_user(
                    &conn,
                    &crypto,
                    &uid,
                    &summary.id,
                    cursor,
                    Some(MAX_PLAYLIST_PAGE_LIMIT),
                )
            };
            let mut playlist = page(None)?;
            while let Some(cursor) = playlist.next_cursor.take() {
                let next = page(Some(&cursor))?;
                playlist.items.extend(next.items);
                playlist.next_cursor = next.next_cursor;
            }
            playlists.push(playlist);
        }

        let folders = list_folders_for_user(&conn, &uid)?;
        let pins = list_pins_for_user(&conn, &crypto, &uid)?;
        let prefs = load_prefs_envelope(&conn, &uid)?.prefs;

        Ok(MusicLibraryExportPayload {
            schema_version: 1,
            exported_at: now_iso(),
            songs,
            albums,
            artists,
            playlists,
            folders,
            pins,
            prefs,
        })
    })
    .await?;
    Ok(Json(payload))
}
