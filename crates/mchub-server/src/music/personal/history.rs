use super::*;

// =============================================================================================
// Listening History (GET with keyset cursor, DELETE one, DELETE clear all)
// =============================================================================================

#[derive(Clone, Debug, Serialize, Deserialize)]
struct HistoryCursor {
    played_at: String,
    id: i64,
}

fn encode_history_cursor(played_at: &str, id: i64) -> String {
    let bytes = serde_json::to_vec(&HistoryCursor {
        played_at: played_at.to_string(),
        id,
    })
    .unwrap_or_default();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

fn decode_history_cursor(raw: &str) -> ApiResult<HistoryCursor> {
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw.trim())
        .map_err(|_| ApiError::BadRequest("Invalid history cursor".into()))?;
    serde_json::from_slice(&bytes)
        .map_err(|_| ApiError::BadRequest("Invalid history cursor".into()))
}

struct RawHistoryRow {
    id: i64,
    track_id: String,
    played_at: String,
    ms_played: u64,
    completed: bool,
    source_kind: Option<String>,
    source_id: Option<String>,
}

pub(super) fn get_history_sync(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    cursor_raw: Option<&str>,
    limit: usize,
    query: Option<&str>,
) -> ApiResult<MusicPlayHistoryPage> {
    let needle = query
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase);
    let cursor = match cursor_raw.map(str::trim).filter(|s| !s.is_empty()) {
        Some(c) => Some(decode_history_cursor(c)?),
        None => None,
    };

    // A search reads the history in blocks until the page is full. After this many plays it hands
    // back a cursor instead, so that one request stays short.
    let block = if needle.is_some() { 1_000 } else { limit + 1 };
    let max_blocks = if needle.is_some() { 20 } else { 1 };

    let mut position = cursor;
    let mut matched: Vec<MusicPlayHistoryEntry> = Vec::with_capacity(limit + 1);
    let mut more_to_scan = false;
    for _ in 0..max_blocks {
        let rows = read_history_block(conn, user_id, position.as_ref(), block)?;
        more_to_scan = rows.len() == block;
        position = rows.last().map(|last| HistoryCursor {
            played_at: last.played_at.clone(),
            id: last.id,
        });
        let track_ids: Vec<String> = rows.iter().map(|r| r.track_id.clone()).collect();
        let tracks = load_tracks_batch(conn, crypto, user_id, &track_ids)?;
        for row in rows {
            let Some(track) = tracks.get(&row.track_id) else {
                continue;
            };
            if needle.as_deref().is_some_and(|q| !track_mentions(track, q)) {
                continue;
            }
            matched.push(MusicPlayHistoryEntry {
                id: row.id,
                track: track.clone(),
                played_at: row.played_at,
                ms_played: row.ms_played,
                completed: row.completed,
                source_kind: row.source_kind,
                source_id: row.source_id,
            });
            if matched.len() > limit {
                break;
            }
        }
        if matched.len() > limit || !more_to_scan {
            break;
        }
    }

    let next_cursor = if matched.len() > limit {
        matched.truncate(limit);
        matched
            .last()
            .map(|last| encode_history_cursor(&last.played_at, last.id))
    } else {
        position
            .filter(|_| more_to_scan)
            .map(|last| encode_history_cursor(&last.played_at, last.id))
    };

    Ok(MusicPlayHistoryPage {
        items: matched,
        next_cursor,
    })
}

/// Whether title, artist or album of `track` contain `needle` (lower case).
fn track_mentions(track: &MusicTrack, needle: &str) -> bool {
    let has = |text: &str| text.to_lowercase().contains(needle);
    has(&track.title)
        || track.artists.iter().any(|a| has(&a.name))
        || track.album.as_ref().is_some_and(|a| has(&a.name))
}

/// The newest `limit` plays before `before`, newest first.
fn read_history_block(
    conn: &Connection,
    user_id: &str,
    before: Option<&HistoryCursor>,
    limit: usize,
) -> ApiResult<Vec<RawHistoryRow>> {
    let mut stmt = conn.prepare(
        "SELECT id, track_id, played_at, ms_played, completed, source_kind, source_id
         FROM music_plays
         WHERE user_id = ?1
           AND (?2 IS NULL OR played_at < ?2 OR (played_at = ?2 AND id < ?3))
         ORDER BY played_at DESC, id DESC
         LIMIT ?4",
    )?;
    let rows = stmt.query_map(
        params![
            user_id,
            before.map(|c| &c.played_at),
            before.map(|c| c.id),
            limit as i64
        ],
        |r| {
            Ok(RawHistoryRow {
                id: r.get(0)?,
                track_id: r.get(1)?,
                played_at: r.get(2)?,
                ms_played: r.get::<_, i64>(3)?.max(0) as u64,
                completed: r.get::<_, i64>(4)? != 0,
                source_kind: r.get(5)?,
                source_id: r.get(6)?,
            })
        },
    )?;
    Ok(rows.collect::<Result<_, _>>()?)
}

/// Removes one play. Returns its `client_play_id`, by which the page may still report it.
pub(super) fn delete_history_item_sync(
    db: &Db,
    user_id: &str,
    entry_id: i64,
) -> ApiResult<Option<String>> {
    if entry_id <= 0 {
        return Err(ApiError::BadRequest("Invalid history entry id".into()));
    }
    let mut conn = db.conn()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| ApiError::Internal(format!("History delete tx failed: {e}")))?;

    let row: Option<(String, i64, i64, Option<String>)> = tx
        .query_row(
            "SELECT track_id, ms_played, completed, client_play_id
             FROM music_plays
             WHERE id = ?1 AND user_id = ?2",
            params![entry_id, user_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;

    let Some((track_id, ms_played, completed, client_play_id)) = row else {
        return Err(ApiError::NotFound("History entry not found".into()));
    };

    tx.execute(
        "DELETE FROM music_plays WHERE id = ?1 AND user_id = ?2",
        params![entry_id, user_id],
    )?;

    let dur: Option<u64> = tx
        .query_row(
            "SELECT duration_ms FROM music_tracks WHERE id = ?1",
            params![&track_id],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten()
        .map(|d| d.max(0) as u64);

    let was_counted = is_counted_play(ms_played.max(0) as u64, completed != 0, dur);
    let remaining_last: Option<String> = tx
        .query_row(
            "SELECT MAX(played_at) FROM music_plays WHERE user_id = ?1 AND track_id = ?2",
            params![user_id, &track_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();

    if was_counted {
        tx.execute(
            "UPDATE music_track_user
             SET play_count = MAX(0, play_count - 1),
                 last_played_at = ?3
             WHERE user_id = ?1 AND track_id = ?2",
            params![user_id, &track_id, remaining_last],
        )?;
    } else {
        tx.execute(
            "UPDATE music_track_user
             SET last_played_at = ?3
             WHERE user_id = ?1 AND track_id = ?2",
            params![user_id, &track_id, remaining_last],
        )?;
    }

    tx.commit()?;
    Ok(client_play_id)
}

/// Removes every play and skip. Returns how many plays there were, and the `client_play_id`s of
/// the newest ones, by which a page may still report a song that is playing now.
pub(super) fn clear_history_sync(db: &Db, user_id: &str) -> ApiResult<(usize, Vec<String>)> {
    let mut conn = db.conn()?;
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| ApiError::Internal(format!("History clear tx failed: {e}")))?;

    let newest: Vec<String> = tx
        .prepare(
            "SELECT client_play_id FROM (
                 SELECT client_play_id, played_at AS at FROM music_plays WHERE user_id = ?1
                 UNION ALL
                 SELECT client_play_id, skipped_at AS at FROM music_skips WHERE user_id = ?1
             )
             WHERE client_play_id IS NOT NULL
             ORDER BY at DESC
             LIMIT ?2",
        )?
        .query_map(params![user_id, FORGOTTEN_PLAYS_PER_CLEAR as i64], |r| {
            r.get(0)
        })?
        .collect::<Result<_, _>>()?;

    let removed = tx.execute(
        "DELETE FROM music_plays WHERE user_id = ?1",
        params![user_id],
    )?;

    tx.execute(
        "DELETE FROM music_skips WHERE user_id = ?1",
        params![user_id],
    )?;

    // Reset play/skip counters and last_played_at while preserving favorites, ratings, hidden, and overrides.
    tx.execute(
        "UPDATE music_track_user
         SET play_count = 0, skip_count = 0, last_played_at = NULL
         WHERE user_id = ?1",
        params![user_id],
    )?;

    tx.commit()?;
    Ok((removed, newest))
}

/// Newest plays to remember when a history is cleared: one per device that may be playing.
const FORGOTTEN_PLAYS_PER_CLEAR: usize = 32;
/// All remembered plays together; the oldest are dropped first.
const FORGOTTEN_PLAYS_MAX: usize = 2_000;

/// Plays that were removed from a history while their song may still have been playing. The page
/// sends one more report when the song ends, which must not bring the play back.
#[derive(Default)]
pub(super) struct ForgottenPlays(Mutex<VecDeque<(String, String)>>);

impl ForgottenPlays {
    pub(super) fn add(&self, user_id: &str, client_play_ids: impl IntoIterator<Item = String>) {
        let mut plays = self.0.lock().unwrap_or_else(|e| e.into_inner());
        for id in client_play_ids {
            if plays.len() >= FORGOTTEN_PLAYS_MAX {
                plays.pop_front();
            }
            plays.push_back((user_id.to_string(), id));
        }
    }

    pub(super) fn contains(&self, user_id: &str, client_play_id: &str) -> bool {
        let plays = self.0.lock().unwrap_or_else(|e| e.into_inner());
        plays
            .iter()
            .any(|(user, id)| user == user_id && id == client_play_id)
    }
}
