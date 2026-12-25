//! Music playlists, built-in Favorite Songs, folders (cycle-safe), pins (max 6),
//! 4-album cover mosaics, smart playlist preview, and public playlist import routes.

use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use crate::music::catalog;
use crate::music::importer;
use crate::music::library::{
    add_track_to_user_library_tx, blocking, build_music_art, clean_text, ensure_canonical_tracks,
    hydrate_tracks_by_ids, load_album_summaries_by_ids, load_artist_summaries_by_ids, now_iso,
};
use crate::music::prefs::user_add_favorites_to_library;
use crate::music::smart;
use crate::music::store;
use crate::music::MusicAuthUser;
use crate::state::AppState;
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post};
use axum::{Json, Router};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use chrono::Utc;
use mchub_models::{
    is_valid_music_entity_id, is_valid_music_track_ref, MusicArt, MusicCreateFolderRequest,
    MusicCreatePlaylistRequest, MusicLibraryPage, MusicPin, MusicPinKind, MusicPinsUpdateRequest,
    MusicPlaylistAddItemsRequest, MusicPlaylistFolder, MusicPlaylistImportJob,
    MusicPlaylistImportRequest, MusicPlaylistImportStatus, MusicPlaylistItem, MusicPlaylistKind,
    MusicPlaylistPage, MusicPlaylistReorderRequest, MusicPlaylistSource, MusicPlaylistSummary,
    MusicSmartRules, MusicTrack, MusicUpdateFolderRequest, MusicUpdatePlaylistRequest, UserSummary,
    WsServerEvent, MUSIC_PINS_MAX,
};
use mchub_youtube::Lane;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub const FAVORITES_PLAYLIST_ID: &str = "favorites";
pub const MUSIC_MAX_PLAYLISTS_PER_USER: usize = 500;
pub const MUSIC_PLAYLIST_MAX_ITEMS: usize = 10_000;
pub const MUSIC_PLAYLIST_ADD_BATCH_MAX: usize = 500;
pub const MUSIC_PLAYLIST_MAX_TITLE_CHARS: usize = 200;
pub const MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS: usize = 2_000;
pub const MUSIC_MAX_FOLDERS_PER_USER: usize = 100;
pub const MUSIC_FOLDER_MAX_DEPTH: usize = 10;
pub const MUSIC_FOLDER_MAX_TITLE_CHARS: usize = 120;
const DEFAULT_PLAYLIST_PAGE_LIMIT: usize = 200;
pub(crate) const MAX_PLAYLIST_PAGE_LIMIT: usize = 1_000;
const MAX_CURSOR_BYTES: usize = 512;
const COVER_SVG_CSP: &str = "default-src 'none'; sandbox";

#[derive(Debug, Deserialize)]
struct PlaylistItemsQuery {
    cursor: Option<String>,
    limit: Option<u32>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PlaylistCursor {
    v: u8,
    sort_key: i64,
    item_id: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct FavoritesCursor {
    v: u8,
    favorited_at: String,
    track_id: String,
}

pub fn router() -> Router<Arc<AppState>> {
    Router::new()
        .route(
            "/playlists",
            get(list_playlists_handler).post(create_playlist_handler),
        )
        .route("/playlists/import", post(import_playlist_handler))
        .route("/playlists/imports", get(list_imports_handler))
        .route("/playlists/import/{job_id}", get(get_import_job_handler))
        .route(
            "/playlists/{id}",
            get(get_playlist_handler)
                .patch(update_playlist_handler)
                .delete(delete_playlist_handler),
        )
        .route("/playlists/{id}/cover", get(playlist_cover_handler))
        .route("/playlists/{id}/items", post(add_playlist_items_handler))
        .route(
            "/playlists/{id}/items/remove",
            post(remove_playlist_items_handler),
        )
        .route(
            "/playlists/{id}/items/{item_id}",
            delete(remove_playlist_item_handler),
        )
        .route("/playlists/{id}/reorder", post(reorder_playlist_handler))
        .route(
            "/folders",
            get(list_folders_handler).post(create_folder_handler),
        )
        .route(
            "/folders/{id}",
            patch(update_folder_handler).delete(delete_folder_handler),
        )
        .route("/pins", get(list_pins_handler).put(update_pins_handler))
        .route("/smart/preview", post(smart_preview_handler))
}

// =============================================================================================
// Cross-module seam: the single playlist permission check & audience helpers.
// Every playlist read or write across Library and Together MUST go through `require_playlist_role`.
// =============================================================================================

/// Ordered from least to most access.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PlaylistRole {
    Viewer,
    Editor,
    Owner,
}

/// Returns the caller's role when it is at least `min`. A playlist the caller cannot see at all is
/// `404`, so ids cannot be probed; one they can see but not change is `403`.
pub fn require_playlist_role(
    conn: &Connection,
    user_id: &str,
    playlist_id: &str,
    min: PlaylistRole,
) -> ApiResult<PlaylistRole> {
    let row: Option<(String, i64, Option<String>)> = conn
        .query_row(
            "SELECT p.user_id, p.collaborative, m.role FROM music_playlists p
             LEFT JOIN music_playlist_members m ON m.playlist_id = p.id AND m.user_id = ?2
             WHERE p.id = ?1",
            params![playlist_id, user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let role = match row {
        Some((owner, _, _)) if owner == user_id => PlaylistRole::Owner,
        Some((_, collaborative, Some(member_role))) => match member_role.as_str() {
            "viewer" => PlaylistRole::Viewer,
            "editor" | "owner" if collaborative != 0 => PlaylistRole::Editor,
            "editor" | "owner" => PlaylistRole::Viewer,
            _ => return Err(ApiError::NotFound("Playlist not found".into())),
        },
        _ => return Err(ApiError::NotFound("Playlist not found".into())),
    };
    if role < min {
        return Err(ApiError::Forbidden("You can't change this playlist".into()));
    }
    Ok(role)
}

/// Returns the deduplicated list of user IDs (owner + members) who should receive
/// `WsServerEvent::MusicPlaylistChanged` for `playlist_id`.
pub fn playlist_audience_user_ids(conn: &Connection, playlist_id: &str) -> ApiResult<Vec<String>> {
    let owner: Option<String> = conn
        .query_row(
            "SELECT user_id FROM music_playlists WHERE id = ?1",
            params![playlist_id],
            |r| r.get(0),
        )
        .optional()?;
    let mut ids: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    if let Some(o) = owner {
        if seen.insert(o.clone()) {
            ids.push(o);
        }
    }
    let mut stmt =
        conn.prepare("SELECT user_id FROM music_playlist_members WHERE playlist_id = ?1")?;
    let rows = stmt.query_map(params![playlist_id], |r| r.get::<_, String>(0))?;
    for row in rows {
        let uid = row?;
        if seen.insert(uid.clone()) {
            ids.push(uid);
        }
    }
    Ok(ids)
}

/// Broadcasts `MusicPlaylistChanged` to exactly the specified audience user IDs.
pub fn broadcast_playlist_changed(
    state: &AppState,
    playlist_id: &str,
    revision: i64,
    user_ids: &[String],
) {
    let ev = WsServerEvent::MusicPlaylistChanged {
        playlist_id: playlist_id.to_string(),
        revision,
    };
    for uid in user_ids {
        state.chat.send_to_user(uid, ev.clone());
    }
}

pub(crate) fn verify_folder_owner(
    conn: &Connection,
    user_id: &str,
    folder_id: &str,
) -> ApiResult<()> {
    let exists: bool = conn
        .query_row(
            "SELECT 1 FROM music_playlist_folders WHERE id = ?1 AND user_id = ?2",
            params![folder_id, user_id],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if !exists {
        return Err(ApiError::NotFound("Playlist folder not found".into()));
    }
    Ok(())
}

// =============================================================================================
// Covers from the first four distinct albums
// =============================================================================================

#[derive(Clone, Debug)]
struct CoverAlbumTile {
    album_key: String,
    title: String,
    art_url: Option<String>,
}

fn collect_tiles_from_track_ids(
    conn: &Connection,
    track_ids: &[String],
) -> ApiResult<Vec<CoverAlbumTile>> {
    if track_ids.is_empty() {
        return Ok(Vec::new());
    }
    let mut tiles = Vec::with_capacity(4);
    let mut seen_keys: HashSet<String> = HashSet::new();
    let mut stmt = conn.prepare(
        "SELECT t.album_id, COALESCE(a.title, t.title), COALESCE(a.art_url, t.art_url)
         FROM music_tracks t
         LEFT JOIN music_albums a ON a.id = t.album_id
         WHERE t.id = ?1",
    )?;
    for tid in track_ids {
        if tiles.len() >= 4 {
            break;
        }
        let row: Option<(Option<String>, String, Option<String>)> = stmt
            .query_row(params![tid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .optional()?;
        let Some((album_id, title, art_url)) = row else {
            continue;
        };
        let key = album_id
            .filter(|s| !s.trim().is_empty())
            .or_else(|| art_url.clone())
            .unwrap_or_else(|| tid.clone());
        if seen_keys.insert(key.clone()) {
            tiles.push(CoverAlbumTile {
                album_key: key,
                title,
                art_url,
            });
        }
    }
    Ok(tiles)
}

fn collect_cover_tiles_for_playlist(
    conn: &Connection,
    user_id: &str,
    playlist_id: &str,
    kind: MusicPlaylistKind,
    rules: Option<&MusicSmartRules>,
) -> ApiResult<Vec<CoverAlbumTile>> {
    if playlist_id == FAVORITES_PLAYLIST_ID || kind == MusicPlaylistKind::Favorites {
        let mut stmt = conn.prepare(
            "SELECT track_id FROM music_track_user
             WHERE user_id = ?1 AND favorite = 1
             ORDER BY COALESCE(favorited_at, '') DESC, track_id ASC
             LIMIT 64",
        )?;
        let tids: Vec<String> = stmt
            .query_map(params![user_id], |r| r.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        return collect_tiles_from_track_ids(conn, &tids);
    }

    if kind == MusicPlaylistKind::Smart {
        if let Some(r) = rules {
            if r.live {
                let (tids, _) = smart::evaluate_smart_track_ids(conn, user_id, r, Utc::now())?;
                return collect_tiles_from_track_ids(conn, &tids[..tids.len().min(64)]);
            }
        }
    }

    let mut stmt = conn.prepare(
        "SELECT track_id FROM music_playlist_items
         WHERE playlist_id = ?1
         ORDER BY sort_key ASC, id ASC
         LIMIT 64",
    )?;
    let tids: Vec<String> = stmt
        .query_map(params![playlist_id], |r| r.get(0))?
        .collect::<Result<Vec<_>, _>>()?;
    collect_tiles_from_track_ids(conn, &tids)
}

fn cover_tiles_hash(tiles: &[CoverAlbumTile]) -> String {
    let mut hasher = Sha256::new();
    for tile in tiles {
        hasher.update(tile.album_key.as_bytes());
        hasher.update(b"|");
        if let Some(ref url) = tile.art_url {
            hasher.update(url.as_bytes());
        }
        hasher.update(b"\n");
    }
    let digest = hex::encode(hasher.finalize());
    digest[..12].to_string()
}

/// Returns the playlist's single cover image plus, when that is a generated mosaic, the real
/// artwork of its first albums so the page can draw the cover from them.
fn resolve_playlist_art(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    playlist_id: &str,
    explicit_art_url: Option<&str>,
    kind: MusicPlaylistKind,
    rules: Option<&MusicSmartRules>,
) -> ApiResult<(Option<MusicArt>, Vec<MusicArt>)> {
    if let Some(explicit) = explicit_art_url.map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(art) = build_music_art(crypto, Some(explicit)) {
            return Ok((Some(art), Vec::new()));
        }
    }
    let tiles = collect_cover_tiles_for_playlist(conn, user_id, playlist_id, kind, rules)?;
    match tiles.len() {
        0 => Ok((None, Vec::new())),
        1 => Ok((
            build_music_art(crypto, tiles[0].art_url.as_deref()),
            Vec::new(),
        )),
        _ => {
            let v = cover_tiles_hash(&tiles);
            let url = format!("/api/hub/music/playlists/{playlist_id}/cover?v={v}");
            let mosaic = MusicArt {
                url: url.clone(),
                thumb_url: Some(url),
                tint: None,
            };
            let cover_arts = tiles
                .iter()
                .filter_map(|t| build_music_art(crypto, t.art_url.as_deref()))
                .collect();
            Ok((Some(mosaic), cover_arts))
        }
    }
}

fn xml_escape(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn tile_initials(name: &str) -> String {
    let mut out = String::new();
    for word in name.split_whitespace().take(2) {
        if let Some(ch) = word.chars().next() {
            for upper in ch.to_uppercase() {
                out.push(upper);
            }
        }
    }
    if out.is_empty() {
        "M".to_string()
    } else {
        out
    }
}

/// Cover of Favorite Songs: a white heart on one flat colour, so it is never taken for an album.
const FAVORITES_COVER_SVG: &str = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"544\" height=\"544\" viewBox=\"0 0 24 24\">\
<title>Favorite Songs</title>\
<rect width=\"24\" height=\"24\" fill=\"#8c3f4d\"/>\
<path transform=\"translate(5.4 5.6) scale(.55)\" fill=\"#ffffff\" d=\"M19 14c1.49-1.46 3-3.21 3-5.5A5.5 5.5 0 0 0 16.5 3c-1.76 0-3 .5-4.5 2-1.5-1.5-2.74-2-4.5-2A5.5 5.5 0 0 0 2 8.5c0 2.3 1.5 4.05 3 5.5l7 7Z\"/>\
</svg>";

fn render_playlist_mosaic_svg(playlist_title: &str, tiles: &[CoverAlbumTile]) -> String {
    const PALETTES: [(&str, &str); 8] = [
        ("#2e4078", "#818cf8"),
        ("#134e4a", "#2dd4bf"),
        ("#4c1d95", "#c084fc"),
        ("#831843", "#f472b6"),
        ("#7c2d12", "#fb923c"),
        ("#064e3b", "#34d399"),
        ("#1e3a8a", "#60a5fa"),
        ("#78350f", "#fbbf24"),
    ];

    // Fill 4 quadrants from the first up-to-4 distinct albums.
    let quad_indices: [usize; 4] = match tiles.len() {
        0 => [0, 0, 0, 0],
        1 => [0, 0, 0, 0],
        2 => [0, 1, 1, 0],
        3 => [0, 1, 2, 0],
        _ => [0, 1, 2, 3],
    };
    let coords: [(u32, u32); 4] = [(0, 0), (272, 0), (0, 272), (272, 272)];

    let mut body = String::with_capacity(2048);
    if tiles.is_empty() {
        let mark = xml_escape(&tile_initials(playlist_title));
        body.push_str(&format!(
            "<rect width=\"544\" height=\"544\" fill=\"#1e293b\"/>\
             <circle cx=\"272\" cy=\"236\" r=\"116\" fill=\"#38bdf8\" fill-opacity=\"0.22\"/>\
             <text x=\"272\" y=\"420\" text-anchor=\"middle\" font-family=\"system-ui,sans-serif\" font-size=\"64\" font-weight=\"600\" fill=\"#f8fafc\">{mark}</text>"
        ));
    } else {
        for (slot, &(x, y)) in coords.iter().enumerate() {
            let tile = &tiles[quad_indices[slot]];
            let hash = tile
                .album_key
                .bytes()
                .fold(0usize, |acc, b| acc.wrapping_mul(31) ^ usize::from(b));
            let (bg, accent) = PALETTES[hash % PALETTES.len()];
            let mark = xml_escape(&tile_initials(&tile.title));
            let cx = x + 136;
            let cy = y + 118;
            let ty = y + 224;
            body.push_str(&format!(
                "<g transform=\"translate({x},{y})\">\
                 <rect width=\"272\" height=\"272\" fill=\"{bg}\"/>\
                 <circle cx=\"136\" cy=\"118\" r=\"68\" fill=\"none\" stroke=\"{accent}\" stroke-opacity=\"0.42\" stroke-width=\"10\"/>\
                 <circle cx=\"136\" cy=\"118\" r=\"36\" fill=\"{accent}\" fill-opacity=\"0.25\"/>\
                 </g>\
                 <text x=\"{cx}\" y=\"{ty}\" text-anchor=\"middle\" font-family=\"system-ui,sans-serif\" font-size=\"34\" font-weight=\"600\" fill=\"#f8fafc\" fill-opacity=\"0.92\">{mark}</text>"
            ));
            let _ = cy;
        }
        // Subtle crisp divider lines between quadrants.
        body.push_str(
            "<rect x=\"271\" y=\"0\" width=\"2\" height=\"544\" fill=\"#0f172a\" fill-opacity=\"0.35\"/>\
             <rect x=\"0\" y=\"271\" width=\"544\" height=\"2\" fill=\"#0f172a\" fill-opacity=\"0.35\"/>",
        );
    }

    let safe_title = xml_escape(playlist_title);
    let album_desc = xml_escape(
        &tiles
            .iter()
            .map(|t| t.album_key.as_str())
            .collect::<Vec<_>>()
            .join(","),
    );
    format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"544\" height=\"544\" viewBox=\"0 0 544 544\">\
         <title>{safe_title}</title>\
         <desc>{album_desc}</desc>\
         {body}\
         </svg>"
    )
}

async fn playlist_cover_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Response> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let svg = blocking(move || -> ApiResult<String> {
        let conn = db.conn()?;
        if id == FAVORITES_PLAYLIST_ID {
            return Ok(FAVORITES_COVER_SVG.to_string());
        }
        if !is_valid_music_entity_id(&id) {
            return Err(ApiError::BadRequest("Invalid playlist id".into()));
        }
        require_playlist_role(&conn, &uid, &id, PlaylistRole::Viewer)?;
        let (title, kind_s, rules_json): (String, String, Option<String>) = conn.query_row(
            "SELECT title, kind, rules_json FROM music_playlists WHERE id = ?1",
            params![&id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )?;
        let kind = MusicPlaylistKind::parse(&kind_s);
        let rules = rules_json
            .as_deref()
            .and_then(|j| serde_json::from_str::<MusicSmartRules>(j).ok());
        let tiles = collect_cover_tiles_for_playlist(&conn, &uid, &id, kind, rules.as_ref())?;
        Ok(render_playlist_mosaic_svg(&title, &tiles))
    })
    .await?;

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml; charset=utf-8"),
    );
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(COVER_SVG_CSP),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::HeaderName::from_static("cross-origin-resource-policy"),
        HeaderValue::from_static("same-origin"),
    );
    Ok((StatusCode::OK, headers, svg).into_response())
}

// =============================================================================================
// Playlist Query Helpers (shared with library export)
// =============================================================================================

fn build_favorites_summary(conn: &Connection, user_id: &str) -> ApiResult<MusicPlaylistSummary> {
    let owner_name: Option<String> = conn
        .query_row(
            "SELECT display_name FROM users WHERE id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()?;
    let (cnt, dur, latest_fav): (i64, i64, Option<String>) = conn.query_row(
        "SELECT COUNT(*), COALESCE(SUM(t.duration_ms), 0), MAX(u.favorited_at)
         FROM music_track_user u
         JOIN music_tracks t ON t.id = u.track_id
         WHERE u.user_id = ?1 AND u.favorite = 1",
        params![user_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let pinned: i64 = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM music_pins WHERE user_id = ?1 AND kind = 'playlist' AND target_id = ?2)",
        params![user_id, FAVORITES_PLAYLIST_ID],
        |r| r.get(0),
    )?;
    let rev: i64 = conn
        .query_row(
            "SELECT revision FROM music_library_revision WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(1);
    let cover = format!("/api/hub/music/playlists/{FAVORITES_PLAYLIST_ID}/cover?v=heart");
    let art = Some(MusicArt {
        url: cover.clone(),
        thumb_url: Some(cover),
        tint: Some("#8c3f4d".to_string()),
    });

    Ok(MusicPlaylistSummary {
        id: FAVORITES_PLAYLIST_ID.to_string(),
        source: MusicPlaylistSource::Local,
        kind: MusicPlaylistKind::Favorites,
        title: "Favorite Songs".to_string(),
        description: "Songs you've marked as favorites.".to_string(),
        owner: owner_name,
        art,
        cover_arts: Vec::new(),
        track_count: cnt.max(0) as u32,
        duration_ms: Some(dur.max(0) as u64),
        folder_id: None,
        pinned: pinned != 0,
        collaborative: false,
        can_edit: false,
        is_owner: false,
        revision: rev,
        updated_at: latest_fav,
    })
}

fn load_db_playlist_summary(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    playlist_id: &str,
) -> ApiResult<MusicPlaylistSummary> {
    let row = conn
        .query_row(
            "SELECT p.id, p.user_id, p.kind, p.title, p.description, p.art_url, p.folder_id,
                    p.rules_json, p.collaborative, p.revision, p.updated_at, u.display_name,
                    (SELECT COUNT(*) FROM music_playlist_items i WHERE i.playlist_id = p.id) AS cnt,
                    COALESCE((SELECT SUM(t.duration_ms) FROM music_playlist_items i
                              JOIN music_tracks t ON t.id = i.track_id
                              WHERE i.playlist_id = p.id), 0) AS dur,
                    EXISTS(SELECT 1 FROM music_pins mp WHERE mp.user_id = ?2 AND mp.kind = 'playlist' AND mp.target_id = p.id) AS pinned,
                    m.role
             FROM music_playlists p
             JOIN users u ON u.id = p.user_id
             LEFT JOIN music_playlist_members m ON m.playlist_id = p.id AND m.user_id = ?2
             WHERE p.id = ?1",
            params![playlist_id, user_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, i64>(8)?,
                    r.get::<_, i64>(9)?,
                    r.get::<_, Option<String>>(10)?,
                    r.get::<_, String>(11)?,
                    r.get::<_, i64>(12)?,
                    r.get::<_, i64>(13)?,
                    r.get::<_, i64>(14)?,
                    r.get::<_, Option<String>>(15)?,
                ))
            },
        )
        .optional()?
        .ok_or_else(|| ApiError::NotFound("Playlist not found".into()))?;

    let (
        id,
        owner_id,
        kind_s,
        title,
        description,
        art_url,
        folder_id,
        rules_json,
        collaborative,
        revision,
        updated_at,
        owner_name,
        stored_cnt,
        stored_dur,
        pinned,
        member_role,
    ) = row;

    let kind = MusicPlaylistKind::parse(&kind_s);
    let rules = rules_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<MusicSmartRules>(j).ok());

    let (track_count, duration_ms) = if kind == MusicPlaylistKind::Smart {
        if let Some(ref r) = rules {
            if r.live {
                let (tids, _) = smart::evaluate_smart_track_ids(conn, user_id, r, Utc::now())?;
                let dur = sum_track_durations(conn, &tids)?;
                (tids.len() as u32, Some(dur))
            } else {
                (stored_cnt.max(0) as u32, Some(stored_dur.max(0) as u64))
            }
        } else {
            (0, Some(0))
        }
    } else {
        (stored_cnt.max(0) as u32, Some(stored_dur.max(0) as u64))
    };

    let can_edit = owner_id == user_id
        || (collaborative != 0 && matches!(member_role.as_deref(), Some("editor" | "owner")));

    // Hide owner's private folder_id from non-owner collaborators.
    let visible_folder_id = if owner_id == user_id { folder_id } else { None };

    let (art, cover_arts) = resolve_playlist_art(
        conn,
        crypto,
        user_id,
        &id,
        art_url.as_deref(),
        kind,
        rules.as_ref(),
    )?;

    Ok(MusicPlaylistSummary {
        id,
        source: MusicPlaylistSource::Local,
        kind,
        title,
        description,
        owner: Some(owner_name),
        art,
        cover_arts,
        track_count,
        duration_ms,
        folder_id: visible_folder_id,
        pinned: pinned != 0,
        collaborative: collaborative != 0,
        can_edit,
        is_owner: owner_id == user_id,
        revision,
        updated_at,
    })
}

fn sum_track_durations(conn: &Connection, track_ids: &[String]) -> ApiResult<u64> {
    if track_ids.is_empty() {
        return Ok(0);
    }
    let mut total: u64 = 0;
    for chunk in track_ids.chunks(400) {
        let placeholders = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT COALESCE(SUM(duration_ms), 0) FROM music_tracks WHERE id IN ({placeholders})"
        );
        let sum: i64 =
            conn.query_row(&sql, rusqlite::params_from_iter(chunk.iter()), |r| r.get(0))?;
        total += sum.max(0) as u64;
    }
    Ok(total)
}

pub(crate) fn list_playlists_for_user(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
) -> ApiResult<Vec<MusicPlaylistSummary>> {
    let mut stmt = conn.prepare(
        "SELECT p.id, p.kind
         FROM music_playlists p
         WHERE p.user_id = ?1
            OR EXISTS(SELECT 1 FROM music_playlist_members m WHERE m.playlist_id = p.id AND m.user_id = ?1)
         ORDER BY
            EXISTS(SELECT 1 FROM music_pins mp WHERE mp.user_id = ?1 AND mp.kind = 'playlist' AND mp.target_id = p.id) DESC,
            p.updated_at DESC, p.id ASC",
    )?;
    let rows: Vec<(String, String)> = stmt
        .query_map(params![user_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;

    let has_db_favorites = rows.iter().any(|(_, k)| k == "favorites");
    let mut out = Vec::with_capacity(rows.len() + usize::from(!has_db_favorites));
    if !has_db_favorites {
        out.push(build_favorites_summary(conn, user_id)?);
    }
    for (pid, _) in rows {
        out.push(load_db_playlist_summary(conn, crypto, user_id, &pid)?);
    }
    // Keep pinned playlists at the top, followed by built-in Favorite Songs, then most recently updated.
    out.sort_by(|a, b| {
        b.pinned
            .cmp(&a.pinned)
            .then_with(|| {
                (b.kind == MusicPlaylistKind::Favorites)
                    .cmp(&(a.kind == MusicPlaylistKind::Favorites))
            })
            .then_with(|| b.updated_at.cmp(&a.updated_at))
            .then_with(|| a.id.cmp(&b.id))
    });
    Ok(out)
}

fn decode_playlist_cursor(raw: &str) -> ApiResult<PlaylistCursor> {
    if raw.is_empty() || raw.len() > MAX_CURSOR_BYTES {
        return Err(ApiError::BadRequest("Invalid playlist cursor".into()));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .map_err(|_| ApiError::BadRequest("Invalid playlist cursor".into()))?;
    let cur: PlaylistCursor = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::BadRequest("Invalid playlist cursor".into()))?;
    if cur.v != 1 {
        return Err(ApiError::BadRequest("Invalid playlist cursor".into()));
    }
    Ok(cur)
}

fn decode_favorites_cursor(raw: &str) -> ApiResult<FavoritesCursor> {
    if raw.is_empty() || raw.len() > MAX_CURSOR_BYTES {
        return Err(ApiError::BadRequest("Invalid playlist cursor".into()));
    }
    let bytes = URL_SAFE_NO_PAD
        .decode(raw.as_bytes())
        .map_err(|_| ApiError::BadRequest("Invalid playlist cursor".into()))?;
    let cur: FavoritesCursor = serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::BadRequest("Invalid playlist cursor".into()))?;
    if cur.v != 1 {
        return Err(ApiError::BadRequest("Invalid playlist cursor".into()));
    }
    Ok(cur)
}

pub(crate) fn get_playlist_page_for_user(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    playlist_id: &str,
    cursor_raw: Option<&str>,
    limit_opt: Option<usize>,
) -> ApiResult<MusicPlaylistPage> {
    let limit = limit_opt
        .unwrap_or(DEFAULT_PLAYLIST_PAGE_LIMIT)
        .clamp(1, MAX_PLAYLIST_PAGE_LIMIT);

    if playlist_id == FAVORITES_PLAYLIST_ID {
        let summary = build_favorites_summary(conn, user_id)?;
        let cur = match cursor_raw.filter(|s| !s.is_empty()) {
            Some(c) => Some(decode_favorites_cursor(c)?),
            None => None,
        };
        let raw_rows: Vec<(String, String)> = if let Some(ref c) = cur {
            let mut stmt = conn.prepare(
                "SELECT u.track_id, COALESCE(u.favorited_at, '')
                 FROM music_track_user u
                 JOIN music_tracks t ON t.id = u.track_id
                 WHERE u.user_id = ?1 AND u.favorite = 1
                   AND (COALESCE(u.favorited_at, '') < ?2
                        OR (COALESCE(u.favorited_at, '') = ?2 AND u.track_id > ?3))
                 ORDER BY COALESCE(u.favorited_at, '') DESC, u.track_id ASC
                 LIMIT ?4",
            )?;
            let out = stmt
                .query_map(
                    params![user_id, &c.favorited_at, &c.track_id, (limit + 1) as i64],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )?
                .collect::<Result<Vec<_>, _>>()?;
            out
        } else {
            let mut stmt = conn.prepare(
                "SELECT u.track_id, COALESCE(u.favorited_at, '')
                 FROM music_track_user u
                 JOIN music_tracks t ON t.id = u.track_id
                 WHERE u.user_id = ?1 AND u.favorite = 1
                 ORDER BY COALESCE(u.favorited_at, '') DESC, u.track_id ASC
                 LIMIT ?2",
            )?;
            let out = stmt
                .query_map(params![user_id, (limit + 1) as i64], |r| {
                    Ok((r.get(0)?, r.get(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            out
        };

        let has_more = raw_rows.len() > limit;
        let kept: Vec<(String, String)> = raw_rows.into_iter().take(limit).collect();
        let next_cursor = if has_more {
            kept.last()
                .map(|(tid, fav_at)| {
                    Ok::<_, ApiError>(URL_SAFE_NO_PAD.encode(serde_json::to_vec(
                        &FavoritesCursor {
                            v: 1,
                            favorited_at: fav_at.clone(),
                            track_id: tid.clone(),
                        },
                    )?))
                })
                .transpose()?
        } else {
            None
        };
        let tids: Vec<String> = kept.iter().map(|(tid, _)| tid.clone()).collect();
        let tracks = hydrate_tracks_by_ids(conn, crypto, user_id, &tids)?;
        let items: Vec<MusicPlaylistItem> = kept
            .into_iter()
            .zip(tracks)
            .map(|((tid, fav_at), track)| MusicPlaylistItem {
                item_id: format!("fav_{tid}"),
                track,
                added_by: None,
                added_at: (!fav_at.is_empty()).then_some(fav_at),
            })
            .collect();
        return Ok(MusicPlaylistPage {
            playlist: summary,
            items,
            next_cursor,
            rules: None,
        });
    }

    if !is_valid_music_entity_id(playlist_id) {
        return Err(ApiError::BadRequest("Invalid playlist id".into()));
    }
    require_playlist_role(conn, user_id, playlist_id, PlaylistRole::Viewer)?;
    let mut summary = load_db_playlist_summary(conn, crypto, user_id, playlist_id)?;
    let rules_json: Option<String> = conn
        .query_row(
            "SELECT rules_json FROM music_playlists WHERE id = ?1",
            params![playlist_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    let rules = rules_json
        .as_deref()
        .and_then(|j| serde_json::from_str::<MusicSmartRules>(j).ok());

    if summary.kind == MusicPlaylistKind::Smart {
        if let Some(ref r) = rules {
            if r.live {
                let (tracks, _) =
                    smart::evaluate_smart_playlist(conn, crypto, user_id, r, Utc::now())?;
                summary.track_count = tracks.len() as u32;
                summary.duration_ms = Some(tracks.iter().filter_map(|t| t.duration_ms).sum());
                let items = tracks
                    .into_iter()
                    .map(|track| {
                        let item_id = format!("smart_{playlist_id}_{}", track.track_ref);
                        let added_at = track.added_at.clone();
                        MusicPlaylistItem {
                            item_id,
                            track,
                            added_by: None,
                            added_at,
                        }
                    })
                    .collect();
                return Ok(MusicPlaylistPage {
                    playlist: summary,
                    items,
                    next_cursor: None,
                    rules,
                });
            }
        }
    }

    let cur = match cursor_raw.filter(|s| !s.is_empty()) {
        Some(c) => Some(decode_playlist_cursor(c)?),
        None => None,
    };

    type RawItem = (String, String, i64, Option<String>, Option<UserSummary>);
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<RawItem> {
        let added_by = match r.get::<_, Option<String>>(4)? {
            Some(uid) => {
                let has_avatar = r
                    .get::<_, Option<String>>(8)?
                    .is_some_and(|tag| !tag.trim().is_empty());
                let avatar_url = has_avatar.then(|| format!("/api/hub/users/{uid}/avatar"));
                Some(UserSummary {
                    id: uid,
                    username: r.get::<_, Option<String>>(5)?.unwrap_or_default(),
                    display_name: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                    is_admin: r.get::<_, Option<i64>>(7)?.unwrap_or(0) != 0,
                    has_avatar,
                    avatar_url,
                })
            }
            None => None,
        };
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Option<String>>(3)?,
            added_by,
        ))
    };

    let raw_items: Vec<RawItem> = if let Some(ref c) = cur {
        let mut stmt = conn.prepare(
            "SELECT i.id, i.track_id, i.sort_key, i.added_at,
                    u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag
             FROM music_playlist_items i
             LEFT JOIN users u ON u.id = i.added_by
             WHERE i.playlist_id = ?1
               AND (i.sort_key > ?2 OR (i.sort_key = ?2 AND i.id > ?3))
             ORDER BY i.sort_key ASC, i.id ASC
             LIMIT ?4",
        )?;
        let out = stmt
            .query_map(
                params![playlist_id, c.sort_key, &c.item_id, (limit + 1) as i64],
                map_row,
            )?
            .collect::<Result<Vec<_>, _>>()?;
        out
    } else {
        let mut stmt = conn.prepare(
            "SELECT i.id, i.track_id, i.sort_key, i.added_at,
                    u.id, u.username, u.display_name, u.is_admin, u.primary_image_tag
             FROM music_playlist_items i
             LEFT JOIN users u ON u.id = i.added_by
             WHERE i.playlist_id = ?1
             ORDER BY i.sort_key ASC, i.id ASC
             LIMIT ?2",
        )?;
        let out = stmt
            .query_map(params![playlist_id, (limit + 1) as i64], map_row)?
            .collect::<Result<Vec<_>, _>>()?;
        out
    };

    let has_more = raw_items.len() > limit;
    let kept: Vec<RawItem> = raw_items.into_iter().take(limit).collect();
    let next_cursor = if has_more {
        kept.last()
            .map(|(item_id, _, sort_key, _, _)| {
                Ok::<_, ApiError>(URL_SAFE_NO_PAD.encode(serde_json::to_vec(&PlaylistCursor {
                    v: 1,
                    sort_key: *sort_key,
                    item_id: item_id.clone(),
                })?))
            })
            .transpose()?
    } else {
        None
    };

    let tids: Vec<String> = kept.iter().map(|(_, tid, _, _, _)| tid.clone()).collect();
    let tracks = hydrate_tracks_by_ids(conn, crypto, user_id, &tids)?;
    let items: Vec<MusicPlaylistItem> = kept
        .into_iter()
        .zip(tracks)
        .map(
            |((item_id, _, _, added_at, added_by), track)| MusicPlaylistItem {
                item_id,
                track,
                added_by,
                added_at,
            },
        )
        .collect();

    Ok(MusicPlaylistPage {
        playlist: summary,
        items,
        next_cursor,
        rules,
    })
}

// =============================================================================================
// Playlist CRUD, Item Add/Delete, Reorder (optimistic 409) & Smart Preview Handlers
// =============================================================================================

async fn list_playlists_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<Vec<MusicPlaylistSummary>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let list = blocking(move || {
        let conn = db.conn()?;
        list_playlists_for_user(&conn, &crypto, &uid)
    })
    .await?;
    Ok(Json(list))
}

/// Playlists that live on YouTube Music (`RDCLAK5uy_...`, `PL...`, `OLAK5uy_...`). McHub's own ids
/// are `pl_...` and [`FAVORITES_PLAYLIST_ID`].
fn is_youtube_music_playlist_id(id: &str) -> bool {
    is_valid_music_entity_id(id) && id != FAVORITES_PLAYLIST_ID && !id.starts_with("pl_")
}

/// One page of a YouTube Music playlist. Follow-up pages carry songs only, so the title, owner and
/// cover come from the (cached) first page.
async fn youtube_music_playlist_page(
    state: &Arc<AppState>,
    user_id: &str,
    id: &str,
    cursor: Option<&str>,
) -> ApiResult<MusicPlaylistPage> {
    let cursor = cursor.map(str::trim).filter(|c| !c.is_empty());
    let mut page = catalog::ytm_playlist_page(state, user_id, id, cursor, Lane::Foreground).await?;
    if cursor.is_some() && page.playlist.title.is_empty() {
        page.playlist = catalog::ytm_playlist_page(state, user_id, id, None, Lane::Foreground)
            .await?
            .playlist;
    }
    Ok(page)
}

async fn get_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Query(q): Query<PlaylistItemsQuery>,
) -> ApiResult<Json<MusicPlaylistPage>> {
    if is_youtube_music_playlist_id(&id) {
        return Ok(Json(
            youtube_music_playlist_page(&state, &auth.user_id, &id, q.cursor.as_deref()).await?,
        ));
    }
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || {
        let conn = db.conn()?;
        get_playlist_page_for_user(
            &conn,
            &crypto,
            &uid,
            &id,
            q.cursor.as_deref(),
            q.limit.map(|v| v as usize),
        )
    })
    .await?;
    Ok(Json(page))
}

fn populate_smart_snapshot_tx(
    tx: &Transaction<'_>,
    user_id: &str,
    playlist_id: &str,
    rules: &MusicSmartRules,
    now: &str,
) -> ApiResult<()> {
    tx.execute(
        "DELETE FROM music_playlist_items WHERE playlist_id = ?1",
        params![playlist_id],
    )?;
    let (track_ids, _) = smart::evaluate_smart_track_ids(tx, user_id, rules, Utc::now())?;
    for (idx, tid) in track_ids.iter().enumerate() {
        let item_id = format!("pli_{}", uuid::Uuid::new_v4().simple());
        tx.execute(
            "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![&item_id, playlist_id, tid, ((idx + 1) * 1024) as i64, user_id, now],
        )?;
    }
    Ok(())
}

async fn create_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Json(req): Json<MusicCreatePlaylistRequest>,
) -> ApiResult<(StatusCode, Json<MusicPlaylistSummary>)> {
    if req.title.chars().count() > MUSIC_PLAYLIST_MAX_TITLE_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Playlist title exceeds {MUSIC_PLAYLIST_MAX_TITLE_CHARS} characters"
        )));
    }
    let title = clean_text(&req.title, MUSIC_PLAYLIST_MAX_TITLE_CHARS);
    if title.is_empty() {
        return Err(ApiError::BadRequest("Playlist title is required".into()));
    }
    if req.description.chars().count() > MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Playlist description exceeds {MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS} characters"
        )));
    }
    let description = clean_text(&req.description, MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS);

    if !matches!(req.kind, MusicPlaylistKind::User | MusicPlaylistKind::Smart) {
        return Err(ApiError::BadRequest(
            "Only user and smart playlists can be created".into(),
        ));
    }
    if req.kind == MusicPlaylistKind::Smart && req.collaborative {
        return Err(ApiError::BadRequest(
            "Smart playlists cannot be collaborative".into(),
        ));
    }
    if req.track_refs.len() > MUSIC_PLAYLIST_ADD_BATCH_MAX {
        return Err(ApiError::BadRequest(format!(
            "At most {MUSIC_PLAYLIST_ADD_BATCH_MAX} initial tracks per request"
        )));
    }

    let rules_json = if req.kind == MusicPlaylistKind::Smart {
        let rules = req.rules.as_ref().ok_or_else(|| {
            ApiError::BadRequest("Smart playlists require a rules definition".into())
        })?;
        smart::validate_rules(rules)?;
        Some(serde_json::to_string(rules)?)
    } else {
        None
    };

    let folder_id = req
        .folder_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref fid) = folder_id {
        if !is_valid_music_entity_id(fid) {
            return Err(ApiError::BadRequest("Invalid folder id".into()));
        }
    }

    // Resolve initial track refs (for user playlists) before opening the write tx.
    let mut initial_track_ids = Vec::new();
    if req.kind == MusicPlaylistKind::User {
        initial_track_ids = ensure_canonical_tracks(&state, &req.track_refs).await?;
    }

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let kind = req.kind;
    let collaborative = req.collaborative;
    let rules_opt = req.rules;
    let (summary, lib_rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Create playlist tx failed: {e}")))?;

        let count: i64 = tx.query_row(
            "SELECT COUNT(*) FROM music_playlists WHERE user_id = ?1",
            params![&uid],
            |r| r.get(0),
        )?;
        if count as usize >= MUSIC_MAX_PLAYLISTS_PER_USER {
            return Err(ApiError::BadRequest(format!(
                "Playlist limit reached (max {MUSIC_MAX_PLAYLISTS_PER_USER})"
            )));
        }

        if let Some(ref fid) = folder_id {
            verify_folder_owner(&tx, &uid, fid)?;
        }

        let pid = format!("pl_{}", uuid::Uuid::new_v4().simple());
        let now = now_iso();
        tx.execute(
            "INSERT INTO music_playlists (
                 id, user_id, kind, title, description, art_url, folder_id, rules_json,
                 source_playlist_id, collaborative, invite_code, revision, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7, NULL, ?8, NULL, 1, ?9, ?9)",
            params![
                &pid,
                &uid,
                kind.as_str(),
                &title,
                &description,
                folder_id.as_deref(),
                rules_json.as_deref(),
                i64::from(collaborative),
                &now,
            ],
        )?;

        if collaborative {
            tx.execute(
                "INSERT OR IGNORE INTO music_playlist_members (playlist_id, user_id, role, joined_at)
                 VALUES (?1, ?2, 'owner', ?3)",
                params![&pid, &uid, &now],
            )?;
        }

        if kind == MusicPlaylistKind::User {
            for (idx, tid) in initial_track_ids.iter().enumerate() {
                let item_id = format!("pli_{}", uuid::Uuid::new_v4().simple());
                tx.execute(
                    "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![&item_id, &pid, tid, ((idx + 1) * 1024) as i64, &uid, &now],
                )?;
            }
        } else if let Some(ref r) = rules_opt {
            if !r.live {
                populate_smart_snapshot_tx(&tx, &uid, &pid, r, &now)?;
            }
        }

        let lib_rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;

        let summary = load_db_playlist_summary(&conn, &crypto, &uid, &pid)?;
        Ok((summary, lib_rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: lib_rev },
    );
    broadcast_playlist_changed(
        &state,
        &summary.id,
        summary.revision,
        std::slice::from_ref(&auth.user_id),
    );
    Ok((StatusCode::CREATED, Json(summary)))
}

async fn update_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Json(req): Json<MusicUpdatePlaylistRequest>,
) -> ApiResult<Json<MusicPlaylistSummary>> {
    if id == FAVORITES_PLAYLIST_ID {
        return Err(ApiError::Forbidden(
            "The built-in Favorite Songs playlist cannot be modified".into(),
        ));
    }
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid playlist id".into()));
    }
    let clean_title = match req.title {
        Some(ref raw) => {
            if raw.chars().count() > MUSIC_PLAYLIST_MAX_TITLE_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Playlist title exceeds {MUSIC_PLAYLIST_MAX_TITLE_CHARS} characters"
                )));
            }
            let t = clean_text(raw, MUSIC_PLAYLIST_MAX_TITLE_CHARS);
            if t.is_empty() {
                return Err(ApiError::BadRequest(
                    "Playlist title cannot be empty".into(),
                ));
            }
            Some(t)
        }
        None => None,
    };
    let clean_desc = match req.description {
        Some(ref raw) => {
            if raw.chars().count() > MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Playlist description exceeds {MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS} characters"
                )));
            }
            Some(clean_text(raw, MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS))
        }
        None => None,
    };
    if let Some(Some(ref fid)) = req.folder_id {
        if !fid.trim().is_empty() && !is_valid_music_entity_id(fid.trim()) {
            return Err(ApiError::BadRequest("Invalid folder id".into()));
        }
    }
    if let Some(ref rules) = req.rules {
        smart::validate_rules(rules)?;
    }

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let pid = id.clone();
    let (summary, audience, lib_revs) = blocking(move || -> ApiResult<_> {
        let mut removed: Vec<String> = Vec::new();
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Update playlist tx failed: {e}")))?;

        require_playlist_role(&tx, &uid, &pid, PlaylistRole::Owner)?;
        let kind_s: String = tx.query_row(
            "SELECT kind FROM music_playlists WHERE id = ?1",
            params![&pid],
            |r| r.get(0),
        )?;
        let kind = MusicPlaylistKind::parse(&kind_s);
        if kind == MusicPlaylistKind::Favorites || kind == MusicPlaylistKind::Mix {
            return Err(ApiError::Forbidden(
                "This playlist cannot be edited".into(),
            ));
        }

        let now = now_iso();
        if let Some(ref title) = clean_title {
            tx.execute(
                "UPDATE music_playlists SET title = ?2 WHERE id = ?1",
                params![&pid, title],
            )?;
        }
        if let Some(ref desc) = clean_desc {
            tx.execute(
                "UPDATE music_playlists SET description = ?2 WHERE id = ?1",
                params![&pid, desc],
            )?;
        }
        if let Some(folder_change) = req.folder_id {
            let next_folder = folder_change
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(fid) = next_folder {
                verify_folder_owner(&tx, &uid, fid)?;
            }
            tx.execute(
                "UPDATE music_playlists SET folder_id = ?2 WHERE id = ?1",
                params![&pid, next_folder],
            )?;
        }
        if let Some(collab) = req.collaborative {
            if kind != MusicPlaylistKind::User && collab {
                return Err(ApiError::BadRequest(
                    "Only regular user playlists can be collaborative".into(),
                ));
            }
            tx.execute(
                "UPDATE music_playlists SET collaborative = ?2 WHERE id = ?1",
                params![&pid, i64::from(collab)],
            )?;
            if collab {
                tx.execute(
                    "INSERT OR IGNORE INTO music_playlist_members (playlist_id, user_id, role, joined_at)
                     VALUES (?1, ?2, 'owner', ?3)",
                    params![&pid, &uid, &now],
                )?;
            } else {
                // An old invite link must not work again when collaboration comes back.
                tx.execute(
                    "UPDATE music_playlists SET invite_code = NULL, invite_expires_at = NULL
                     WHERE id = ?1",
                    params![&pid],
                )?;
                // Nobody could see or remove the members of a playlist that is not shared.
                let mut stmt = tx.prepare(
                    "DELETE FROM music_playlist_members
                     WHERE playlist_id = ?1 AND user_id != ?2 RETURNING user_id",
                )?;
                removed = stmt
                    .query_map(params![&pid, &uid], |r| r.get::<_, String>(0))?
                    .collect::<Result<Vec<_>, _>>()?;
            }
        }
        if let Some(ref rules) = req.rules {
            if kind != MusicPlaylistKind::Smart {
                return Err(ApiError::BadRequest(
                    "Rules can only be updated on a smart playlist".into(),
                ));
            }
            let rj = serde_json::to_string(rules)?;
            tx.execute(
                "UPDATE music_playlists SET rules_json = ?2 WHERE id = ?1",
                params![&pid, &rj],
            )?;
            if !rules.live {
                populate_smart_snapshot_tx(&tx, &uid, &pid, rules, &now)?;
            } else {
                tx.execute(
                    "DELETE FROM music_playlist_items WHERE playlist_id = ?1",
                    params![&pid],
                )?;
            }
        }

        tx.execute(
            "UPDATE music_playlists SET revision = revision + 1, updated_at = ?2 WHERE id = ?1",
            params![&pid, &now],
        )?;
        let mut audience = playlist_audience_user_ids(&tx, &pid)?;
        let mut lib_revs = vec![(uid.clone(), store::bump_library_revision(&tx, &uid)?)];
        for member in removed {
            lib_revs.push((member.clone(), store::bump_library_revision(&tx, &member)?));
            audience.push(member);
        }
        tx.commit()?;

        let summary = load_db_playlist_summary(&conn, &crypto, &uid, &pid)?;
        Ok((summary, audience, lib_revs))
    })
    .await?;

    for (user_id, revision) in lib_revs {
        state
            .chat
            .send_to_user(&user_id, WsServerEvent::MusicLibraryChanged { revision });
    }
    broadcast_playlist_changed(&state, &summary.id, summary.revision, &audience);
    Ok(Json(summary))
}

async fn delete_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if id == FAVORITES_PLAYLIST_ID {
        return Err(ApiError::Forbidden(
            "The built-in Favorite Songs playlist cannot be deleted".into(),
        ));
    }
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid playlist id".into()));
    }

    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let pid = id.clone();
    let (audience, next_rev, lib_rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Delete playlist tx failed: {e}")))?;

        require_playlist_role(&tx, &uid, &pid, PlaylistRole::Owner)?;
        let cur_rev: i64 = tx.query_row(
            "SELECT revision FROM music_playlists WHERE id = ?1",
            params![&pid],
            |r| r.get(0),
        )?;
        let audience = playlist_audience_user_ids(&tx, &pid)?;

        tx.execute(
            "DELETE FROM music_pins WHERE kind = 'playlist' AND target_id = ?1",
            params![&pid],
        )?;
        tx.execute("DELETE FROM music_playlists WHERE id = ?1", params![&pid])?;
        let lib_rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        Ok((audience, cur_rev + 1, lib_rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: lib_rev },
    );
    broadcast_playlist_changed(&state, &id, next_rev, &audience);
    Ok(Json(json!({ "removed": true })))
}

async fn add_playlist_items_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Json(req): Json<MusicPlaylistAddItemsRequest>,
) -> ApiResult<Json<MusicPlaylistPage>> {
    if req.track_refs.is_empty() {
        return Err(ApiError::BadRequest(
            "At least one track ref is required".into(),
        ));
    }
    if req.track_refs.len() > MUSIC_PLAYLIST_ADD_BATCH_MAX {
        return Err(ApiError::BadRequest(format!(
            "At most {MUSIC_PLAYLIST_ADD_BATCH_MAX} tracks can be added in one request"
        )));
    }
    for tref in &req.track_refs {
        if !is_valid_music_track_ref(tref) {
            return Err(ApiError::BadRequest(format!(
                "Invalid track reference '{tref}'"
            )));
        }
    }

    // Fast-fail permission & kind check before minting any tracks.
    if id != FAVORITES_PLAYLIST_ID {
        if !is_valid_music_entity_id(&id) {
            return Err(ApiError::BadRequest("Invalid playlist id".into()));
        }
        let db = state.db.clone();
        let uid = auth.user_id.clone();
        let pid = id.clone();
        blocking(move || -> ApiResult<()> {
            let conn = db.conn()?;
            require_playlist_role(&conn, &uid, &pid, PlaylistRole::Editor)?;
            let kind_s: String = conn.query_row(
                "SELECT kind FROM music_playlists WHERE id = ?1",
                params![&pid],
                |r| r.get(0),
            )?;
            if kind_s != "user" {
                return Err(ApiError::BadRequest(
                    "Songs cannot be added manually to this playlist".into(),
                ));
            }
            Ok(())
        })
        .await?;
    }

    let resolved_ids = ensure_canonical_tracks(&state, &req.track_refs).await?;

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let pid = id.clone();

    if id == FAVORITES_PLAYLIST_ID {
        let (page, rev) = blocking(move || -> ApiResult<_> {
            let mut conn = db.conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| ApiError::Internal(format!("Favorites add tx failed: {e}")))?;
            let now = now_iso();
            let add_to_lib = user_add_favorites_to_library(&tx, &uid)?;
            for tid in &resolved_ids {
                tx.execute(
                    "INSERT INTO music_track_user (user_id, track_id, favorite, favorited_at)
                     VALUES (?1, ?2, 1, ?3)
                     ON CONFLICT(user_id, track_id) DO UPDATE SET
                         favorite = 1,
                         favorited_at = excluded.favorited_at",
                    params![&uid, tid, &now],
                )?;
                if add_to_lib {
                    add_track_to_user_library_tx(&tx, &uid, tid, &now)?;
                }
            }
            let rev = store::bump_library_revision(&tx, &uid)?;
            tx.commit()?;
            let page = get_playlist_page_for_user(
                &conn,
                &crypto,
                &uid,
                FAVORITES_PLAYLIST_ID,
                None,
                None,
            )?;
            Ok((page, rev))
        })
        .await?;
        state.chat.send_to_user(
            &auth.user_id,
            WsServerEvent::MusicLibraryChanged { revision: rev },
        );
        broadcast_playlist_changed(
            &state,
            FAVORITES_PLAYLIST_ID,
            rev,
            std::slice::from_ref(&auth.user_id),
        );
        return Ok(Json(page));
    }

    let (page, audience) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Playlist add items tx failed: {e}")))?;

        require_playlist_role(&tx, &uid, &pid, PlaylistRole::Editor)?;
        let kind_s: String = tx.query_row(
            "SELECT kind FROM music_playlists WHERE id = ?1",
            params![&pid],
            |r| r.get(0),
        )?;
        if kind_s != "user" {
            return Err(ApiError::BadRequest(
                "Songs cannot be added manually to this playlist".into(),
            ));
        }

        let (existing_count, mut max_sort): (i64, i64) = tx.query_row(
            "SELECT COUNT(*), COALESCE(MAX(sort_key), 0)
             FROM music_playlist_items WHERE playlist_id = ?1",
            params![&pid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if (existing_count as usize) + resolved_ids.len() > MUSIC_PLAYLIST_MAX_ITEMS {
            return Err(ApiError::BadRequest(format!(
                "Playlist cannot exceed {MUSIC_PLAYLIST_MAX_ITEMS} songs"
            )));
        }

        let now = now_iso();
        for tid in &resolved_ids {
            max_sort += 1024;
            let item_id = format!("pli_{}", uuid::Uuid::new_v4().simple());
            tx.execute(
                "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![&item_id, &pid, tid, max_sort, &uid, &now],
            )?;
        }

        tx.execute(
            "UPDATE music_playlists SET revision = revision + 1, updated_at = ?2 WHERE id = ?1",
            params![&pid, &now],
        )?;
        let audience = playlist_audience_user_ids(&tx, &pid)?;
        tx.commit()?;

        let page = get_playlist_page_for_user(&conn, &crypto, &uid, &pid, None, None)?;
        Ok((page, audience))
    })
    .await?;

    broadcast_playlist_changed(&state, &page.playlist.id, page.playlist.revision, &audience);
    Ok(Json(page))
}

async fn remove_playlist_item_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path((id, item_id)): Path<(String, String)>,
) -> ApiResult<Json<Value>> {
    let (_, revision) = remove_playlist_items(&state, &auth.user_id, &id, vec![item_id]).await?;
    Ok(Json(json!({ "removed": true, "revision": revision })))
}

#[derive(Debug, Deserialize)]
struct RemovePlaylistItemsRequest {
    item_ids: Vec<String>,
}

/// Removes several songs with one new revision and one update for everybody else.
async fn remove_playlist_items_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Json(req): Json<RemovePlaylistItemsRequest>,
) -> ApiResult<Json<Value>> {
    if req.item_ids.is_empty() || req.item_ids.len() > MUSIC_PLAYLIST_ADD_BATCH_MAX {
        return Err(ApiError::BadRequest(format!(
            "Between 1 and {MUSIC_PLAYLIST_ADD_BATCH_MAX} songs can be removed in one request"
        )));
    }
    let (removed, revision) =
        remove_playlist_items(&state, &auth.user_id, &id, req.item_ids).await?;
    Ok(Json(json!({ "removed": removed, "revision": revision })))
}

/// Returns how many of `item_ids` were removed and the new revision. Ids that are gone already are
/// skipped; it is an error only when none of them was there.
async fn remove_playlist_items(
    state: &Arc<AppState>,
    user_id: &str,
    id: &str,
    item_ids: Vec<String>,
) -> ApiResult<(usize, i64)> {
    if item_ids.iter().any(|item| !is_valid_music_entity_id(item)) {
        return Err(ApiError::BadRequest("Invalid playlist item id".into()));
    }

    let db = state.db.clone();
    let uid = user_id.to_string();

    if id == FAVORITES_PLAYLIST_ID {
        let (removed, rev) = blocking(move || -> ApiResult<_> {
            let mut conn = db.conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| ApiError::Internal(format!("Favorites remove tx failed: {e}")))?;
            let mut removed = 0;
            for item in &item_ids {
                removed += tx.execute(
                    "UPDATE music_track_user SET favorite = 0, favorited_at = NULL
                     WHERE user_id = ?1 AND track_id = ?2 AND favorite = 1",
                    params![&uid, item.strip_prefix("fav_").unwrap_or(item)],
                )?;
            }
            if removed == 0 {
                return Err(ApiError::NotFound("Favorite song not found".into()));
            }
            let rev = store::bump_library_revision(&tx, &uid)?;
            tx.commit()?;
            Ok((removed, rev))
        })
        .await?;
        state.chat.send_to_user(
            user_id,
            WsServerEvent::MusicLibraryChanged { revision: rev },
        );
        broadcast_playlist_changed(state, FAVORITES_PLAYLIST_ID, rev, &[user_id.to_string()]);
        return Ok((removed, rev));
    }

    if !is_valid_music_entity_id(id) {
        return Err(ApiError::BadRequest("Invalid playlist id".into()));
    }

    let pid = id.to_string();
    let (removed, new_rev, audience) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Playlist remove item tx failed: {e}")))?;

        require_playlist_role(&tx, &uid, &pid, PlaylistRole::Editor)?;
        let kind_s: String = tx.query_row(
            "SELECT kind FROM music_playlists WHERE id = ?1",
            params![&pid],
            |r| r.get(0),
        )?;
        if kind_s != "user" {
            return Err(ApiError::BadRequest(
                "Songs cannot be removed manually from this playlist".into(),
            ));
        }

        let mut removed = 0;
        for item in &item_ids {
            removed += tx.execute(
                "DELETE FROM music_playlist_items WHERE id = ?1 AND playlist_id = ?2",
                params![item, &pid],
            )?;
        }
        if removed == 0 {
            return Err(ApiError::NotFound("Playlist item not found".into()));
        }

        let now = now_iso();
        let new_rev: i64 = tx.query_row(
            "UPDATE music_playlists
             SET revision = revision + 1, updated_at = ?2
             WHERE id = ?1
             RETURNING revision",
            params![&pid, &now],
            |r| r.get(0),
        )?;
        let audience = playlist_audience_user_ids(&tx, &pid)?;
        tx.commit()?;
        Ok((removed, new_rev, audience))
    })
    .await?;

    broadcast_playlist_changed(state, id, new_rev, &audience);
    Ok((removed, new_rev))
}

async fn reorder_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Json(req): Json<MusicPlaylistReorderRequest>,
) -> ApiResult<Json<MusicPlaylistPage>> {
    if id == FAVORITES_PLAYLIST_ID {
        return Err(ApiError::Forbidden(
            "The built-in Favorite Songs playlist cannot be reordered".into(),
        ));
    }
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid playlist id".into()));
    }
    if req.item_ids.len() > MUSIC_PLAYLIST_MAX_ITEMS {
        return Err(ApiError::BadRequest(format!(
            "Too many playlist items (max {MUSIC_PLAYLIST_MAX_ITEMS})"
        )));
    }
    let mut unique_req: HashSet<&str> = HashSet::with_capacity(req.item_ids.len());
    for iid in &req.item_ids {
        if !is_valid_music_entity_id(iid) || !unique_req.insert(iid.as_str()) {
            return Err(ApiError::BadRequest(
                "item_ids must contain distinct valid playlist item ids".into(),
            ));
        }
    }

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let pid = id.clone();

    let (page, audience) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Playlist reorder tx failed: {e}")))?;

        require_playlist_role(&tx, &uid, &pid, PlaylistRole::Editor)?;
        let (kind_s, current_rev): (String, i64) = tx.query_row(
            "SELECT kind, revision FROM music_playlists WHERE id = ?1",
            params![&pid],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        if kind_s != "user" {
            return Err(ApiError::BadRequest(
                "Only user playlists can be reordered".into(),
            ));
        }

        // Optimistic concurrency control: stale revision -> 409 Conflict!
        if current_rev != req.revision {
            return Err(ApiError::with_code(
                StatusCode::CONFLICT,
                "revision_conflict",
                format!(
                    "Playlist revision conflict: expected {current_rev}, got {}",
                    req.revision
                ),
            ));
        }

        let existing_ids: HashSet<String> = {
            let mut stmt =
                tx.prepare("SELECT id FROM music_playlist_items WHERE playlist_id = ?1")?;
            let out = stmt
                .query_map(params![&pid], |r| r.get::<_, String>(0))?
                .collect::<Result<HashSet<_>, _>>()?;
            out
        };

        if existing_ids.len() != req.item_ids.len()
            || !req.item_ids.iter().all(|iid| existing_ids.contains(iid))
        {
            return Err(ApiError::BadRequest(
                "item_ids must contain every current item in the playlist exactly once".into(),
            ));
        }

        {
            let mut update_stmt = tx.prepare(
                "UPDATE music_playlist_items SET sort_key = ?1 WHERE id = ?2 AND playlist_id = ?3",
            )?;
            for (idx, iid) in req.item_ids.iter().enumerate() {
                update_stmt.execute(params![((idx + 1) * 1024) as i64, iid, &pid])?;
            }
        }

        let now = now_iso();
        tx.execute(
            "UPDATE music_playlists SET revision = revision + 1, updated_at = ?2 WHERE id = ?1",
            params![&pid, &now],
        )?;
        let audience = playlist_audience_user_ids(&tx, &pid)?;
        tx.commit()?;

        let page = get_playlist_page_for_user(&conn, &crypto, &uid, &pid, None, None)?;
        Ok((page, audience))
    })
    .await?;

    broadcast_playlist_changed(&state, &page.playlist.id, page.playlist.revision, &audience);
    Ok(Json(page))
}

async fn smart_preview_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Json(rules): Json<MusicSmartRules>,
) -> ApiResult<Json<MusicLibraryPage<MusicTrack>>> {
    smart::validate_rules(&rules)?;
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let page = blocking(move || -> ApiResult<_> {
        let conn = db.conn()?;
        let (items, total) =
            smart::evaluate_smart_playlist(&conn, &crypto, &uid, &rules, Utc::now())?;
        Ok(MusicLibraryPage {
            items,
            total,
            buckets: Vec::new(),
            next_cursor: None,
        })
    })
    .await?;
    Ok(Json(page))
}

// =============================================================================================
// Public Playlist Import Handlers
// =============================================================================================

async fn import_playlist_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Json(req): Json<MusicPlaylistImportRequest>,
) -> ApiResult<(StatusCode, Json<MusicPlaylistImportJob>)> {
    let job = importer::start_import_job(state, auth.user_id, req).await?;
    Ok((StatusCode::ACCEPTED, Json(job)))
}

async fn get_import_job_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(job_id): Path<String>,
) -> ApiResult<Json<MusicPlaylistImportJob>> {
    let job = importer::get_import_job(&state, &auth.user_id, &job_id)?;
    Ok(Json(job))
}

async fn list_imports_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<Vec<MusicPlaylistImportJob>>> {
    let mut jobs = importer::list_import_jobs(&state, &auth.user_id);
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let persisted = blocking(move || -> ApiResult<Vec<MusicPlaylistImportJob>> {
        let conn = db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT p.id, p.source_playlist_id, p.title, p.created_at, p.updated_at,
                    (SELECT COUNT(*) FROM music_playlist_items i WHERE i.playlist_id = p.id) AS cnt,
                    p.import_total
             FROM music_playlists p
             WHERE p.user_id = ?1
               AND p.source_playlist_id IS NOT NULL
               AND TRIM(p.source_playlist_id) != ''
             ORDER BY p.updated_at DESC, p.id ASC",
        )?;
        let rows = stmt.query_map(params![&uid], |r| {
            let pid: String = r.get(0)?;
            let src_id: String = r.get(1)?;
            let title: String = r.get(2)?;
            let created_at: String = r.get(3)?;
            let updated_at: String = r.get(4)?;
            let cnt: u32 = r.get::<_, i64>(5)?.max(0) as u32;
            // Still set although no import is running: McHub was stopped in the middle of it.
            let unfinished: Option<u32> = r.get(6)?;
            Ok(MusicPlaylistImportJob {
                job_id: format!("db_{pid}"),
                playlist_id: Some(pid),
                source_playlist_id: src_id,
                title,
                status: match unfinished {
                    Some(_) => MusicPlaylistImportStatus::Failed,
                    None => MusicPlaylistImportStatus::Completed,
                },
                imported_tracks: cnt,
                total_tracks: match unfinished {
                    Some(total) => (total > 0).then_some(total),
                    None => Some(cnt),
                },
                skipped_tracks: 0,
                pages_fetched: 1,
                error: unfinished.map(|_| {
                    "The import stopped before all songs were in. Import the playlist again."
                        .to_string()
                }),
                created_at,
                updated_at,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    })
    .await?;

    let known_pids: HashSet<String> = jobs.iter().filter_map(|j| j.playlist_id.clone()).collect();
    for item in persisted {
        if item
            .playlist_id
            .as_ref()
            .is_some_and(|pid| !known_pids.contains(pid))
        {
            jobs.push(item);
        }
    }
    Ok(Json(jobs))
}

// =============================================================================================
// Nested Playlist Folders CRUD (cycle-safe & depth-capped)
// =============================================================================================

pub(crate) fn list_folders_for_user(
    conn: &Connection,
    user_id: &str,
) -> ApiResult<Vec<MusicPlaylistFolder>> {
    let mut stmt = conn.prepare(
        "SELECT f.id, f.parent_id, f.title, f.sort_key,
                (SELECT COUNT(*) FROM music_playlists p WHERE p.folder_id = f.id AND p.user_id = f.user_id) AS cnt
         FROM music_playlist_folders f
         WHERE f.user_id = ?1
         ORDER BY f.sort_key ASC, lower(f.title) ASC, f.id ASC",
    )?;
    let rows = stmt.query_map(params![user_id], |r| {
        Ok(MusicPlaylistFolder {
            id: r.get(0)?,
            parent_id: r.get(1)?,
            title: r.get(2)?,
            sort_key: r.get(3)?,
            playlist_count: r.get::<_, i64>(4)?.max(0) as u32,
        })
    })?;
    rows.collect::<Result<Vec<_>, _>>().map_err(ApiError::from)
}

fn load_user_folder_tree(
    conn: &Connection,
    user_id: &str,
) -> ApiResult<HashMap<String, Option<String>>> {
    let mut stmt =
        conn.prepare("SELECT id, parent_id FROM music_playlist_folders WHERE user_id = ?1")?;
    let mut map = HashMap::new();
    let rows = stmt.query_map(params![user_id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?))
    })?;
    for row in rows {
        let (id, parent_id) = row?;
        map.insert(id, parent_id);
    }
    Ok(map)
}

fn validate_folder_parent(
    tree: &HashMap<String, Option<String>>,
    folder_id: Option<&str>,
    new_parent_id: &str,
) -> ApiResult<()> {
    if !tree.contains_key(new_parent_id) {
        return Err(ApiError::NotFound("Parent folder not found".into()));
    }
    if folder_id == Some(new_parent_id) {
        return Err(ApiError::BadRequest(
            "A folder cannot be moved into itself".into(),
        ));
    }

    // Walk ancestors of `new_parent_id` to detect cycles and enforce max nesting depth.
    let mut depth = 1usize;
    let mut cur = Some(new_parent_id);
    let mut visited: HashSet<&str> = HashSet::new();
    while let Some(cid) = cur {
        if !visited.insert(cid) {
            return Err(ApiError::BadRequest(
                "Folder hierarchy cycle detected".into(),
            ));
        }
        if folder_id == Some(cid) {
            return Err(ApiError::BadRequest(
                "Moving this folder would create a cycle".into(),
            ));
        }
        depth += 1;
        if depth > MUSIC_FOLDER_MAX_DEPTH {
            return Err(ApiError::BadRequest(format!(
                "Folder nesting cannot exceed {MUSIC_FOLDER_MAX_DEPTH} levels"
            )));
        }
        cur = tree.get(cid).and_then(|p| p.as_deref());
    }

    // Also compute the subtree height below `folder_id` so moving a nested folder doesn't exceed max depth.
    if let Some(fid) = folder_id {
        let sub_height = subtree_height(tree, fid);
        if depth - 1 + sub_height > MUSIC_FOLDER_MAX_DEPTH {
            return Err(ApiError::BadRequest(format!(
                "Folder nesting cannot exceed {MUSIC_FOLDER_MAX_DEPTH} levels"
            )));
        }
    }
    Ok(())
}

fn subtree_height(tree: &HashMap<String, Option<String>>, root: &str) -> usize {
    let mut max_depth = 1usize;
    let mut stack: Vec<(&str, usize)> = vec![(root, 1)];
    let mut seen: HashSet<&str> = HashSet::new();
    while let Some((node, d)) = stack.pop() {
        if !seen.insert(node) {
            continue;
        }
        if d > max_depth {
            max_depth = d;
        }
        for (child, parent) in tree {
            if parent.as_deref() == Some(node) {
                stack.push((child.as_str(), d + 1));
            }
        }
    }
    max_depth
}

async fn list_folders_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<Vec<MusicPlaylistFolder>>> {
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let list = blocking(move || {
        let conn = db.conn()?;
        list_folders_for_user(&conn, &uid)
    })
    .await?;
    Ok(Json(list))
}

async fn create_folder_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Json(req): Json<MusicCreateFolderRequest>,
) -> ApiResult<(StatusCode, Json<MusicPlaylistFolder>)> {
    if req.title.chars().count() > MUSIC_FOLDER_MAX_TITLE_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Folder title exceeds {MUSIC_FOLDER_MAX_TITLE_CHARS} characters"
        )));
    }
    let title = clean_text(&req.title, MUSIC_FOLDER_MAX_TITLE_CHARS);
    if title.is_empty() {
        return Err(ApiError::BadRequest("Folder title is required".into()));
    }
    let parent_id = req
        .parent_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if let Some(ref pid) = parent_id {
        if !is_valid_music_entity_id(pid) {
            return Err(ApiError::BadRequest("Invalid parent folder id".into()));
        }
    }

    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let (folder, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Create folder tx failed: {e}")))?;

        let tree = load_user_folder_tree(&tx, &uid)?;
        if tree.len() >= MUSIC_MAX_FOLDERS_PER_USER {
            return Err(ApiError::BadRequest(format!(
                "Folder limit reached (max {MUSIC_MAX_FOLDERS_PER_USER})"
            )));
        }
        if let Some(ref pid) = parent_id {
            validate_folder_parent(&tree, None, pid)?;
        }

        let max_sort: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sort_key), 0) FROM music_playlist_folders WHERE user_id = ?1",
            params![&uid],
            |r| r.get(0),
        )?;
        let sort_key = max_sort + 1024;
        let id = format!("fld_{}", uuid::Uuid::new_v4().simple());
        let now = now_iso();
        tx.execute(
            "INSERT INTO music_playlist_folders (id, user_id, parent_id, title, sort_key, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
            params![&id, &uid, parent_id.as_deref(), &title, sort_key, &now],
        )?;
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;

        Ok((
            MusicPlaylistFolder {
                id,
                parent_id,
                title,
                sort_key,
                playlist_count: 0,
            },
            rev,
        ))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok((StatusCode::CREATED, Json(folder)))
}

async fn update_folder_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
    Json(req): Json<MusicUpdateFolderRequest>,
) -> ApiResult<Json<MusicPlaylistFolder>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid folder id".into()));
    }
    let clean_title = match req.title {
        Some(ref raw) => {
            if raw.chars().count() > MUSIC_FOLDER_MAX_TITLE_CHARS {
                return Err(ApiError::BadRequest(format!(
                    "Folder title exceeds {MUSIC_FOLDER_MAX_TITLE_CHARS} characters"
                )));
            }
            let t = clean_text(raw, MUSIC_FOLDER_MAX_TITLE_CHARS);
            if t.is_empty() {
                return Err(ApiError::BadRequest("Folder title cannot be empty".into()));
            }
            Some(t)
        }
        None => None,
    };
    if let Some(Some(ref pid)) = req.parent_id {
        if !pid.trim().is_empty() && !is_valid_music_entity_id(pid.trim()) {
            return Err(ApiError::BadRequest("Invalid parent folder id".into()));
        }
    }

    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let fid = id.clone();
    let (folder, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Update folder tx failed: {e}")))?;

        let tree = load_user_folder_tree(&tx, &uid)?;
        if !tree.contains_key(&fid) {
            return Err(ApiError::NotFound("Playlist folder not found".into()));
        }

        if let Some(parent_change) = req.parent_id {
            let next_parent = parent_change
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(np) = next_parent {
                validate_folder_parent(&tree, Some(&fid), np)?;
            }
            tx.execute(
                "UPDATE music_playlist_folders SET parent_id = ?2 WHERE id = ?1 AND user_id = ?3",
                params![&fid, next_parent, &uid],
            )?;
        }
        if let Some(ref t) = clean_title {
            tx.execute(
                "UPDATE music_playlist_folders SET title = ?2 WHERE id = ?1 AND user_id = ?3",
                params![&fid, t, &uid],
            )?;
        }
        if let Some(sk) = req.sort_key {
            tx.execute(
                "UPDATE music_playlist_folders SET sort_key = ?2 WHERE id = ?1 AND user_id = ?3",
                params![&fid, sk, &uid],
            )?;
        }

        let now = now_iso();
        tx.execute(
            "UPDATE music_playlist_folders SET updated_at = ?2 WHERE id = ?1 AND user_id = ?3",
            params![&fid, &now, &uid],
        )?;
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;

        let folder = conn.query_row(
            "SELECT f.id, f.parent_id, f.title, f.sort_key,
                    (SELECT COUNT(*) FROM music_playlists p WHERE p.folder_id = f.id AND p.user_id = f.user_id)
             FROM music_playlist_folders f
             WHERE f.id = ?1 AND f.user_id = ?2",
            params![&fid, &uid],
            |r| {
                Ok(MusicPlaylistFolder {
                    id: r.get(0)?,
                    parent_id: r.get(1)?,
                    title: r.get(2)?,
                    sort_key: r.get(3)?,
                    playlist_count: r.get::<_, i64>(4)?.max(0) as u32,
                })
            },
        )?;
        Ok((folder, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(folder))
}

async fn delete_folder_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Path(id): Path<String>,
) -> ApiResult<Json<Value>> {
    if !is_valid_music_entity_id(&id) {
        return Err(ApiError::BadRequest("Invalid folder id".into()));
    }
    let db = state.db.clone();
    let uid = auth.user_id.clone();
    let rev = blocking(move || -> ApiResult<i64> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Delete folder tx failed: {e}")))?;

        let grandparent: Option<Option<String>> = tx
            .query_row(
                "SELECT parent_id FROM music_playlist_folders WHERE id = ?1 AND user_id = ?2",
                params![&id, &uid],
                |r| r.get(0),
            )
            .optional()?;
        let Some(grandparent_id) = grandparent else {
            return Err(ApiError::NotFound("Playlist folder not found".into()));
        };

        // Move child folders and playlists up to grandparent so nothing is lost.
        tx.execute(
            "UPDATE music_playlist_folders SET parent_id = ?3 WHERE parent_id = ?1 AND user_id = ?2",
            params![&id, &uid, grandparent_id.as_deref()],
        )?;
        tx.execute(
            "UPDATE music_playlists SET folder_id = ?3 WHERE folder_id = ?1 AND user_id = ?2",
            params![&id, &uid, grandparent_id.as_deref()],
        )?;
        tx.execute(
            "DELETE FROM music_playlist_folders WHERE id = ?1 AND user_id = ?2",
            params![&id, &uid],
        )?;
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;
        Ok(rev)
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(json!({ "removed": true })))
}

// =============================================================================================
// Pins (max 6 per user)
// =============================================================================================

pub(crate) fn list_pins_for_user(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
) -> ApiResult<Vec<MusicPin>> {
    let mut stmt = conn.prepare(
        "SELECT kind, target_id, sort_key
         FROM music_pins
         WHERE user_id = ?1
         ORDER BY sort_key ASC, kind ASC, target_id ASC",
    )?;
    let rows: Vec<(String, String, i64)> = stmt
        .query_map(params![user_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(rows.len());
    for (kind_s, target_id, sort_key) in rows {
        let Some(kind) = MusicPinKind::parse(&kind_s) else {
            continue;
        };
        let hydrated: Option<(String, Option<String>, Option<MusicArt>)> = match kind {
            MusicPinKind::Playlist => {
                if target_id == FAVORITES_PLAYLIST_ID {
                    let fav = build_favorites_summary(conn, user_id)?;
                    Some((fav.title, Some("Playlist".to_string()), fav.art))
                } else if require_playlist_role(conn, user_id, &target_id, PlaylistRole::Viewer)
                    .is_ok()
                {
                    load_db_playlist_summary(conn, crypto, user_id, &target_id)
                        .ok()
                        .map(|p| {
                            (
                                p.title,
                                p.owner.or_else(|| Some("Playlist".to_string())),
                                p.art,
                            )
                        })
                } else {
                    None
                }
            }
            MusicPinKind::Album => load_album_summaries_by_ids(
                conn,
                crypto,
                user_id,
                std::slice::from_ref(&target_id),
            )?
            .into_iter()
            .next()
            .map(|a| {
                let sub = a.artists.first().map(|x| x.name.clone());
                (a.title, sub, a.art)
            }),
            MusicPinKind::Artist => load_artist_summaries_by_ids(
                conn,
                crypto,
                user_id,
                std::slice::from_ref(&target_id),
            )?
            .into_iter()
            .next()
            .map(|a| (a.name, a.subtitle, a.art)),
            MusicPinKind::Track => {
                hydrate_tracks_by_ids(conn, crypto, user_id, std::slice::from_ref(&target_id))?
                    .into_iter()
                    .next()
                    .map(|t| (t.title.clone(), Some(t.artist_display()), t.art))
            }
        };

        if let Some((title, subtitle, art)) = hydrated {
            out.push(MusicPin {
                kind,
                target_id,
                title,
                subtitle,
                art,
                sort_key,
            });
        }
    }
    Ok(out)
}

async fn list_pins_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
) -> ApiResult<Json<Vec<MusicPin>>> {
    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();
    let pins = blocking(move || {
        let conn = db.conn()?;
        list_pins_for_user(&conn, &crypto, &uid)
    })
    .await?;
    Ok(Json(pins))
}

async fn update_pins_handler(
    State(state): State<Arc<AppState>>,
    auth: MusicAuthUser,
    Json(req): Json<MusicPinsUpdateRequest>,
) -> ApiResult<Json<Vec<MusicPin>>> {
    if req.pins.len() > MUSIC_PINS_MAX {
        return Err(ApiError::BadRequest(format!(
            "At most {MUSIC_PINS_MAX} items can be pinned"
        )));
    }

    let mut seen: HashSet<(MusicPinKind, String)> = HashSet::with_capacity(req.pins.len());
    let mut normalized: Vec<(MusicPinKind, String)> = Vec::with_capacity(req.pins.len());
    for pin in req.pins {
        let tid = pin.target_id.trim().to_string();
        match pin.kind {
            MusicPinKind::Track => {
                if !is_valid_music_track_ref(&tid) {
                    return Err(ApiError::BadRequest(
                        "Invalid pinned track reference".into(),
                    ));
                }
            }
            MusicPinKind::Playlist if tid == FAVORITES_PLAYLIST_ID => {}
            _ => {
                if !is_valid_music_entity_id(&tid) {
                    return Err(ApiError::BadRequest("Invalid pin target id".into()));
                }
            }
        }
        if !seen.insert((pin.kind, tid.clone())) {
            return Err(ApiError::BadRequest("Duplicate pin in request".into()));
        }
        normalized.push((pin.kind, tid));
    }

    let db = state.db.clone();
    let crypto = state.crypto.clone();
    let uid = auth.user_id.clone();

    let (pins, rev) = blocking(move || -> ApiResult<_> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Update pins tx failed: {e}")))?;

        let mut canonical_pins: Vec<(MusicPinKind, String)> = Vec::with_capacity(normalized.len());
        let mut canonical_seen: HashSet<(MusicPinKind, String)> = HashSet::new();

        for (kind, target_id) in normalized {
            let final_id = match kind {
                MusicPinKind::Playlist => {
                    if target_id != FAVORITES_PLAYLIST_ID {
                        require_playlist_role(&tx, &uid, &target_id, PlaylistRole::Viewer)?;
                    }
                    target_id
                }
                MusicPinKind::Album => {
                    let exists: bool = tx
                        .query_row(
                            "SELECT 1 FROM music_albums WHERE id = ?1",
                            params![&target_id],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some();
                    if !exists {
                        return Err(ApiError::NotFound("Pinned album not found".into()));
                    }
                    target_id
                }
                MusicPinKind::Artist => {
                    let exists: bool = tx
                        .query_row(
                            "SELECT 1 FROM music_artists WHERE id = ?1",
                            params![&target_id],
                            |_| Ok(()),
                        )
                        .optional()?
                        .is_some();
                    if !exists {
                        return Err(ApiError::NotFound("Pinned artist not found".into()));
                    }
                    target_id
                }
                MusicPinKind::Track => {
                    let resolved: Option<String> = if let Some(vid) = target_id.strip_prefix("yt:")
                    {
                        tx.query_row(
                            "SELECT track_id FROM music_track_sources WHERE video_id = ?1",
                            params![vid],
                            |r| r.get(0),
                        )
                        .optional()?
                    } else {
                        tx.query_row(
                            "SELECT id FROM music_tracks WHERE id = ?1",
                            params![&target_id],
                            |r| r.get(0),
                        )
                        .optional()?
                    };
                    resolved.ok_or_else(|| ApiError::NotFound("Pinned song not found".into()))?
                }
            };
            if canonical_seen.insert((kind, final_id.clone())) {
                canonical_pins.push((kind, final_id));
            }
        }

        tx.execute("DELETE FROM music_pins WHERE user_id = ?1", params![&uid])?;
        for (idx, (kind, target_id)) in canonical_pins.iter().enumerate() {
            tx.execute(
                "INSERT INTO music_pins (user_id, kind, target_id, sort_key)
                 VALUES (?1, ?2, ?3, ?4)",
                params![&uid, kind.as_str(), target_id, (idx as i64) * 1024],
            )?;
        }
        let rev = store::bump_library_revision(&tx, &uid)?;
        tx.commit()?;

        let pins = list_pins_for_user(&conn, &crypto, &uid)?;
        Ok((pins, rev))
    })
    .await?;

    state.chat.send_to_user(
        &auth.user_id,
        WsServerEvent::MusicLibraryChanged { revision: rev },
    );
    Ok(Json(pins))
}
