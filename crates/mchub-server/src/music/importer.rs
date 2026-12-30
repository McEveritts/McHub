//! Public YouTube / YouTube Music playlist importer (background job with progress).

use crate::error::{ApiError, ApiResult};
use crate::music::catalog;
use crate::music::library::{blocking, clean_text, now_iso};
use crate::music::playlists::{
    broadcast_playlist_changed, playlist_audience_user_ids, verify_folder_owner,
    MUSIC_MAX_PLAYLISTS_PER_USER, MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS,
    MUSIC_PLAYLIST_MAX_TITLE_CHARS,
};
use crate::music::store::{self, TrackMintInput};
use crate::state::AppState;
use axum::http::StatusCode;
use mchub_models::{
    is_valid_music_entity_id, MusicPlaylistImportJob, MusicPlaylistImportRequest,
    MusicPlaylistImportStatus, WsServerEvent,
};
use mchub_youtube::Lane;
use rusqlite::{params, TransactionBehavior};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

pub const MUSIC_IMPORT_MAX_ACTIVE_PER_USER: usize = 3;
pub const MUSIC_IMPORT_MAX_PAGES: u32 = 20;
pub const MUSIC_IMPORT_MAX_TRACKS: usize = 1_000;
const MUSIC_IMPORT_MAX_URL_CHARS: usize = 2_048;
const MAX_RETAINED_JOBS: usize = 256;

const ALLOWED_YT_HOSTS: [&str; 5] = [
    "youtube.com",
    "www.youtube.com",
    "m.youtube.com",
    "music.youtube.com",
    "youtu.be",
];

struct StoredImportJob {
    scope_key: String,
    user_id: String,
    job: MusicPlaylistImportJob,
}

static IMPORT_REGISTRY: OnceLock<Mutex<HashMap<String, StoredImportJob>>> = OnceLock::new();

fn registry() -> &'static Mutex<HashMap<String, StoredImportJob>> {
    IMPORT_REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn scope_key_for(state: &AppState) -> String {
    state.config.data_dir.to_string_lossy().into_owned()
}

/// Parses a public YouTube or YouTube Music playlist URL or raw playlist ID.
/// Rejects non-YouTube hosts (SSRF prevention) and private/system lists (`WL`, `LL`, `LM`, `SE`).
pub fn parse_youtube_playlist_id(raw: &str) -> ApiResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MUSIC_IMPORT_MAX_URL_CHARS {
        return Err(ApiError::BadRequest(
            "Provide a valid YouTube or YouTube Music playlist URL or ID".into(),
        ));
    }

    let extracted = if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        let parsed = url::Url::parse(trimmed)
            .map_err(|_| ApiError::BadRequest("Invalid playlist URL".into()))?;
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(ApiError::BadRequest("Invalid playlist URL".into()));
        }
        let host = parsed
            .host_str()
            .map(str::to_ascii_lowercase)
            .unwrap_or_default();
        if !ALLOWED_YT_HOSTS.contains(&host.as_str()) {
            return Err(ApiError::BadRequest(
                "Only youtube.com, music.youtube.com, and youtu.be playlist links are supported"
                    .into(),
            ));
        }
        if let Some((_, list_val)) = parsed.query_pairs().find(|(k, _)| k == "list") {
            list_val.into_owned()
        } else if let Some(rest) = parsed.path().strip_prefix("/browse/") {
            rest.trim_matches('/').to_string()
        } else {
            return Err(ApiError::BadRequest(
                "Playlist link must include a 'list=' parameter".into(),
            ));
        }
    } else {
        trimmed.to_string()
    };

    let normalized = extracted
        .strip_prefix("VL")
        .filter(|rest| !rest.is_empty())
        .unwrap_or(&extracted)
        .trim()
        .to_string();

    if matches!(
        normalized.to_ascii_uppercase().as_str(),
        "WL" | "LL" | "LM" | "SE"
    ) {
        return Err(ApiError::BadRequest(
            "Private YouTube lists cannot be imported; use a public playlist link".into(),
        ));
    }

    if normalized.len() < 4 || normalized.len() > 128 || !is_valid_music_entity_id(&normalized) {
        return Err(ApiError::BadRequest(
            "Invalid YouTube playlist identifier".into(),
        ));
    }

    Ok(normalized)
}

fn prune_finished_jobs_locked(map: &mut HashMap<String, StoredImportJob>) {
    if map.len() <= MAX_RETAINED_JOBS {
        return;
    }
    let mut finished: Vec<(String, String)> = map
        .iter()
        .filter(|(_, entry)| {
            matches!(
                entry.job.status,
                MusicPlaylistImportStatus::Completed | MusicPlaylistImportStatus::Failed
            )
        })
        .map(|(k, entry)| (k.clone(), entry.job.updated_at.clone()))
        .collect();
    finished.sort_by(|a, b| a.1.cmp(&b.1));
    let to_drop = map.len().saturating_sub(MAX_RETAINED_JOBS);
    for (id, _) in finished.into_iter().take(to_drop) {
        map.remove(&id);
    }
}

/// Fetches a single import job owned by `user_id` (`404` if missing or owned by another user).
pub fn get_import_job(
    state: &AppState,
    user_id: &str,
    job_id: &str,
) -> ApiResult<MusicPlaylistImportJob> {
    if !is_valid_music_entity_id(job_id) {
        return Err(ApiError::BadRequest("Invalid import job id".into()));
    }
    let scope = scope_key_for(state);
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get(job_id)
        .filter(|entry| entry.scope_key == scope && entry.user_id == user_id)
        .map(|entry| entry.job.clone())
        .ok_or_else(|| ApiError::NotFound("Playlist import job not found".into()))
}

/// Lists active and recent playlist import jobs owned by `user_id`, newest first.
pub fn list_import_jobs(state: &AppState, user_id: &str) -> Vec<MusicPlaylistImportJob> {
    let scope = scope_key_for(state);
    let guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    let mut list: Vec<MusicPlaylistImportJob> = guard
        .values()
        .filter(|entry| entry.scope_key == scope && entry.user_id == user_id)
        .map(|entry| entry.job.clone())
        .collect();
    list.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    list
}

fn update_job(job_id: &str, f: impl FnOnce(&mut MusicPlaylistImportJob)) {
    let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = guard.get_mut(job_id) {
        f(&mut entry.job);
        entry.job.updated_at = now_iso();
    }
}

/// The place an import takes among those of its owner. Dropped before the import has started, it is
/// free again.
struct ImportPlace {
    job_id: String,
    started: bool,
}

impl Drop for ImportPlace {
    fn drop(&mut self) {
        if !self.started {
            registry()
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remove(&self.job_id);
        }
    }
}

/// Starts a background playlist import job from a public YouTube / YouTube Music link or ID.
pub async fn start_import_job(
    state: Arc<AppState>,
    user_id: String,
    req: MusicPlaylistImportRequest,
) -> ApiResult<MusicPlaylistImportJob> {
    let source_playlist_id = parse_youtube_playlist_id(&req.url_or_id)?;
    let custom_title = req
        .title
        .as_deref()
        .map(|t| clean_text(t, MUSIC_PLAYLIST_MAX_TITLE_CHARS))
        .filter(|t| !t.is_empty());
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

    let initial_title = custom_title
        .clone()
        .unwrap_or_else(|| format!("Importing {source_playlist_id}"));
    let playlist_id = format!("pl_{}", uuid::Uuid::new_v4().simple());
    let job_id = format!("imp_{}", uuid::Uuid::new_v4().simple());
    let created_at = now_iso();
    let job = MusicPlaylistImportJob {
        job_id: job_id.clone(),
        playlist_id: Some(playlist_id.clone()),
        source_playlist_id: source_playlist_id.clone(),
        title: initial_title.clone(),
        status: MusicPlaylistImportStatus::Queued,
        imported_tracks: 0,
        total_tracks: None,
        skipped_tracks: 0,
        pages_fetched: 0,
        error: None,
        created_at: created_at.clone(),
        updated_at: created_at.clone(),
    };

    // Counted and added under one lock, so that imports started together cannot pass the limit.
    let scope = scope_key_for(&state);
    let mut place = {
        let mut guard = registry().lock().unwrap_or_else(|e| e.into_inner());
        let active_count = guard
            .values()
            .filter(|e| {
                e.scope_key == scope
                    && e.user_id == user_id
                    && matches!(
                        e.job.status,
                        MusicPlaylistImportStatus::Queued | MusicPlaylistImportStatus::Running
                    )
            })
            .count();
        if active_count >= MUSIC_IMPORT_MAX_ACTIVE_PER_USER {
            return Err(ApiError::TooManyRequests(format!(
                "At most {MUSIC_IMPORT_MAX_ACTIVE_PER_USER} playlist imports may run at once"
            )));
        }
        guard.insert(
            job_id.clone(),
            StoredImportJob {
                scope_key: scope,
                user_id: user_id.clone(),
                job: job.clone(),
            },
        );
        prune_finished_jobs_locked(&mut guard);
        ImportPlace {
            job_id: job_id.clone(),
            started: false,
        }
    };

    let db = state.db.clone();
    let uid_db = user_id.clone();
    let pid_db = playlist_id.clone();
    let src_db = source_playlist_id.clone();
    let title_db = initial_title;
    let fld_db = folder_id.clone();
    let now_db = created_at;

    let lib_rev = blocking(move || -> ApiResult<i64> {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Import create playlist tx failed: {e}")))?;

        let existing_pls: i64 = tx.query_row(
            "SELECT COUNT(*) FROM music_playlists WHERE user_id = ?1",
            params![&uid_db],
            |r| r.get(0),
        )?;
        if existing_pls as usize >= MUSIC_MAX_PLAYLISTS_PER_USER {
            return Err(ApiError::BadRequest(format!(
                "Playlist limit reached (max {MUSIC_MAX_PLAYLISTS_PER_USER})"
            )));
        }
        if let Some(ref fid) = fld_db {
            verify_folder_owner(&tx, &uid_db, fid)?;
        }

        tx.execute(
            "INSERT INTO music_playlists (
                 id, user_id, kind, title, description, art_url, folder_id, rules_json,
                 source_playlist_id, collaborative, invite_code, revision, created_at, updated_at,
                 import_total
             ) VALUES (?1, ?2, 'user', ?3, '', NULL, ?4, NULL, ?5, 0, NULL, 1, ?6, ?6, 0)",
            params![
                &pid_db,
                &uid_db,
                &title_db,
                fld_db.as_deref(),
                &src_db,
                &now_db
            ],
        )?;
        let rev = store::bump_library_revision(&tx, &uid_db)?;
        tx.commit()?;
        Ok(rev)
    })
    .await?;

    state.chat.send_to_user(
        &user_id,
        WsServerEvent::MusicLibraryChanged { revision: lib_rev },
    );
    broadcast_playlist_changed(&state, &playlist_id, 1, std::slice::from_ref(&user_id));

    let bg_state = Arc::clone(&state);
    let bg_uid = user_id;
    let bg_job_id = job_id;
    let bg_playlist_id = playlist_id;
    let bg_source_id = source_playlist_id;
    let keep_custom_title = custom_title.is_some();

    place.started = true;
    tokio::spawn(async move {
        run_import_job(
            bg_state,
            bg_uid,
            bg_job_id,
            bg_playlist_id,
            bg_source_id,
            keep_custom_title,
        )
        .await;
    });

    Ok(job)
}

/// How often one import waits for YouTube to answer again, and for how long each time.
const MAX_WAITS: u32 = 10;
const WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// Takes back the playlist made for an import that brought no song at all.
async fn remove_empty_playlist(state: &Arc<AppState>, user_id: &str, playlist_id: &str) {
    let (db, uid, pid) = (
        state.db.clone(),
        user_id.to_string(),
        playlist_id.to_string(),
    );
    let removed = blocking(move || {
        let conn = db.conn()?;
        conn.execute(
            "DELETE FROM music_playlists WHERE id = ?1 AND NOT EXISTS (
                 SELECT 1 FROM music_playlist_items WHERE playlist_id = ?1
             )",
            params![&pid],
        )?;
        store::bump_library_revision(&conn, &uid)
    })
    .await;
    if let Ok(revision) = removed {
        state
            .chat
            .send_to_user(user_id, WsServerEvent::MusicLibraryChanged { revision });
        broadcast_playlist_changed(
            state,
            playlist_id,
            2,
            std::slice::from_ref(&user_id.to_string()),
        );
    }
}

async fn run_import_job(
    state: Arc<AppState>,
    user_id: String,
    job_id: String,
    playlist_id: String,
    source_playlist_id: String,
    keep_custom_title: bool,
) {
    update_job(&job_id, |j| {
        j.status = MusicPlaylistImportStatus::Running;
    });

    let mut cursor: Option<String> = None;
    let mut seen_cursors: HashSet<String> = HashSet::new();
    let mut pages_fetched: u32 = 0;
    let mut imported_tracks: usize = 0;
    let mut skipped_tracks: u32 = 0;
    let mut waits = 0;

    while pages_fetched < MUSIC_IMPORT_MAX_PAGES && imported_tracks < MUSIC_IMPORT_MAX_TRACKS {
        let page = match catalog::ytm_playlist_page(
            &state,
            store::SHARED_VIEWER,
            &source_playlist_id,
            cursor.as_deref(),
            Lane::Background,
        )
        .await
        {
            Ok(p) => p,
            // YouTube asks everyone to slow down now and then; the import goes on afterwards.
            Err(err)
                if waits < MAX_WAITS
                    && matches!(
                        err.status_code(),
                        StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
                    ) =>
            {
                waits += 1;
                tokio::time::sleep(WAIT).await;
                continue;
            }
            Err(err) => {
                let msg = match err {
                    ApiError::Internal(_) => "Upstream playlist import failed".to_string(),
                    other => other.to_string(),
                };
                let is_empty = pages_fetched == 0;
                update_job(&job_id, |j| {
                    j.status = MusicPlaylistImportStatus::Failed;
                    j.error = Some(msg);
                    if is_empty {
                        j.playlist_id = None;
                    }
                });
                if is_empty {
                    remove_empty_playlist(&state, &user_id, &playlist_id).await;
                }
                return;
            }
        };

        pages_fetched += 1;
        let is_first_page = pages_fetched == 1;
        let upstream_title = clean_text(&page.playlist.title, MUSIC_PLAYLIST_MAX_TITLE_CHARS);
        let upstream_desc = clean_text(
            &page.playlist.description,
            MUSIC_PLAYLIST_MAX_DESCRIPTION_CHARS,
        );
        let upstream_total = (page.playlist.track_count > 0).then_some(page.playlist.track_count);
        let next_cursor = page.next_cursor.clone();

        let remaining = MUSIC_IMPORT_MAX_TRACKS.saturating_sub(imported_tracks);
        let items_to_add: Vec<TrackMintInput> = page
            .items
            .iter()
            .take(remaining)
            .map(|item| {
                // Playlist row order is not an album track number.
                let mut input = TrackMintInput::from_track(&item.track);
                input.disc_no = None;
                input.track_no = None;
                input
            })
            .collect();
        let truncated_skipped = page.items.len().saturating_sub(items_to_add.len()) as u32;

        let db = state.db.clone();
        let pid_db = playlist_id.clone();
        let uid_db = user_id.clone();
        let title_update = if is_first_page && !keep_custom_title && !upstream_title.is_empty() {
            Some(upstream_title.clone())
        } else {
            None
        };
        let desc_update = if is_first_page && !upstream_desc.is_empty() {
            Some(upstream_desc)
        } else {
            None
        };

        let batch_res = blocking(move || -> ApiResult<(usize, u32, i64, Vec<String>)> {
            let mut conn = db.conn()?;
            let tx = conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(|e| ApiError::Internal(format!("Import batch tx failed: {e}")))?;

            let exists: bool = tx
                .query_row(
                    "SELECT 1 FROM music_playlists WHERE id = ?1",
                    params![&pid_db],
                    |_| Ok(()),
                )
                .is_ok();
            if !exists {
                return Err(ApiError::NotFound(
                    "Target playlist was deleted during import".into(),
                ));
            }

            let now = now_iso();
            if let Some(ref t) = title_update {
                tx.execute(
                    "UPDATE music_playlists SET title = ?2, updated_at = ?3 WHERE id = ?1",
                    params![&pid_db, t, &now],
                )?;
            }
            if let Some(ref d) = desc_update {
                tx.execute(
                    "UPDATE music_playlists SET description = ?2, updated_at = ?3 WHERE id = ?1",
                    params![&pid_db, d, &now],
                )?;
            }

            let mut max_sort: i64 = tx.query_row(
                "SELECT COALESCE(MAX(sort_key), 0) FROM music_playlist_items WHERE playlist_id = ?1",
                params![&pid_db],
                |r| r.get(0),
            )?;

            let mut added = 0usize;
            let mut skipped = 0u32;
            for input in &items_to_add {
                if input.sources.is_empty()
                    && input
                        .track_ref
                        .as_deref()
                        .is_none_or(|r| !r.starts_with("trk_"))
                {
                    skipped += 1;
                    continue;
                }
                match store::resolve_or_mint_track(&tx, input) {
                    Ok(tid) => {
                        max_sort += 1024;
                        let item_id = format!("pli_{}", uuid::Uuid::new_v4().simple());
                        tx.execute(
                            "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
                             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                            params![&item_id, &pid_db, &tid, max_sort, &uid_db, &now],
                        )?;
                        added += 1;
                    }
                    Err(_) => {
                        skipped += 1;
                    }
                }
            }

            let new_rev: i64 = tx.query_row(
                "UPDATE music_playlists
                 SET revision = revision + 1, updated_at = ?2,
                     import_total = COALESCE(NULLIF(import_total, 0), ?3, 0)
                 WHERE id = ?1
                 RETURNING revision",
                params![&pid_db, &now, upstream_total],
                |r| r.get(0),
            )?;
            let audience = playlist_audience_user_ids(&tx, &pid_db)?;
            tx.commit()?;
            Ok((added, skipped, new_rev, audience))
        })
        .await;

        match batch_res {
            Ok((added, skipped, new_rev, audience)) => {
                imported_tracks += added;
                skipped_tracks += skipped + truncated_skipped;
                update_job(&job_id, |j| {
                    if is_first_page && !keep_custom_title && !upstream_title.is_empty() {
                        j.title = upstream_title;
                    }
                    if j.total_tracks.is_none() {
                        j.total_tracks = upstream_total;
                    }
                    j.imported_tracks = imported_tracks as u32;
                    j.skipped_tracks = skipped_tracks;
                    j.pages_fetched = pages_fetched;
                });
                broadcast_playlist_changed(&state, &playlist_id, new_rev, &audience);
            }
            Err(err) => {
                let msg = match err {
                    ApiError::Internal(_) => "Failed to save imported songs".to_string(),
                    other => other.to_string(),
                };
                update_job(&job_id, |j| {
                    j.status = MusicPlaylistImportStatus::Failed;
                    j.error = Some(msg);
                });
                return;
            }
        }

        match next_cursor {
            Some(c) if !c.is_empty() && seen_cursors.insert(c.clone()) => {
                cursor = Some(c);
            }
            _ => break,
        }
    }

    let db = state.db.clone();
    let uid_done = user_id.clone();
    let pid_done = playlist_id.clone();
    if let Ok(lib_rev) = blocking(move || {
        let conn = db.conn()?;
        conn.execute(
            "UPDATE music_playlists SET import_total = NULL WHERE id = ?1",
            params![&pid_done],
        )?;
        store::bump_library_revision(&conn, &uid_done)
    })
    .await
    {
        state.chat.send_to_user(
            &user_id,
            WsServerEvent::MusicLibraryChanged { revision: lib_rev },
        );
    }

    update_job(&job_id, |j| {
        j.status = MusicPlaylistImportStatus::Completed;
        if j.total_tracks.is_none() {
            j.total_tracks = Some(j.imported_tracks);
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn demo_state() -> (tempfile::TempDir, Arc<AppState>, String) {
        let dir = tempfile::tempdir().expect("tempdir");
        let mut cfg = Config::default_for_tests(
            "127.0.0.1:0".parse().unwrap(),
            dir.path().to_path_buf(),
            dir.path().join("dist"),
        );
        cfg.demo_mode = true;
        cfg.tube.enabled = true;
        cfg.music.enabled = true;
        let state = AppState::new(cfg).expect("demo state");
        let user_id = state
            .db
            .conn()
            .unwrap()
            .query_row("SELECT id FROM users WHERE username = 'alex'", [], |r| {
                r.get(0)
            })
            .unwrap();
        (dir, state, user_id)
    }

    fn request(folder_id: Option<&str>) -> MusicPlaylistImportRequest {
        MusicPlaylistImportRequest {
            url_or_id: "PLdemo_midnight_01".into(),
            title: None,
            folder_id: folder_id.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn imports_started_at_the_same_moment_count_against_the_limit() {
        let (_dir, state, user_id) = demo_state();
        let started = futures::future::join_all(
            (0..8).map(|_| start_import_job(Arc::clone(&state), user_id.clone(), request(None))),
        )
        .await;
        let ok = started.iter().filter(|r| r.is_ok()).count();
        assert_eq!(ok, MUSIC_IMPORT_MAX_ACTIVE_PER_USER);
        assert!(started
            .iter()
            .filter_map(|r| r.as_ref().err())
            .all(|e| matches!(e, ApiError::TooManyRequests(_))));
    }

    #[tokio::test]
    async fn an_import_that_never_started_takes_no_place() {
        let (_dir, state, user_id) = demo_state();
        for _ in 0..=MUSIC_IMPORT_MAX_ACTIVE_PER_USER {
            let refused = start_import_job(
                Arc::clone(&state),
                user_id.clone(),
                request(Some("fld_none")),
            )
            .await;
            assert!(matches!(refused, Err(ApiError::NotFound(_))), "{refused:?}");
        }
        assert!(list_import_jobs(&state, &user_id).is_empty());
    }
}
