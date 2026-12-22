//! Which channels are official artists: a permanent, shared lookup result cache in
//! `tube-cache.sqlite` (`tube_channel_kinds`) used by the subscription import review.

use super::cache::TubeCache;
use crate::error::ApiResult;
use mchub_models::TubeImportKind;
use rusqlite::params;
use std::collections::{HashMap, HashSet};

/// Failed lookups before a channel is given up on.
const MAX_ATTEMPTS: u32 = 5;
const BASE_BACKOFF_SECS: i64 = 10 * 60;
const MAX_BACKOFF_SECS: i64 = 24 * 3_600;
/// "Gone" and "gave up" can be YouTube's fault rather than the channel's (a page McHub could not
/// read looks the same as a missing one), so a review that still wants them asks again after this.
const RECHECK_SECS: i64 = 7 * 86_400;
/// How long a channel steps aside after its lookup hit a rate limit.
const DEFER_SECS: i64 = 3_600;

/// Outcome recorded for a channel. Channels absent from a result map are still to be looked up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelKindState {
    /// Classified; permanent except for `Unavailable`. Never `TubeImportKind::Unchecked`.
    Decided(TubeImportKind),
    /// Every attempt failed; left alone for a week.
    GaveUp,
}

fn kind_to_db(kind: TubeImportKind) -> Option<&'static str> {
    match kind {
        TubeImportKind::Topic => Some("topic"),
        TubeImportKind::Artist => Some("artist"),
        TubeImportKind::Other => Some("other"),
        TubeImportKind::Unavailable => Some("unavailable"),
        TubeImportKind::Unchecked => None,
    }
}

fn kind_from_db(raw: &str) -> Option<TubeImportKind> {
    match raw {
        "topic" => Some(TubeImportKind::Topic),
        "artist" => Some(TubeImportKind::Artist),
        "other" => Some(TubeImportKind::Other),
        "unavailable" => Some(TubeImportKind::Unavailable),
        _ => None,
    }
}

impl TubeCache {
    /// Recorded outcomes for `channel_ids`.
    pub fn get_channel_kinds(
        &self,
        channel_ids: &[String],
    ) -> ApiResult<HashMap<String, ChannelKindState>> {
        if channel_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT channel_id, kind, attempts FROM tube_channel_kinds
             WHERE channel_id IN (SELECT value FROM json_each(?1))",
        )?;
        let rows = stmt.query_map(params![serde_json::to_string(channel_ids)?], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, u32>(2)?,
            ))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (channel_id, kind, attempts) = row?;
            let state = match kind.as_deref().and_then(kind_from_db) {
                Some(kind) => ChannelKindState::Decided(kind),
                None if attempts >= MAX_ATTEMPTS => ChannelKindState::GaveUp,
                None => continue,
            };
            out.insert(channel_id, state);
        }
        Ok(out)
    }

    /// Up to `limit` distinct ids of `channel_ids` that should be looked up at `now`, in input
    /// order: never answered and not waiting out a failure, or due a recheck.
    pub fn due_channel_kind_lookups(
        &self,
        channel_ids: &[String],
        now: i64,
        limit: usize,
    ) -> ApiResult<Vec<String>> {
        if channel_ids.is_empty() || limit == 0 {
            return Ok(Vec::new());
        }
        let conn = self.conn()?;
        let mut stmt = conn.prepare(
            "SELECT j.value FROM json_each(?1) j
             LEFT JOIN tube_channel_kinds k ON k.channel_id = j.value
             WHERE k.channel_id IS NULL
                OR (k.kind IS NULL AND k.attempts < ?2 AND k.next_attempt_at <= ?3)
                OR ((k.kind = 'unavailable' OR (k.kind IS NULL AND k.attempts >= ?2))
                    AND k.checked_at <= ?3 - ?4)
             ORDER BY j.key",
        )?;
        let mut rows = stmt.query(params![
            serde_json::to_string(channel_ids)?,
            MAX_ATTEMPTS,
            now,
            RECHECK_SECS
        ])?;
        let mut seen = HashSet::new();
        let mut due = Vec::new();
        while due.len() < limit {
            let Some(row) = rows.next()? else { break };
            let channel_id: String = row.get(0)?;
            if seen.insert(channel_id.clone()) {
                due.push(channel_id);
            }
        }
        Ok(due)
    }

    /// Records a lookup's answer. The first one stands, except that a channel recorded as
    /// unavailable can turn out to exist. `Unchecked` is not an answer.
    pub fn record_channel_kind(
        &self,
        channel_id: &str,
        kind: TubeImportKind,
        now: i64,
    ) -> ApiResult<()> {
        let Some(kind) = kind_to_db(kind) else {
            return Ok(());
        };
        self.conn()?.execute(
            "INSERT INTO tube_channel_kinds (channel_id, kind, checked_at) VALUES (?1, ?2, ?3)
             ON CONFLICT(channel_id) DO UPDATE SET
                 kind = excluded.kind, checked_at = excluded.checked_at
             WHERE kind IS NULL OR kind = 'unavailable'",
            params![channel_id, kind, now],
        )?;
        Ok(())
    }

    /// Records a failed lookup: the next one waits 10 minutes, doubling each time up to 24 h.
    /// Never changes a decision.
    pub fn record_channel_kind_failure(&self, channel_id: &str, now: i64) -> ApiResult<()> {
        self.conn()?.execute(
            "INSERT INTO tube_channel_kinds (channel_id, attempts, next_attempt_at, checked_at)
             VALUES (?1, 1, ?2 + ?3, ?2)
             ON CONFLICT(channel_id) DO UPDATE SET
                 attempts = attempts + 1,
                 next_attempt_at = ?2 + min(?3 << min(attempts, 16), ?4),
                 checked_at = ?2
             WHERE kind IS NULL OR kind = 'unavailable'",
            params![channel_id, now, BASE_BACKOFF_SECS, MAX_BACKOFF_SECS],
        )?;
        Ok(())
    }

    /// Lets the channels behind this one go first after a rate limit. Not counted as an
    /// attempt, but a channel YouTube always refuses must not hold up the rest.
    pub fn defer_channel_kind_lookup(&self, channel_id: &str, now: i64) -> ApiResult<()> {
        self.conn()?.execute(
            "INSERT INTO tube_channel_kinds (channel_id, next_attempt_at) VALUES (?1, ?2)
             ON CONFLICT(channel_id) DO UPDATE SET
                 next_attempt_at = MAX(next_attempt_at, excluded.next_attempt_at)
             WHERE kind IS NULL",
            params![channel_id, now + DEFER_SECS],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_700_000_000;

    fn temp_cache() -> (tempfile::TempDir, TubeCache) {
        let dir = tempfile::tempdir().expect("tempdir");
        let cache = TubeCache::open(dir.path()).expect("open cache");
        (dir, cache)
    }

    fn ids(raw: &[&str]) -> Vec<String> {
        raw.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn due_lookups_keep_input_order_dedupe_and_limit() {
        let (_dir, cache) = temp_cache();
        cache
            .record_channel_kind("b", TubeImportKind::Artist, NOW)
            .unwrap();
        let wanted = ids(&["d", "b", "c", "d", "a", "e"]);
        assert_eq!(
            cache.due_channel_kind_lookups(&wanted, NOW, 3).unwrap(),
            ids(&["d", "c", "a"])
        );
        assert!(cache
            .due_channel_kind_lookups(&wanted, NOW, 0)
            .unwrap()
            .is_empty());

        let many: Vec<String> = (0..5_000).map(|n| format!("UC{n:022}")).collect();
        assert_eq!(
            cache
                .due_channel_kind_lookups(&many, NOW, usize::MAX)
                .unwrap(),
            many
        );
        assert!(cache.get_channel_kinds(&many).unwrap().is_empty());
    }

    #[test]
    fn failures_back_off_then_give_up() {
        let (_dir, cache) = temp_cache();
        let one = ids(&["a"]);
        let is_due = |at: i64| {
            !cache
                .due_channel_kind_lookups(&one, at, 1)
                .unwrap()
                .is_empty()
        };
        let mut now = NOW;
        for wait in [600, 1_200, 2_400, 4_800] {
            cache.record_channel_kind_failure("a", now).unwrap();
            assert!(cache.get_channel_kinds(&one).unwrap().is_empty());
            assert!(!is_due(now + wait - 1), "still waiting {wait}s");
            assert!(is_due(now + wait), "due after {wait}s");
            now += wait;
        }
        cache.record_channel_kind_failure("a", now).unwrap();
        assert_eq!(
            cache.get_channel_kinds(&one).unwrap()["a"],
            ChannelKindState::GaveUp
        );
        assert!(!is_due(now + RECHECK_SECS - 1));
        assert!(is_due(now + RECHECK_SECS));

        // Later failures stay capped at a day.
        for _ in 0..10 {
            cache.record_channel_kind_failure("a", now).unwrap();
        }
        let next: i64 = cache
            .conn()
            .unwrap()
            .query_row(
                "SELECT next_attempt_at FROM tube_channel_kinds WHERE channel_id = 'a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(next, now + MAX_BACKOFF_SECS);
    }

    #[test]
    fn unavailable_channels_are_rechecked_and_can_come_back() {
        let (_dir, cache) = temp_cache();
        let one = ids(&["a"]);
        let due = |at: i64| cache.due_channel_kind_lookups(&one, at, 1).unwrap() == one;
        cache
            .record_channel_kind("a", TubeImportKind::Unavailable, NOW)
            .unwrap();
        assert!(!due(NOW + RECHECK_SECS - 1));
        let later = NOW + RECHECK_SECS;
        assert!(due(later));
        // A failed recheck keeps the answer and waits another week.
        cache.record_channel_kind_failure("a", later).unwrap();
        assert_eq!(
            cache.get_channel_kinds(&one).unwrap()["a"],
            ChannelKindState::Decided(TubeImportKind::Unavailable)
        );
        assert!(!due(later + RECHECK_SECS - 1));
        cache
            .record_channel_kind("a", TubeImportKind::Artist, later + RECHECK_SECS)
            .unwrap();
        assert_eq!(
            cache.get_channel_kinds(&one).unwrap()["a"],
            ChannelKindState::Decided(TubeImportKind::Artist)
        );
        assert!(!due(NOW + 10 * 365 * 86_400));
    }

    #[test]
    fn deferred_lookups_step_aside_without_using_an_attempt() {
        let (_dir, cache) = temp_cache();
        let two = ids(&["a", "b"]);
        cache.defer_channel_kind_lookup("a", NOW).unwrap();
        assert_eq!(
            cache.due_channel_kind_lookups(&two, NOW, 2).unwrap(),
            ids(&["b"])
        );
        assert_eq!(
            cache
                .due_channel_kind_lookups(&two, NOW + DEFER_SECS, 2)
                .unwrap(),
            two
        );
        let attempts: i64 = cache
            .conn()
            .unwrap()
            .query_row("SELECT attempts FROM tube_channel_kinds", [], |r| r.get(0))
            .unwrap();
        assert_eq!(attempts, 0);
    }

    #[test]
    fn decisions_are_permanent() {
        let (_dir, cache) = temp_cache();
        let all = ids(&["a", "b", "c", "d"]);
        cache.record_channel_kind_failure("a", NOW).unwrap();
        for (id, kind) in [
            ("a", TubeImportKind::Artist),
            ("b", TubeImportKind::Topic),
            ("c", TubeImportKind::Unavailable),
            ("d", TubeImportKind::Unchecked),
        ] {
            cache.record_channel_kind(id, kind, NOW).unwrap();
        }
        cache.record_channel_kind_failure("a", NOW).unwrap();
        cache
            .record_channel_kind("a", TubeImportKind::Other, NOW)
            .unwrap();
        cache.prune(NOW + 10 * 365 * 86_400).unwrap();

        let kinds = cache.get_channel_kinds(&all).unwrap();
        assert_eq!(
            kinds["a"],
            ChannelKindState::Decided(TubeImportKind::Artist)
        );
        assert_eq!(kinds["b"], ChannelKindState::Decided(TubeImportKind::Topic));
        assert_eq!(
            kinds["c"],
            ChannelKindState::Decided(TubeImportKind::Unavailable)
        );
        assert!(!kinds.contains_key("d"));
    }
}
