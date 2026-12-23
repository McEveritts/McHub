//! What "For you" learns from, stored per person in `mchub.sqlite` (schema v17).
//!
//! `tube_signals` keeps one row per person and video: how often it was shown, whether it was
//! opened, the furthest it was watched, and "Not interested". Watch history, likes and Watch
//! later stay where they already live and are only read here.
//!
//! Every read is for one `user_id`. The single exception is [`TubeAccountStore::popular_ids`],
//! which returns only videos that several other people finished, without saying who or how many.

use super::account::TubeAccountStore;
use super::cache::FeedVideoRow;
use super::iso_to_unix;
use super::taste::{Event, EventKind, VideoFacts};
use crate::error::ApiResult;
use mchub_models::{TubePrefs, TubeVideoKind};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{HashMap, HashSet};

/// People, other than the viewer, who must have finished a video before it counts as popular.
pub const POPULAR_MIN_PEOPLE: i64 = 3;
const POPULAR_DAYS: i64 = 30;

const MAX_SIGNALS_PER_USER: i64 = 10_000;
/// "Not interested" is an explicit choice, so it has its own limit and is never crowded out by
/// videos that were merely shown.
const MAX_REJECTED_PER_USER: i64 = 5_000;
/// Videos that were only ever shown are forgotten after this long.
const SHOWN_ONLY_DAYS: i64 = 120;
/// Seeing the same card again within this time counts once.
const SHOWN_AGAIN_SECS: i64 = 30 * 60;

const MAX_WATCHED: i64 = 3_000;
const MAX_SIGNALS_READ: i64 = 6_000;
const MAX_SAVED: i64 = 1_000;

/// A card shown this close to when it was opened was picked from among the others.
const PICKED_FROM_SUGGESTIONS_SECS: i64 = 3_600;
/// An unfinished video may still be playing for this long after its last progress report.
const STILL_WATCHING_SECS: i64 = 30 * 60;
/// How long a shown card has to be chosen before it counts as passed over.
const PASSED_OVER_AFTER_SECS: i64 = 6 * 3_600;
/// Watching this share of a video counts as enjoying it fully...
const ENJOYED_FRACTION: f64 = 0.7;
/// ...and so does this much time, however long the video is.
const ENJOYED_SECS: f64 = 25.0 * 60.0;

/// True while new behaviour may be recorded for this person.
pub fn is_learning(prefs: &TubePrefs) -> bool {
    prefs.personalize && !prefs.history_paused
}

/// One playback progress report.
#[derive(Clone, Copy, Debug)]
pub struct WatchedPart<'a> {
    pub video_id: &'a str,
    pub channel_id: &'a str,
    pub title: &'a str,
    pub duration_secs: f64,
    pub position_secs: f64,
    pub completed: bool,
    /// The video was not in their history before.
    pub first_report: bool,
}

#[derive(Clone, Debug, Default)]
struct SignalRow {
    facts: VideoFacts,
    shown_count: u32,
    last_shown_at: Option<i64>,
    opened_at: Option<i64>,
    best_fraction: f64,
    best_secs: f64,
    watched_at: Option<i64>,
    rejected_at: Option<i64>,
}

#[derive(Clone, Debug)]
struct WatchedRow {
    facts: VideoFacts,
    position_secs: f64,
    duration_secs: f64,
    completed: bool,
    watched_at: i64,
}

#[derive(Clone, Debug)]
struct SavedRow {
    facts: VideoFacts,
    added_at: i64,
}

/// Everything recorded about one person's choices since their last reset.
#[derive(Clone, Debug, Default)]
pub struct TasteHistory {
    signals: HashMap<String, SignalRow>,
    watched: HashMap<String, WatchedRow>,
    liked: HashMap<String, SavedRow>,
    watch_later: HashMap<String, SavedRow>,
    /// Channel id to when it was added.
    pub subscriptions: HashMap<String, i64>,
}

impl From<&FeedVideoRow> for VideoFacts {
    fn from(row: &FeedVideoRow) -> Self {
        Self {
            video_id: row.video_id.clone(),
            channel_id: row.channel_id.clone(),
            title: row.title.clone(),
            kind: row.kind,
            duration_secs: row.duration_secs,
            views: row.views,
            usual_views: None,
            published_at: (row.published_at > 0).then_some(row.published_at),
        }
    }
}

fn to_u64(raw: Option<i64>) -> Option<u64> {
    raw.and_then(|v| u64::try_from(v).ok())
}

fn to_i64(raw: Option<u64>) -> Option<i64> {
    raw.map(|v| i64::try_from(v).unwrap_or(i64::MAX))
}

impl TasteHistory {
    /// Every video mentioned anywhere in this history.
    pub fn video_ids(&self) -> Vec<String> {
        let ids: HashSet<&String> = self
            .signals
            .keys()
            .chain(self.watched.keys())
            .chain(self.liked.keys())
            .chain(self.watch_later.keys())
            .collect();
        ids.into_iter().cloned().collect()
    }

    /// Times a video was shown without being opened.
    pub fn passed_over(&self, video_id: &str) -> u32 {
        self.signals
            .get(video_id)
            .filter(|s| s.opened_at.is_none() && s.watched_at.is_none())
            .map_or(0, |s| s.shown_count)
    }

    /// Turns the history into at most one event per video: its latest, clearest outcome.
    /// `known` supplies details (views, publish date) the history itself does not store.
    pub fn events(&self, known: &HashMap<String, FeedVideoRow>, now: i64) -> Vec<Event> {
        self.video_ids()
            .iter()
            .filter_map(|id| self.event(id, known, now))
            .collect()
    }

    fn event(
        &self,
        video_id: &str,
        known: &HashMap<String, FeedVideoRow>,
        now: i64,
    ) -> Option<Event> {
        let signal = self.signals.get(video_id);
        let watched = self.watched.get(video_id);
        let liked = self.liked.get(video_id);
        let saved = self.watch_later.get(video_id);
        let facts = known
            .get(video_id)
            .map(VideoFacts::from)
            .or_else(|| signal.map(|s| s.facts.clone()).filter(has_details))
            .or_else(|| watched.map(|w| w.facts.clone()).filter(has_details))
            .or_else(|| liked.or(saved).map(|s| s.facts.clone()))
            .or_else(|| signal.map(|s| s.facts.clone()))
            .or_else(|| watched.map(|w| w.facts.clone()))?;
        let live = facts.kind == TubeVideoKind::Live;
        let opened_at = signal.and_then(|s| s.opened_at);
        let event = |at: i64, enjoyed: f64, weight: f64, kind: EventKind| {
            let chosen_at = match kind {
                EventKind::Watched => opened_at.filter(|opened| *opened <= at).unwrap_or(at),
                _ => at,
            };
            let suggested = match kind {
                EventKind::Rejected | EventKind::PassedOver => true,
                EventKind::Watched | EventKind::Picked => signal
                    .and_then(|s| s.last_shown_at)
                    .is_some_and(|at| (at - chosen_at).abs() <= PICKED_FROM_SUGGESTIONS_SECS),
                EventKind::Imported => false,
            };
            Some(Event {
                facts: facts.clone(),
                chosen_at,
                at,
                enjoyed,
                weight,
                kind,
                suggested,
            })
        };

        let watched_at = watched
            .map(|w| w.watched_at)
            .into_iter()
            .chain(signal.and_then(|s| s.watched_at))
            .max();
        if let Some(rejected_at) = signal.and_then(|s| s.rejected_at) {
            if watched_at.is_none_or(|at| at <= rejected_at) {
                return event(rejected_at, 0.0, 3.0, EventKind::Rejected);
            }
        }
        if let Some(liked) = liked {
            return match watched_at {
                Some(at) => event(at, 1.0, 2.0, EventKind::Watched),
                None => event(liked.added_at, 1.0, 2.0, EventKind::Picked),
            };
        }
        if let Some(at) = watched_at {
            let measured = signal.is_some_and(|s| s.watched_at.is_some())
                || watched.is_some_and(|w| w.duration_secs > 0.0);
            if !measured {
                return event(at, 1.0, 0.5, EventKind::Imported);
            }
            let mut fraction = signal.map_or(0.0, |s| s.best_fraction);
            let mut secs = signal.map_or(0.0, |s| s.best_secs);
            if let Some(w) = watched {
                secs = secs.max(w.position_secs);
                if w.completed {
                    fraction = 1.0;
                } else if w.duration_secs > 0.0 {
                    fraction = fraction.max(w.position_secs / w.duration_secs);
                }
            }
            let enjoyed = (fraction / ENJOYED_FRACTION)
                .max(secs / ENJOYED_SECS)
                .clamp(0.0, 1.0);
            if enjoyed < 1.0 && now - at < STILL_WATCHING_SECS {
                return None;
            }
            return event(at, enjoyed, 1.0, EventKind::Watched);
        }
        if let Some(saved) = saved {
            return event(saved.added_at, 0.8, 0.7, EventKind::Picked);
        }
        let signal = signal?;
        if let Some(opened_at) = signal.opened_at {
            // Live playback sends no progress, so opening it is all we know. Anything else
            // opened without progress never started playing, which says nothing about taste.
            return live
                .then(|| event(opened_at, 0.7, 0.5, EventKind::Picked))
                .flatten();
        }
        let shown_at = signal.last_shown_at?;
        if signal.shown_count == 0 || now - shown_at < PASSED_OVER_AFTER_SECS {
            return None;
        }
        event(
            shown_at,
            0.0,
            0.12 * f64::from(signal.shown_count.min(5)),
            EventKind::PassedOver,
        )
    }
}

fn has_details(facts: &VideoFacts) -> bool {
    !facts.channel_id.is_empty() || !facts.title.is_empty()
}

fn reset_at(conn: &Connection, user_id: &str) -> ApiResult<i64> {
    Ok(conn
        .query_row(
            "SELECT reset_at FROM tube_taste_resets WHERE user_id = ?1",
            params![user_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(0))
}

/// Forgets what was learned from watching (one video, or all of them) but keeps
/// "Not interested", which is a separate explicit choice.
pub(super) fn forget_watch_signals(
    conn: &Connection,
    user_id: &str,
    video_id: Option<&str>,
) -> ApiResult<()> {
    // `?2 IS NULL OR ...` in the SQL would read every row this person has for a single video.
    let rows = if video_id.is_some() {
        "user_id = ?1 AND video_id = ?2"
    } else {
        "user_id = ?1 AND ?2 IS NULL"
    };
    conn.execute(
        &format!("DELETE FROM tube_signals WHERE {rows} AND rejected_at IS NULL"),
        params![user_id, video_id],
    )?;
    conn.execute(
        &format!(
            "UPDATE tube_signals SET shown_count = 0, last_shown_at = NULL, opened_at = NULL,
                 best_fraction = 0, best_secs = 0, watched_at = NULL
             WHERE {rows}"
        ),
        params![user_id, video_id],
    )?;
    Ok(())
}

/// Keeps one person's rows within bounds. Every path that can add a row calls this.
fn trim(conn: &Connection, user_id: &str) -> ApiResult<()> {
    // Both subqueries are answered from an index alone.
    conn.execute(
        "DELETE FROM tube_signals WHERE rejected_at IS NULL AND rowid IN (
             SELECT rowid FROM tube_signals WHERE user_id = ?1
             ORDER BY updated_at DESC LIMIT -1 OFFSET ?2
         )",
        params![user_id, MAX_SIGNALS_PER_USER],
    )?;
    conn.execute(
        "DELETE FROM tube_signals WHERE rowid IN (
             SELECT rowid FROM tube_signals WHERE user_id = ?1 AND rejected_at IS NOT NULL
             ORDER BY rejected_at DESC LIMIT -1 OFFSET ?2
         )",
        params![user_id, MAX_REJECTED_PER_USER],
    )?;
    Ok(())
}

/// Columns describing the video, refreshed whenever better details arrive.
const REFRESH_FACTS: &str = "
    channel_id = CASE WHEN excluded.channel_id <> '' THEN excluded.channel_id
                      ELSE tube_signals.channel_id END,
    title = CASE WHEN excluded.title <> '' THEN excluded.title ELSE tube_signals.title END,
    kind = excluded.kind,
    duration_secs = COALESCE(excluded.duration_secs, tube_signals.duration_secs),
    views = COALESCE(excluded.views, tube_signals.views),
    published_at = COALESCE(excluded.published_at, tube_signals.published_at),
    updated_at = excluded.updated_at";

/// Upserts one timestamped mark (`set_column`) for a video.
fn mark(
    conn: &Connection,
    user_id: &str,
    facts: &VideoFacts,
    column: &'static str,
    now: i64,
) -> ApiResult<()> {
    conn.execute(
        &format!(
            "INSERT INTO tube_signals (
                 user_id, video_id, channel_id, title, kind, duration_secs, views, published_at,
                 {column}, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)
             ON CONFLICT(user_id, video_id) DO UPDATE SET
                 {column} = excluded.{column}, {REFRESH_FACTS}"
        ),
        params![
            user_id,
            facts.video_id,
            facts.channel_id,
            facts.title,
            facts.kind.as_str(),
            to_i64(facts.duration_secs),
            to_i64(facts.views),
            facts.published_at,
            now
        ],
    )?;
    trim(conn, user_id)
}

impl TubeAccountStore {
    /// Counts cards this person had on screen. Returns how many were new sightings.
    pub fn note_shown(&self, user_id: &str, videos: &[VideoFacts], now: i64) -> ApiResult<usize> {
        if videos.is_empty() {
            return Ok(0);
        }
        let mut conn = self.db().conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut counted = 0;
        {
            let mut upsert = tx.prepare_cached(&format!(
                "INSERT INTO tube_signals (
                     user_id, video_id, channel_id, title, kind, duration_secs, views,
                     published_at, shown_count, last_shown_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 1, ?9, ?9)
                 ON CONFLICT(user_id, video_id) DO UPDATE SET
                     shown_count = tube_signals.shown_count + 1,
                     last_shown_at = excluded.last_shown_at, {REFRESH_FACTS}
                 WHERE COALESCE(tube_signals.last_shown_at, 0) <= ?10"
            ))?;
            for v in videos {
                counted += upsert.execute(params![
                    user_id,
                    v.video_id,
                    v.channel_id,
                    v.title,
                    v.kind.as_str(),
                    to_i64(v.duration_secs),
                    to_i64(v.views),
                    v.published_at,
                    now,
                    now - SHOWN_AGAIN_SECS
                ])?;
            }
        }
        tx.execute(
            "DELETE FROM tube_signals WHERE user_id = ?1 AND updated_at < ?2
                 AND opened_at IS NULL AND watched_at IS NULL AND rejected_at IS NULL",
            params![user_id, now - SHOWN_ONLY_DAYS * 86_400],
        )?;
        trim(&tx, user_id)?;
        tx.commit()?;
        Ok(counted)
    }

    pub fn note_opened(&self, user_id: &str, video: &VideoFacts, now: i64) -> ApiResult<()> {
        mark(&*self.db().conn()?, user_id, video, "opened_at", now)
    }

    /// Does nothing when the video is not in their history: it was just cleared, and must not
    /// come back through here.
    pub(super) fn note_watched(
        &self,
        user_id: &str,
        part: &WatchedPart<'_>,
        now: i64,
    ) -> ApiResult<()> {
        let fraction = if part.completed {
            1.0
        } else if part.duration_secs > 0.0 {
            (part.position_secs / part.duration_secs).clamp(0.0, 1.0)
        } else {
            0.0
        };
        let duration = (part.duration_secs >= 1.0).then(|| part.duration_secs.round() as i64);
        let conn = self.db().conn()?;
        conn.execute(
            "INSERT INTO tube_signals (
                 user_id, video_id, channel_id, title, duration_secs, best_fraction, best_secs,
                 watched_at, updated_at
             ) SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8
             WHERE EXISTS (SELECT 1 FROM tube_watch WHERE user_id = ?1 AND video_id = ?2)
             ON CONFLICT(user_id, video_id) DO UPDATE SET
                 channel_id = CASE WHEN tube_signals.channel_id = '' THEN excluded.channel_id
                                   ELSE tube_signals.channel_id END,
                 title = CASE WHEN tube_signals.title = '' THEN excluded.title
                              ELSE tube_signals.title END,
                 duration_secs = COALESCE(excluded.duration_secs, tube_signals.duration_secs),
                 best_fraction = MAX(tube_signals.best_fraction, excluded.best_fraction),
                 best_secs = MAX(tube_signals.best_secs, excluded.best_secs),
                 watched_at = excluded.watched_at,
                 updated_at = excluded.updated_at",
            params![
                user_id,
                part.video_id,
                part.channel_id,
                part.title,
                duration,
                fraction,
                part.position_secs,
                now
            ],
        )?;
        if part.first_report {
            trim(&conn, user_id)?;
        }
        Ok(())
    }

    pub fn set_not_interested(
        &self,
        user_id: &str,
        video: &VideoFacts,
        rejected: bool,
        now: i64,
    ) -> ApiResult<()> {
        let conn = self.db().conn()?;
        if rejected {
            return mark(&conn, user_id, video, "rejected_at", now);
        }
        conn.execute(
            "UPDATE tube_signals SET rejected_at = NULL WHERE user_id = ?1 AND video_id = ?2",
            params![user_id, video.video_id],
        )?;
        Ok(())
    }

    /// Those of `video_ids` this person marked "Not interested".
    pub fn rejected_among(
        &self,
        user_id: &str,
        video_ids: &[String],
    ) -> ApiResult<HashSet<String>> {
        if video_ids.is_empty() {
            return Ok(HashSet::new());
        }
        let conn = self.db().conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT video_id FROM tube_signals
             WHERE user_id = ?1 AND rejected_at IS NOT NULL
               AND video_id IN (SELECT value FROM json_each(?2))",
        )?;
        let rows = stmt.query_map(
            params![user_id, super::account::json_ids(video_ids)?],
            |r| r.get(0),
        )?;
        Ok(rows.collect::<Result<HashSet<_>, _>>()?)
    }

    /// Those of `video_ids` that must not be suggested: marked "Not interested", liked or saved,
    /// whenever that was. Watched videos are checked against the history instead.
    pub fn settled_among(&self, user_id: &str, video_ids: &[String]) -> ApiResult<HashSet<String>> {
        let mut settled = self.rejected_among(user_id, video_ids)?;
        if video_ids.is_empty() {
            return Ok(settled);
        }
        let conn = self.db().conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT i.video_id FROM tube_playlists p
             JOIN tube_playlist_items i ON i.playlist_id = p.id
             WHERE p.user_id = ?1 AND p.kind IN ('liked', 'watch_later')
               AND i.video_id IN (SELECT value FROM json_each(?2))",
        )?;
        let rows = stmt.query_map(
            params![user_id, super::account::json_ids(video_ids)?],
            |r| r.get(0),
        )?;
        for id in rows {
            settled.insert(id?);
        }
        Ok(settled)
    }

    /// Forgets everything learned. History, likes and subscriptions stay, but whatever they
    /// held before this moment is no longer learned from.
    pub fn reset_taste(&self, user_id: &str, now: i64) -> ApiResult<()> {
        let mut conn = self.db().conn()?;
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "DELETE FROM tube_signals WHERE user_id = ?1",
            params![user_id],
        )?;
        // Rounded up: history written earlier within this same second must not count.
        tx.execute(
            "INSERT INTO tube_taste_resets (user_id, reset_at) VALUES (?1, ?2)
             ON CONFLICT(user_id) DO UPDATE SET reset_at = excluded.reset_at",
            params![user_id, now + 1],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Reads one person's history since their last reset.
    pub fn taste_history(&self, user_id: &str) -> ApiResult<TasteHistory> {
        let conn = self.db().conn()?;
        let since = reset_at(&conn, user_id)?;
        let since_iso = super::unix_to_iso(since).unwrap_or_default();
        let mut history = TasteHistory::default();

        let mut stmt = conn.prepare_cached(
            "SELECT video_id, channel_id, title, kind, duration_secs, views, published_at,
                    shown_count, last_shown_at, opened_at, best_fraction, best_secs, watched_at,
                    rejected_at
             FROM tube_signals WHERE user_id = ?1 ORDER BY updated_at DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![user_id, MAX_SIGNALS_READ], |r| {
            Ok(SignalRow {
                facts: VideoFacts {
                    video_id: r.get(0)?,
                    channel_id: r.get(1)?,
                    title: r.get(2)?,
                    kind: TubeVideoKind::parse(&r.get::<_, String>(3)?),
                    duration_secs: to_u64(r.get(4)?),
                    views: to_u64(r.get(5)?),
                    usual_views: None,
                    published_at: r.get(6)?,
                },
                shown_count: r.get(7)?,
                last_shown_at: r.get(8)?,
                opened_at: r.get(9)?,
                best_fraction: r.get(10)?,
                best_secs: r.get(11)?,
                watched_at: r.get(12)?,
                rejected_at: r.get(13)?,
            })
        })?;
        for row in rows {
            let row = row?;
            history.signals.insert(row.facts.video_id.clone(), row);
        }

        let mut stmt = conn.prepare_cached(
            "SELECT video_id, channel_id, title, position_secs, duration_secs, completed,
                    watched_at
             FROM tube_watch WHERE user_id = ?1 AND watched_at >= ?2
             ORDER BY watched_at DESC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![user_id, since_iso, MAX_WATCHED], |r| {
            let duration_secs: f64 = r.get(4)?;
            Ok((
                WatchedRow {
                    facts: VideoFacts {
                        video_id: r.get(0)?,
                        channel_id: r.get(1)?,
                        title: r.get(2)?,
                        duration_secs: (duration_secs >= 1.0).then(|| duration_secs.round() as u64),
                        ..VideoFacts::default()
                    },
                    position_secs: r.get(3)?,
                    duration_secs,
                    completed: r.get::<_, i64>(5)? != 0,
                    watched_at: 0,
                },
                r.get::<_, String>(6)?,
            ))
        })?;
        for row in rows {
            let (mut row, watched_at) = row?;
            let Some(at) = iso_to_unix(&watched_at) else {
                continue;
            };
            row.watched_at = at;
            history.watched.insert(row.facts.video_id.clone(), row);
        }

        let mut stmt = conn.prepare_cached(
            "SELECT i.video_id, i.channel_id, i.title, i.duration_secs, i.added_at
             FROM tube_playlist_items i JOIN tube_playlists p ON p.id = i.playlist_id
             WHERE p.user_id = ?1 AND p.kind = ?2 AND i.added_at >= ?3
             ORDER BY i.added_at DESC LIMIT ?4",
        )?;
        for (kind, into) in [
            ("liked", &mut history.liked),
            ("watch_later", &mut history.watch_later),
        ] {
            let rows = stmt.query_map(params![user_id, kind, since_iso, MAX_SAVED], |r| {
                Ok((
                    VideoFacts {
                        video_id: r.get(0)?,
                        channel_id: r.get(1)?,
                        title: r.get(2)?,
                        duration_secs: to_u64(r.get(3)?),
                        ..VideoFacts::default()
                    },
                    r.get::<_, String>(4)?,
                ))
            })?;
            for row in rows {
                let (facts, added_at) = row?;
                if let Some(added_at) = iso_to_unix(&added_at) {
                    into.insert(facts.video_id.clone(), SavedRow { facts, added_at });
                }
            }
        }

        let mut stmt = conn.prepare_cached(
            "SELECT channel_id, created_at FROM tube_subscriptions WHERE user_id = ?1",
        )?;
        let rows = stmt.query_map(params![user_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (channel_id, created_at) = row?;
            history
                .subscriptions
                .insert(channel_id, iso_to_unix(&created_at).unwrap_or(0));
        }
        Ok(history)
    }

    /// Videos at least [`POPULAR_MIN_PEOPLE`] *other* people finished in the last month, most
    /// watched first. Skips anyone who turned learning off, paused their history, or reset
    /// since; imported history does not count. Never says who watched or how many did.
    pub fn popular_ids(&self, user_id: &str, limit: usize, now: i64) -> ApiResult<Vec<String>> {
        let conn = self.db().conn()?;
        let cutoff = super::unix_to_iso(now - POPULAR_DAYS * 86_400).unwrap_or_default();
        let mut stmt = conn.prepare_cached(
            "SELECT w.video_id FROM tube_watch w
             JOIN users u ON u.id = w.user_id
             LEFT JOIN tube_prefs p ON p.user_id = w.user_id
             LEFT JOIN tube_taste_resets r ON r.user_id = w.user_id
             WHERE w.completed = 1 AND w.watched_at >= ?2
               -- An import marks a video as finished whatever they watched of it here.
               AND w.duration_secs > 0
               AND (w.position_secs >= w.duration_secs * 0.9
                    OR (w.duration_secs >= 120 AND w.duration_secs - w.position_secs < 30))
               AND w.user_id <> ?1
               AND (p.prefs_json IS NULL OR (
                    json_valid(p.prefs_json)
                    AND COALESCE(json_extract(p.prefs_json, '$.personalize'), 1) = 1
                    AND COALESCE(json_extract(p.prefs_json, '$.history_paused'), 0) = 0))
               AND (r.reset_at IS NULL
                    OR w.watched_at >= strftime('%Y-%m-%dT%H:%M:%fZ', r.reset_at, 'unixepoch'))
               AND NOT EXISTS (SELECT 1 FROM tube_watch mine
                               WHERE mine.user_id = ?1 AND mine.video_id = w.video_id)
               AND NOT EXISTS (SELECT 1 FROM tube_signals s
                               WHERE s.user_id = ?1 AND s.video_id = w.video_id
                                 AND s.rejected_at IS NOT NULL)
             GROUP BY w.video_id
             HAVING COUNT(DISTINCT w.user_id) >= ?3
             ORDER BY COUNT(DISTINCT w.user_id) DESC, MAX(w.watched_at) DESC, w.video_id
             LIMIT ?4",
        )?;
        let rows = stmt.query_map(
            params![
                user_id,
                cutoff,
                POPULAR_MIN_PEOPLE,
                i64::try_from(limit).unwrap_or(i64::MAX)
            ],
            |r| r.get(0),
        )?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use mchub_models::{
        TubeImportHistoryEntry, TubeImportHistoryRequest, TubePlaylistItemAddRequest,
        TubePlaylistKind, TubeProgressRequest,
    };

    const NOW: i64 = 1_800_000_000;
    const DAY: i64 = 86_400;
    const CHANNEL: &str = "UCaaaaaaaaaaaaaaaaaaaaaa";

    fn store() -> (tempfile::TempDir, TubeAccountStore) {
        let dir = tempfile::tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
        for n in 1..=5 {
            db.upsert_user(&format!("u{n}"), &format!("user{n}"), "User", false, None)
                .unwrap();
        }
        (dir, TubeAccountStore::new(db, crate::tube::test_crypto()))
    }

    fn vid(n: usize) -> String {
        format!("sig{n:08}")
    }

    fn facts(n: usize) -> VideoFacts {
        VideoFacts {
            video_id: vid(n),
            channel_id: CHANNEL.into(),
            title: format!("Video {n}"),
            duration_secs: Some(600),
            ..VideoFacts::default()
        }
    }

    fn watch(store: &TubeAccountStore, user: &str, n: usize, position: f64) {
        store
            .record_progress(
                user,
                &TubeProgressRequest {
                    video_id: vid(n),
                    position_secs: position,
                    duration_secs: 600.0,
                    title: Some(format!("Video {n}")),
                    channel_id: Some(CHANNEL.into()),
                    channel_name: Some("Alpha".into()),
                    device_id: None,
                    completed: None,
                },
            )
            .unwrap();
    }

    fn set_prefs(store: &TubeAccountStore, user: &str, change: impl FnOnce(&mut TubePrefs)) {
        let mut prefs = store.get_prefs(user).unwrap().prefs;
        change(&mut prefs);
        store.put_prefs(user, prefs).unwrap();
    }

    fn signal_count(store: &TubeAccountStore, user: &str) -> i64 {
        store
            .db()
            .conn()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM tube_signals WHERE user_id = ?1",
                params![user],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// The one event for video `n`, seen from `later` seconds in the future.
    fn event(store: &TubeAccountStore, user: &str, n: usize, later: i64) -> Option<Event> {
        store
            .taste_history(user)
            .unwrap()
            .events(&HashMap::new(), crate::tube::now_unix() + later)
            .into_iter()
            .find(|e| e.facts.video_id == vid(n))
    }

    #[test]
    fn a_rewatch_is_not_giving_up() {
        let (_dir, store) = store();
        watch(&store, "u1", 1, 600.0);
        watch(&store, "u1", 1, 20.0);
        let row = store.get_watch_state("u1", &vid(1)).unwrap().unwrap();
        assert!(!row.completed, "history shows the new position");
        assert_eq!(event(&store, "u1", 1, DAY).unwrap().enjoyed, 1.0);
    }

    #[test]
    fn finished_before_this_feature_existed_still_counts_as_finished() {
        let (_dir, store) = store();
        store
            .db()
            .upsert_tube_watch_progress(
                "u1",
                &vid(1),
                600.0,
                600.0,
                true,
                Some("Video"),
                Some(CHANNEL),
                None,
                "",
            )
            .unwrap();
        watch(&store, "u1", 1, 20.0);
        assert_eq!(event(&store, "u1", 1, DAY).unwrap().enjoyed, 1.0);
    }

    #[test]
    fn leaving_early_counts_only_once_they_have_left() {
        let (_dir, store) = store();
        watch(&store, "u1", 1, 42.0);
        assert_eq!(event(&store, "u1", 1, 60), None, "may still be playing");
        let left = event(&store, "u1", 1, STILL_WATCHING_SECS + 60).unwrap();
        assert!((left.enjoyed - 0.1).abs() < 0.01, "{}", left.enjoyed);
        assert_eq!(left.kind, EventKind::Watched);
    }

    #[test]
    fn half_an_hour_of_a_long_video_is_enjoying_it() {
        let (_dir, store) = store();
        let mut req = TubeProgressRequest {
            video_id: vid(1),
            position_secs: 1_800.0,
            duration_secs: 4.0 * 3_600.0,
            title: None,
            channel_id: None,
            channel_name: None,
            device_id: None,
            completed: None,
        };
        store.record_progress("u1", &req).unwrap();
        assert_eq!(event(&store, "u1", 1, DAY).unwrap().enjoyed, 1.0);
        req.video_id = vid(2);
        req.position_secs = 60.0;
        store.record_progress("u1", &req).unwrap();
        assert!(event(&store, "u1", 2, DAY).unwrap().enjoyed < 0.1);
    }

    #[test]
    fn shown_cards_count_once_per_visit_and_only_matter_later() {
        let (_dir, store) = store();
        let now = crate::tube::now_unix();
        let day = [facts(1), facts(2)];
        assert_eq!(store.note_shown("u1", &day, now).unwrap(), 2);
        assert_eq!(store.note_shown("u1", &day, now + 60).unwrap(), 0);
        assert_eq!(store.note_shown("u1", &day[..1], now + 3_600).unwrap(), 1);
        let history = store.taste_history("u1").unwrap();
        assert_eq!(
            (history.passed_over(&vid(1)), history.passed_over(&vid(2))),
            (2, 1)
        );
        assert_eq!(event(&store, "u1", 1, 2 * 3_600), None);
        let passed = event(&store, "u1", 1, DAY).unwrap();
        assert_eq!((passed.enjoyed, passed.kind), (0.0, EventKind::PassedOver));

        store.note_opened("u1", &facts(1), now).unwrap();
        assert_eq!(store.taste_history("u1").unwrap().passed_over(&vid(1)), 0);
        assert_eq!(
            event(&store, "u1", 1, DAY),
            None,
            "opened but never played says nothing"
        );
    }

    #[test]
    fn opening_a_live_stream_is_a_mild_yes() {
        let (_dir, store) = store();
        let mut live = facts(1);
        live.kind = TubeVideoKind::Live;
        store.note_opened("u1", &live, NOW).unwrap();
        let event = event(&store, "u1", 1, 0).unwrap();
        assert_eq!((event.enjoyed, event.weight), (0.7, 0.5));
    }

    #[test]
    fn not_interested_wins_until_undone_or_watched_later() {
        let (_dir, store) = store();
        let now = crate::tube::now_unix();
        watch(&store, "u1", 1, 600.0);
        store
            .set_not_interested("u1", &facts(1), true, now + 5)
            .unwrap();
        let rejected = event(&store, "u1", 1, DAY).unwrap();
        assert_eq!((rejected.enjoyed, rejected.weight), (0.0, 3.0));
        assert_eq!(
            store.rejected_among("u1", &[vid(1), vid(2)]).unwrap(),
            HashSet::from([vid(1)])
        );
        assert!(store.rejected_among("u2", &[vid(1)]).unwrap().is_empty());

        store
            .set_not_interested("u1", &facts(1), false, now + 6)
            .unwrap();
        assert_eq!(event(&store, "u1", 1, DAY).unwrap().enjoyed, 1.0);
        assert!(store.rejected_among("u1", &[vid(1)]).unwrap().is_empty());
    }

    #[test]
    fn likes_and_saves_are_evidence() {
        let (_dir, store) = store();
        for (n, kind) in [
            (1, TubePlaylistKind::Liked),
            (2, TubePlaylistKind::WatchLater),
        ] {
            let item = TubePlaylistItemAddRequest {
                video_id: vid(n),
                title: format!("Video {n}"),
                channel_id: CHANNEL.into(),
                channel_name: "Alpha".into(),
                duration_secs: Some(600),
            };
            store
                .toggle_builtin_playlist_item("u1", kind, &item)
                .unwrap();
        }
        assert_eq!(event(&store, "u1", 1, 0).unwrap().enjoyed, 1.0);
        assert_eq!(event(&store, "u1", 2, 0).unwrap().enjoyed, 0.8);

        // A reset forgets the lesson, but what they saved is still not worth suggesting.
        store.reset_taste("u1", crate::tube::now_unix()).unwrap();
        assert_eq!(event(&store, "u1", 1, 0), None);
        store
            .set_not_interested("u1", &facts(3), true, NOW)
            .unwrap();
        let ids: Vec<String> = (1..=4).map(vid).collect();
        assert_eq!(
            store.settled_among("u1", &ids).unwrap(),
            HashSet::from([vid(1), vid(2), vid(3)])
        );
        assert!(store.settled_among("u2", &ids).unwrap().is_empty());
    }

    #[test]
    fn events_say_when_and_from_what_they_chose() {
        let (_dir, store) = store();
        let now = crate::tube::now_unix();
        store.note_shown("u1", &[facts(1)], now - 900).unwrap();
        store.note_opened("u1", &facts(1), now - 600).unwrap();
        watch(&store, "u1", 1, 600.0);
        let picked = event(&store, "u1", 1, DAY).unwrap();
        assert_eq!((picked.kind, picked.suggested), (EventKind::Watched, true));
        assert_eq!(picked.chosen_at, now - 600);
        assert!(picked.at >= now);

        // Shown days ago, then found again by searching: not picked from suggestions.
        store.note_shown("u1", &[facts(2)], now - 3 * DAY).unwrap();
        store.note_opened("u1", &facts(2), now - 600).unwrap();
        watch(&store, "u1", 2, 600.0);
        assert!(!event(&store, "u1", 2, DAY).unwrap().suggested);
    }

    #[test]
    fn imports_are_marked_as_imports() {
        let (_dir, store) = store();
        let req = TubeImportHistoryRequest {
            items: vec![TubeImportHistoryEntry {
                video_id: vid(1),
                title: "Video".into(),
                channel_id: Some(CHANNEL.into()),
                channel_name: None,
                watched_at: "2026-01-01T00:00:00Z".into(),
            }],
            batch_index: 0,
            total_batches: 1,
        };
        store.import_history_batch("u1", &req).unwrap();
        assert_eq!(event(&store, "u1", 1, 0).unwrap().kind, EventKind::Imported);
    }

    #[test]
    fn nothing_is_recorded_while_off_or_paused() {
        let (_dir, store) = store();
        set_prefs(&store, "u1", |p| p.personalize = false);
        watch(&store, "u1", 1, 600.0);
        assert_eq!(signal_count(&store, "u1"), 0);
        assert!(store.get_watch_state("u1", &vid(1)).unwrap().is_some());

        set_prefs(&store, "u2", |p| p.history_paused = true);
        watch(&store, "u2", 1, 600.0);
        assert_eq!(signal_count(&store, "u2"), 0);
        assert!(!is_learning(&store.get_prefs("u1").unwrap().prefs));
        assert!(!is_learning(&store.get_prefs("u2").unwrap().prefs));
        assert!(is_learning(&store.get_prefs("u3").unwrap().prefs));
    }

    #[test]
    fn deleting_history_forgets_what_it_taught_but_keeps_rejections() {
        let (_dir, store) = store();
        for n in 1..=3 {
            watch(&store, "u1", n, 600.0);
        }
        watch(&store, "u2", 1, 600.0);
        let later = crate::tube::now_unix() + 5;
        store
            .set_not_interested("u1", &facts(3), true, later)
            .unwrap();

        assert!(store.delete_history_item("u1", &vid(1)).unwrap());
        assert_eq!(event(&store, "u1", 1, DAY), None);
        assert!(event(&store, "u1", 2, DAY).is_some());

        assert_eq!(store.clear_history("u1").unwrap(), 2);
        assert_eq!(event(&store, "u1", 2, DAY), None);
        assert_eq!(event(&store, "u1", 3, DAY).unwrap().enjoyed, 0.0);
        assert!(
            event(&store, "u2", 1, DAY).is_some(),
            "other people keep theirs"
        );
    }

    #[test]
    fn reset_forgets_the_past_but_not_the_future() {
        let (_dir, store) = store();
        watch(&store, "u1", 1, 600.0);
        watch(&store, "u2", 1, 600.0);
        store
            .set_not_interested("u1", &facts(2), true, NOW)
            .unwrap();
        store.reset_taste("u1", crate::tube::now_unix()).unwrap();
        assert!(store.taste_history("u1").unwrap().video_ids().is_empty());
        assert!(
            store.get_watch_state("u1", &vid(1)).unwrap().is_some(),
            "watch history itself stays"
        );
        assert_eq!(store.taste_history("u2").unwrap().video_ids().len(), 1);

        watch(&store, "u1", 4, 600.0);
        assert!(event(&store, "u1", 4, DAY).is_some());
    }

    #[test]
    fn finishing_before_a_reset_does_not_colour_what_comes_after() {
        let (_dir, store) = store();
        watch(&store, "u1", 1, 600.0);
        store
            .reset_taste("u1", crate::tube::now_unix() + 1)
            .unwrap();
        // Opened again and left after 42 seconds. History has it as finished until then.
        watch(&store, "u1", 1, 42.0);
        let row = store.db().conn().unwrap().query_row(
            "SELECT best_fraction FROM tube_signals WHERE user_id = 'u1'",
            [],
            |r| r.get::<_, f64>(0),
        );
        assert!((row.unwrap() - 0.07).abs() < 0.001);
    }

    #[test]
    fn a_late_progress_report_cannot_bring_back_cleared_history() {
        let (_dir, store) = store();
        let part = WatchedPart {
            video_id: &vid(1),
            channel_id: CHANNEL,
            title: "Video",
            duration_secs: 600.0,
            position_secs: 300.0,
            completed: false,
            first_report: true,
        };
        store.note_watched("u1", &part, NOW).unwrap();
        assert_eq!(signal_count(&store, "u1"), 0);
    }

    #[test]
    fn the_limit_drops_shown_videos_before_rejections() {
        let (_dir, store) = store();
        store
            .set_not_interested("u1", &facts(1), true, NOW)
            .unwrap();
        store
            .db()
            .conn()
            .unwrap()
            .execute(
                "WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < ?1)
                 INSERT INTO tube_signals (user_id, video_id, shown_count, updated_at)
                 SELECT 'u1', 'shown' || i, 1, ?2 + i FROM n",
                params![MAX_SIGNALS_PER_USER + 50, NOW],
            )
            .unwrap();
        store.note_opened("u1", &facts(2), NOW + DAY).unwrap();
        assert_eq!(signal_count(&store, "u1"), MAX_SIGNALS_PER_USER + 1);
        assert_eq!(store.rejected_among("u1", &[vid(1)]).unwrap().len(), 1);
    }

    #[test]
    fn old_and_excess_shown_rows_are_dropped() {
        let (_dir, store) = store();
        store.note_shown("u1", &[facts(1)], NOW).unwrap();
        store.note_opened("u1", &facts(2), NOW).unwrap();
        let later = NOW + (SHOWN_ONLY_DAYS + 1) * DAY;
        store.note_shown("u1", &[facts(3)], later).unwrap();
        let ids: HashSet<String> = store
            .taste_history("u1")
            .unwrap()
            .video_ids()
            .into_iter()
            .collect();
        assert_eq!(ids, HashSet::from([vid(2), vid(3)]));
    }

    #[test]
    fn popular_needs_three_other_people_and_respects_everyones_choices() {
        let (_dir, store) = store();
        let now = crate::tube::now_unix() + 10;
        let popular = |user: &str| store.popular_ids(user, 10, now).unwrap();
        for user in ["u1", "u2"] {
            watch(&store, user, 1, 600.0);
        }
        watch(&store, "u3", 1, 100.0);
        assert!(popular("u5").is_empty(), "two finished, one gave up");
        // An import that lists the video marks it as finished, but does not make it so.
        let import = TubeImportHistoryRequest {
            items: vec![TubeImportHistoryEntry {
                video_id: vid(1),
                title: "Video".into(),
                channel_id: Some(CHANNEL.into()),
                channel_name: None,
                watched_at: super::super::unix_to_iso(now).unwrap(),
            }],
            batch_index: 0,
            total_batches: 1,
        };
        store.import_history_batch("u3", &import).unwrap();
        assert!(popular("u5").is_empty(), "imports do not count");
        watch(&store, "u3", 1, 600.0);
        assert_eq!(popular("u5"), vec![vid(1)]);
        assert!(popular("u1").is_empty(), "already watched it");
        assert!(
            store
                .popular_ids("u5", 10, now + 40 * DAY)
                .unwrap()
                .is_empty(),
            "too long ago"
        );

        store
            .set_not_interested("u5", &facts(1), true, now)
            .unwrap();
        assert!(popular("u5").is_empty());
        assert_eq!(popular("u4"), vec![vid(1)]);

        // Any one of the three opting out takes it below the threshold.
        set_prefs(&store, "u3", |p| p.personalize = false);
        assert!(popular("u4").is_empty());
        set_prefs(&store, "u3", |p| p.personalize = true);
        assert_eq!(popular("u4"), vec![vid(1)]);
        set_prefs(&store, "u3", |p| p.history_paused = true);
        assert!(popular("u4").is_empty());
        set_prefs(&store, "u3", |p| p.history_paused = false);
        store.reset_taste("u3", now).unwrap();
        assert!(popular("u4").is_empty());
    }

    #[test]
    fn deleting_the_account_deletes_everything_learned() {
        let (_dir, store) = store();
        watch(&store, "u1", 1, 600.0);
        store.reset_taste("u1", NOW).unwrap();
        watch(&store, "u1", 2, 600.0);
        store.db().delete_user_mchub_data("u1").unwrap();
        assert_eq!(signal_count(&store, "u1"), 0);
        let resets: i64 = store
            .db()
            .conn()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM tube_taste_resets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(resets, 0);
    }
}
