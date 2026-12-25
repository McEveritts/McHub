//! Smart playlist rule validator, bound-parameter SQL compiler, and evaluator.
//!
//! Every rule is compiled strictly from the closed [`MusicSmartField`] and [`MusicSmartOp`] enums
//! into parameterized SQLite queries (`?1`, `?2`, ...). User values are NEVER interpolated into
//! SQL text. `InPlaylist` rules enforce playlist membership/ownership access checks so a user can
//! never probe another user's private playlists through smart rules.

use crate::crypto::Crypto;
use crate::error::{ApiError, ApiResult};
use crate::music::library::hydrate_tracks_by_ids;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, SecondsFormat, Utc};
use mchub_models::{
    cmp_music_sort_keys, is_valid_music_entity_id, music_sort_key, MusicSmartField, MusicSmartOp,
    MusicSmartRule, MusicSmartRules, MusicSort, MusicTrack, SortDir,
};
use rusqlite::types::Value as SqlValue;
use rusqlite::{params, params_from_iter, Connection};
use std::cmp::Ordering;

/// Maximum number of predicate rules in a single smart playlist definition.
pub const MUSIC_SMART_MAX_RULES: usize = 50;
/// Maximum number of tracks returned by a smart playlist evaluation or preview.
pub const MUSIC_SMART_MAX_LIMIT: u32 = 1_000;
/// Maximum character length for a single rule's `value` string.
pub const MUSIC_SMART_MAX_VALUE_CHARS: usize = 256;
/// Maximum lookback window for `InLastDays` / `NotInLastDays`.
pub const MUSIC_SMART_MAX_DAYS: i64 = 36_500;

/// Compiled parameterized `WHERE` fragment (always rooted at `lt.user_id = ?1`).
#[derive(Clone, Debug)]
pub struct CompiledSmartWhere {
    pub where_sql: String,
    pub params: Vec<SqlValue>,
}

/// Validates every rule, field/op pairing, value format, and cap in `rules`.
pub fn validate_rules(rules: &MusicSmartRules) -> ApiResult<()> {
    // Compiling against a dummy user_id/timestamp validates every invariant identically.
    let _ = compile_smart_where("validate", rules, Utc::now())?;
    Ok(())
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

fn parse_bool_value(raw: &str) -> ApiResult<i64> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(1),
        "0" | "false" | "no" => Ok(0),
        _ => Err(ApiError::BadRequest(format!(
            "Invalid boolean smart rule value '{raw}'"
        ))),
    }
}

fn parse_non_neg_int(raw: &str, field_name: &str, max: i64) -> ApiResult<i64> {
    let val = raw.trim().parse::<i64>().map_err(|_| {
        ApiError::BadRequest(format!(
            "Invalid integer value '{raw}' for smart rule field '{field_name}'"
        ))
    })?;
    if val < 0 || val > max {
        return Err(ApiError::BadRequest(format!(
            "Smart rule value for '{field_name}' must be between 0 and {max}"
        )));
    }
    Ok(val)
}

enum ParsedTimestamp {
    /// Exact UTC instant formatted as RFC3339 millis (`YYYY-MM-DDTHH:MM:SS.sssZ`).
    Exact(String),
    /// Calendar day range `[start_iso, next_day_iso)`.
    DayRange { start: String, next_day: String },
}

fn parse_timestamp_value(raw: &str) -> ApiResult<ParsedTimestamp> {
    let trimmed = raw.trim();
    if trimmed.len() == 10 {
        if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
            let start_dt = date
                .and_hms_opt(0, 0, 0)
                .ok_or_else(|| ApiError::BadRequest("Invalid date value".into()))?;
            let next_date = date
                .succ_opt()
                .ok_or_else(|| ApiError::BadRequest("Date value out of range".into()))?;
            let next_dt = next_date
                .and_hms_opt(0, 0, 0)
                .ok_or_else(|| ApiError::BadRequest("Invalid date value".into()))?;
            return Ok(ParsedTimestamp::DayRange {
                start: DateTime::<Utc>::from_naive_utc_and_offset(start_dt, Utc)
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
                next_day: DateTime::<Utc>::from_naive_utc_and_offset(next_dt, Utc)
                    .to_rfc3339_opts(SecondsFormat::Millis, true),
            });
        }
    }
    let dt = DateTime::parse_from_rfc3339(trimmed).map_err(|_| {
        ApiError::BadRequest(format!(
            "Invalid timestamp '{trimmed}' (expected RFC3339 or YYYY-MM-DD)"
        ))
    })?;
    Ok(ParsedTimestamp::Exact(
        dt.with_timezone(&Utc)
            .to_rfc3339_opts(SecondsFormat::Millis, true),
    ))
}

fn push_param(params: &mut Vec<SqlValue>, val: SqlValue) -> String {
    params.push(val);
    format!("?{}", params.len())
}

fn compile_text_rule(
    expr: &str,
    op: MusicSmartOp,
    value: &str,
    params: &mut Vec<SqlValue>,
) -> ApiResult<String> {
    let trimmed = value.trim();
    match op {
        MusicSmartOp::Contains => {
            let pat = format!("%{}%", escape_like(&trimmed.to_ascii_lowercase()));
            let p = push_param(params, SqlValue::Text(pat));
            Ok(format!("lower({expr}) LIKE {p} ESCAPE '\\'"))
        }
        MusicSmartOp::NotContains => {
            let pat = format!("%{}%", escape_like(&trimmed.to_ascii_lowercase()));
            let p = push_param(params, SqlValue::Text(pat));
            Ok(format!("NOT (lower({expr}) LIKE {p} ESCAPE '\\')"))
        }
        MusicSmartOp::Is => {
            let p = push_param(params, SqlValue::Text(trimmed.to_ascii_lowercase()));
            Ok(format!("lower(trim({expr})) = {p}"))
        }
        MusicSmartOp::IsNot => {
            let p = push_param(params, SqlValue::Text(trimmed.to_ascii_lowercase()));
            Ok(format!("lower(trim({expr})) <> {p}"))
        }
        _ => Err(ApiError::BadRequest(
            "Text smart rule only supports contains, not_contains, is, or is_not".into(),
        )),
    }
}

fn compile_int_rule(
    expr: &str,
    nullable: bool,
    field_name: &str,
    max: i64,
    op: MusicSmartOp,
    value: &str,
    params: &mut Vec<SqlValue>,
) -> ApiResult<String> {
    let n = parse_non_neg_int(value, field_name, max)?;
    let p = push_param(params, SqlValue::Integer(n));
    match op {
        MusicSmartOp::Is => {
            if nullable {
                Ok(format!("({expr} IS NOT NULL AND {expr} = {p})"))
            } else {
                Ok(format!("{expr} = {p}"))
            }
        }
        MusicSmartOp::IsNot => {
            if nullable {
                Ok(format!("({expr} IS NULL OR {expr} <> {p})"))
            } else {
                Ok(format!("{expr} <> {p}"))
            }
        }
        MusicSmartOp::Gt => {
            if nullable {
                Ok(format!("({expr} IS NOT NULL AND {expr} > {p})"))
            } else {
                Ok(format!("{expr} > {p}"))
            }
        }
        MusicSmartOp::Lt => {
            if nullable {
                Ok(format!("({expr} IS NOT NULL AND {expr} < {p})"))
            } else {
                Ok(format!("{expr} < {p}"))
            }
        }
        _ => Err(ApiError::BadRequest(format!(
            "Numeric smart rule '{field_name}' only supports is, is_not, gt, or lt"
        ))),
    }
}

fn compile_bool_rule(
    expr: &str,
    field_name: &str,
    op: MusicSmartOp,
    value: &str,
    params: &mut Vec<SqlValue>,
) -> ApiResult<String> {
    match op {
        MusicSmartOp::IsTrue => Ok(format!("{expr} = 1")),
        MusicSmartOp::IsFalse => Ok(format!("{expr} = 0")),
        MusicSmartOp::Is => {
            let b = parse_bool_value(value)?;
            let p = push_param(params, SqlValue::Integer(b));
            Ok(format!("{expr} = {p}"))
        }
        MusicSmartOp::IsNot => {
            let b = parse_bool_value(value)?;
            let p = push_param(params, SqlValue::Integer(b));
            Ok(format!("{expr} <> {p}"))
        }
        _ => Err(ApiError::BadRequest(format!(
            "Boolean smart rule '{field_name}' only supports is_true, is_false, is, or is_not"
        ))),
    }
}

fn compile_timestamp_rule(
    expr: &str,
    nullable: bool,
    field_name: &str,
    op: MusicSmartOp,
    value: &str,
    now: DateTime<Utc>,
    params: &mut Vec<SqlValue>,
) -> ApiResult<String> {
    match op {
        MusicSmartOp::InLastDays => {
            let days = parse_non_neg_int(value, field_name, MUSIC_SMART_MAX_DAYS)?;
            let cutoff = (now - ChronoDuration::days(days))
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            let p = push_param(params, SqlValue::Text(cutoff));
            if nullable {
                Ok(format!("({expr} IS NOT NULL AND {expr} >= {p})"))
            } else {
                Ok(format!("{expr} >= {p}"))
            }
        }
        MusicSmartOp::NotInLastDays => {
            let days = parse_non_neg_int(value, field_name, MUSIC_SMART_MAX_DAYS)?;
            let cutoff = (now - ChronoDuration::days(days))
                .to_rfc3339_opts(SecondsFormat::Millis, true);
            let p = push_param(params, SqlValue::Text(cutoff));
            if nullable {
                Ok(format!("({expr} IS NULL OR {expr} < {p})"))
            } else {
                Ok(format!("{expr} < {p}"))
            }
        }
        MusicSmartOp::Gt => match parse_timestamp_value(value)? {
            ParsedTimestamp::Exact(ts) => {
                let p = push_param(params, SqlValue::Text(ts));
                if nullable {
                    Ok(format!("({expr} IS NOT NULL AND {expr} > {p})"))
                } else {
                    Ok(format!("{expr} > {p}"))
                }
            }
            ParsedTimestamp::DayRange { next_day, .. } => {
                let p = push_param(params, SqlValue::Text(next_day));
                if nullable {
                    Ok(format!("({expr} IS NOT NULL AND {expr} >= {p})"))
                } else {
                    Ok(format!("{expr} >= {p}"))
                }
            }
        },
        MusicSmartOp::Lt => match parse_timestamp_value(value)? {
            ParsedTimestamp::Exact(ts) | ParsedTimestamp::DayRange { start: ts, .. } => {
                let p = push_param(params, SqlValue::Text(ts));
                if nullable {
                    Ok(format!("({expr} IS NOT NULL AND {expr} < {p})"))
                } else {
                    Ok(format!("{expr} < {p}"))
                }
            }
        },
        MusicSmartOp::Is => match parse_timestamp_value(value)? {
            ParsedTimestamp::Exact(ts) => {
                let p = push_param(params, SqlValue::Text(ts));
                if nullable {
                    Ok(format!("({expr} IS NOT NULL AND {expr} = {p})"))
                } else {
                    Ok(format!("{expr} = {p}"))
                }
            }
            ParsedTimestamp::DayRange { start, next_day } => {
                let p1 = push_param(params, SqlValue::Text(start));
                let p2 = push_param(params, SqlValue::Text(next_day));
                if nullable {
                    Ok(format!(
                        "({expr} IS NOT NULL AND {expr} >= {p1} AND {expr} < {p2})"
                    ))
                } else {
                    Ok(format!("({expr} >= {p1} AND {expr} < {p2})"))
                }
            }
        },
        MusicSmartOp::IsNot => match parse_timestamp_value(value)? {
            ParsedTimestamp::Exact(ts) => {
                let p = push_param(params, SqlValue::Text(ts));
                if nullable {
                    Ok(format!("({expr} IS NULL OR {expr} <> {p})"))
                } else {
                    Ok(format!("{expr} <> {p}"))
                }
            }
            ParsedTimestamp::DayRange { start, next_day } => {
                let p1 = push_param(params, SqlValue::Text(start));
                let p2 = push_param(params, SqlValue::Text(next_day));
                if nullable {
                    Ok(format!("({expr} IS NULL OR {expr} < {p1} OR {expr} >= {p2})"))
                } else {
                    Ok(format!("({expr} < {p1} OR {expr} >= {p2})"))
                }
            }
        },
        _ => Err(ApiError::BadRequest(format!(
            "Date smart rule '{field_name}' only supports in_last_days, not_in_last_days, gt, lt, is, or is_not"
        ))),
    }
}

fn compile_single_rule(
    rule: &MusicSmartRule,
    now: DateTime<Utc>,
    params: &mut Vec<SqlValue>,
) -> ApiResult<String> {
    if rule.value.contains('\0') {
        return Err(ApiError::BadRequest(
            "Smart rule value contains invalid control characters".into(),
        ));
    }
    if rule.value.chars().count() > MUSIC_SMART_MAX_VALUE_CHARS {
        return Err(ApiError::BadRequest(format!(
            "Smart rule value exceeds {MUSIC_SMART_MAX_VALUE_CHARS} characters"
        )));
    }

    match rule.field {
        MusicSmartField::Title => compile_text_rule(
            "COALESCE(NULLIF(trim(u.title_override), ''), t.title)",
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::Artist => compile_text_rule(
            "COALESCE(NULLIF(trim(u.artist_override), ''), (SELECT group_concat(name, ', ' ORDER BY position ASC) FROM music_track_artists mta WHERE mta.track_id = t.id), '')",
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::Album => compile_text_rule(
            "COALESCE(NULLIF(trim(u.album_override), ''), a.title, '')",
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::Genre => compile_text_rule(
            "COALESCE(NULLIF(trim(u.genre_override), ''), t.genre, '')",
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::Year => compile_int_rule(
            "COALESCE(u.year_override, t.year)",
            true,
            "year",
            9_999,
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::AddedAt => compile_timestamp_rule(
            "lt.added_at",
            false,
            "added_at",
            rule.op,
            &rule.value,
            now,
            params,
        ),
        MusicSmartField::LastPlayedAt => compile_timestamp_rule(
            "u.last_played_at",
            true,
            "last_played_at",
            rule.op,
            &rule.value,
            now,
            params,
        ),
        MusicSmartField::PlayCount => compile_int_rule(
            "COALESCE(u.play_count, 0)",
            false,
            "play_count",
            1_000_000_000,
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::SkipCount => compile_int_rule(
            "COALESCE(u.skip_count, 0)",
            false,
            "skip_count",
            1_000_000_000,
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::Favorite => compile_bool_rule(
            "COALESCE(u.favorite, 0)",
            "favorite",
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::Rating => compile_int_rule(
            "COALESCE(u.rating, 0)",
            false,
            "rating",
            5,
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::Explicit => {
            compile_bool_rule("t.explicit", "explicit", rule.op, &rule.value, params)
        }
        MusicSmartField::DurationMs => compile_int_rule(
            "COALESCE(t.duration_ms, 0)",
            false,
            "duration_ms",
            86_400_000,
            rule.op,
            &rule.value,
            params,
        ),
        MusicSmartField::InPlaylist => {
            let pid = rule.value.trim();
            if pid != "favorites" && !is_valid_music_entity_id(pid) {
                return Err(ApiError::BadRequest(
                    "Invalid playlist id in smart rule".into(),
                ));
            }
            match rule.op {
                MusicSmartOp::Is => {
                    if pid == "favorites" {
                        Ok("COALESCE(u.favorite, 0) = 1".to_string())
                    } else {
                        let p = push_param(params, SqlValue::Text(pid.to_string()));
                        // Enforce visibility: user must own or be a member of the referenced playlist.
                        Ok(format!(
                            "EXISTS(SELECT 1 FROM music_playlist_items mpi \
                             JOIN music_playlists mp ON mp.id = mpi.playlist_id \
                             WHERE mpi.playlist_id = {p} AND mpi.track_id = t.id \
                             AND (mp.user_id = ?1 OR EXISTS(SELECT 1 FROM music_playlist_members mpm \
                                  WHERE mpm.playlist_id = mp.id AND mpm.user_id = ?1)))"
                        ))
                    }
                }
                MusicSmartOp::IsNot => {
                    if pid == "favorites" {
                        Ok("COALESCE(u.favorite, 0) = 0".to_string())
                    } else {
                        let p = push_param(params, SqlValue::Text(pid.to_string()));
                        Ok(format!(
                            "NOT EXISTS(SELECT 1 FROM music_playlist_items mpi \
                             JOIN music_playlists mp ON mp.id = mpi.playlist_id \
                             WHERE mpi.playlist_id = {p} AND mpi.track_id = t.id \
                             AND (mp.user_id = ?1 OR EXISTS(SELECT 1 FROM music_playlist_members mpm \
                                  WHERE mpm.playlist_id = mp.id AND mpm.user_id = ?1)))"
                        ))
                    }
                }
                _ => Err(ApiError::BadRequest(
                    "in_playlist smart rule only supports is or is_not".into(),
                )),
            }
        }
    }
}

/// Compiles `rules` into a parameterized SQL `WHERE` clause (with `?1` always bound to `user_id`).
pub fn compile_smart_where(
    user_id: &str,
    rules: &MusicSmartRules,
    now: DateTime<Utc>,
) -> ApiResult<CompiledSmartWhere> {
    if rules.rules.len() > MUSIC_SMART_MAX_RULES {
        return Err(ApiError::BadRequest(format!(
            "Too many smart playlist rules (max {MUSIC_SMART_MAX_RULES})"
        )));
    }
    if let Some(lim) = rules.limit {
        if lim == 0 || lim > MUSIC_SMART_MAX_LIMIT {
            return Err(ApiError::BadRequest(format!(
                "Smart playlist limit must be between 1 and {MUSIC_SMART_MAX_LIMIT}"
            )));
        }
    }

    let mut params = vec![SqlValue::Text(user_id.to_string())];
    if rules.rules.is_empty() {
        return Ok(CompiledSmartWhere {
            where_sql: "lt.user_id = ?1".to_string(),
            params,
        });
    }

    let mut clauses = Vec::with_capacity(rules.rules.len());
    for rule in &rules.rules {
        clauses.push(compile_single_rule(rule, now, &mut params)?);
    }
    let joiner = if rules.match_all { " AND " } else { " OR " };
    let combined = clauses.join(joiner);
    Ok(CompiledSmartWhere {
        where_sql: format!("lt.user_id = ?1 AND ({combined})"),
        params,
    })
}

const SMART_FROM_SQL: &str = "FROM music_library_tracks lt \
     JOIN music_tracks t ON t.id = lt.track_id \
     LEFT JOIN music_albums a ON a.id = t.album_id \
     LEFT JOIN music_track_user u ON u.user_id = lt.user_id AND u.track_id = t.id";

fn sql_order_for_smart(sort: MusicSort, dir: SortDir) -> &'static str {
    match (sort, dir) {
        (MusicSort::Title, SortDir::Asc) => {
            "CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC, t.sort_title ASC, t.id ASC"
        }
        (MusicSort::Title, SortDir::Desc) => {
            "CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END DESC, t.sort_title DESC, t.id DESC"
        }
        (MusicSort::Artist, SortDir::Asc) => {
            "CASE WHEN substr(t.sort_artist, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC, t.sort_artist ASC, \
             CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC, t.sort_title ASC, t.id ASC"
        }
        (MusicSort::Artist, SortDir::Desc) => {
            "CASE WHEN substr(t.sort_artist, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END DESC, t.sort_artist DESC, \
             CASE WHEN substr(t.sort_title, 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END DESC, t.sort_title DESC, t.id DESC"
        }
        (MusicSort::Album, SortDir::Asc) => {
            "CASE WHEN substr(COALESCE(a.sort_title, ''), 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END ASC, \
             COALESCE(a.sort_title, '') ASC, COALESCE(u.disc_no_override, t.disc_no, 1) ASC, \
             COALESCE(u.track_no_override, t.track_no, 999999) ASC, t.sort_title ASC, t.id ASC"
        }
        (MusicSort::Album, SortDir::Desc) => {
            "CASE WHEN substr(COALESCE(a.sort_title, ''), 1, 1) BETWEEN 'a' AND 'z' THEN 0 ELSE 1 END DESC, \
             COALESCE(a.sort_title, '') DESC, COALESCE(u.disc_no_override, t.disc_no, 1) ASC, \
             COALESCE(u.track_no_override, t.track_no, 999999) ASC, t.sort_title ASC, t.id ASC"
        }
        (MusicSort::Year, SortDir::Asc) => {
            "CASE WHEN COALESCE(u.year_override, t.year) IS NULL THEN 1 ELSE 0 END ASC, \
             COALESCE(u.year_override, t.year) ASC, t.sort_title ASC, t.id ASC"
        }
        (MusicSort::Year, SortDir::Desc) => {
            "CASE WHEN COALESCE(u.year_override, t.year) IS NULL THEN 1 ELSE 0 END ASC, \
             COALESCE(u.year_override, t.year) DESC, t.sort_title ASC, t.id ASC"
        }
        (MusicSort::RecentlyAdded, SortDir::Asc) => "lt.added_at ASC, t.id ASC",
        (MusicSort::RecentlyAdded, SortDir::Desc) => "lt.added_at DESC, t.id DESC",
        (MusicSort::RecentlyPlayed, SortDir::Asc) => {
            "CASE WHEN u.last_played_at IS NULL THEN 1 ELSE 0 END ASC, u.last_played_at ASC, t.id ASC"
        }
        (MusicSort::RecentlyPlayed, SortDir::Desc) => {
            "CASE WHEN u.last_played_at IS NULL THEN 1 ELSE 0 END ASC, u.last_played_at DESC, t.id DESC"
        }
        (MusicSort::Plays, SortDir::Asc) => "COALESCE(u.play_count, 0) ASC, t.id ASC",
        (MusicSort::Plays, SortDir::Desc) => "COALESCE(u.play_count, 0) DESC, t.id DESC",
        (MusicSort::Rating, SortDir::Asc) => {
            "CASE WHEN u.rating IS NULL THEN 1 ELSE 0 END ASC, COALESCE(u.rating, 0) ASC, t.id ASC"
        }
        (MusicSort::Rating, SortDir::Desc) => {
            "CASE WHEN u.rating IS NULL THEN 1 ELSE 0 END ASC, COALESCE(u.rating, 0) DESC, t.id DESC"
        }
        (MusicSort::Duration, SortDir::Asc) => {
            "CASE WHEN t.duration_ms IS NULL THEN 1 ELSE 0 END ASC, COALESCE(t.duration_ms, 0) ASC, t.id ASC"
        }
        (MusicSort::Duration, SortDir::Desc) => {
            "CASE WHEN t.duration_ms IS NULL THEN 1 ELSE 0 END ASC, COALESCE(t.duration_ms, 0) DESC, t.id DESC"
        }
    }
}

struct OverrideSortRow {
    track_id: String,
    sort_title: String,
    sort_artist: String,
    sort_album: String,
    disc_no: i64,
    track_no: i64,
}

fn user_has_text_overrides(conn: &Connection, user_id: &str) -> ApiResult<bool> {
    let has: i64 = conn.query_row(
        "SELECT EXISTS(
             SELECT 1 FROM music_track_user
             WHERE user_id = ?1
               AND (NULLIF(trim(title_override), '') IS NOT NULL
                 OR NULLIF(trim(artist_override), '') IS NOT NULL
                 OR NULLIF(trim(album_override), '') IS NOT NULL)
         )",
        params![user_id],
        |r| r.get(0),
    )?;
    Ok(has != 0)
}

/// Evaluates `rules` for `user_id` against SQLite using compiled bound-parameter SQL, returning
/// `(matched_track_ids, total_matches_before_limit)`.
pub fn evaluate_smart_track_ids(
    conn: &Connection,
    user_id: &str,
    rules: &MusicSmartRules,
    now: DateTime<Utc>,
) -> ApiResult<(Vec<String>, u64)> {
    let compiled = compile_smart_where(user_id, rules, now)?;
    let limit = rules
        .limit
        .unwrap_or(MUSIC_SMART_MAX_LIMIT)
        .min(MUSIC_SMART_MAX_LIMIT) as usize;

    let count_sql = format!(
        "SELECT COUNT(*) {SMART_FROM_SQL} WHERE {}",
        compiled.where_sql
    );
    let total: i64 = conn.query_row(&count_sql, params_from_iter(compiled.params.iter()), |r| {
        r.get(0)
    })?;
    let total_u64 = total.max(0) as u64;
    if total_u64 == 0 {
        return Ok((Vec::new(), 0));
    }

    let text_sort = matches!(
        rules.sort,
        MusicSort::Title | MusicSort::Artist | MusicSort::Album
    );
    if text_sort && user_has_text_overrides(conn, user_id)? {
        let select_sql = format!(
            "SELECT t.id, t.sort_title, t.sort_artist, COALESCE(a.sort_title, ''),
                    u.title_override, u.artist_override, u.album_override,
                    COALESCE(u.disc_no_override, t.disc_no, 1),
                    COALESCE(u.track_no_override, t.track_no, 999999)
             {SMART_FROM_SQL}
             WHERE {}",
            compiled.where_sql
        );
        let mut stmt = conn.prepare(&select_sql)?;
        let mut rows: Vec<OverrideSortRow> = stmt
            .query_map(params_from_iter(compiled.params.iter()), |r| {
                let id: String = r.get(0)?;
                let base_title: String = r.get(1)?;
                let base_artist: String = r.get(2)?;
                let base_album: String = r.get(3)?;
                let title_ov: Option<String> = r.get(4)?;
                let artist_ov: Option<String> = r.get(5)?;
                let album_ov: Option<String> = r.get(6)?;
                let disc_no: i64 = r.get(7)?;
                let track_no: i64 = r.get(8)?;
                Ok(OverrideSortRow {
                    track_id: id,
                    sort_title: title_ov
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(music_sort_key)
                        .unwrap_or(base_title),
                    sort_artist: artist_ov
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(music_sort_key)
                        .unwrap_or(base_artist),
                    sort_album: album_ov
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(music_sort_key)
                        .unwrap_or(base_album),
                    disc_no,
                    track_no,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;

        let desc = rules.dir == SortDir::Desc;
        rows.sort_by(|a, b| match rules.sort {
            MusicSort::Title => {
                let ord = cmp_music_sort_keys(&a.sort_title, &b.sort_title)
                    .then_with(|| a.track_id.cmp(&b.track_id));
                if desc {
                    ord.reverse()
                } else {
                    ord
                }
            }
            MusicSort::Artist => {
                let ord = cmp_music_sort_keys(&a.sort_artist, &b.sort_artist)
                    .then_with(|| cmp_music_sort_keys(&a.sort_title, &b.sort_title))
                    .then_with(|| a.track_id.cmp(&b.track_id));
                if desc {
                    ord.reverse()
                } else {
                    ord
                }
            }
            MusicSort::Album => {
                let alb = cmp_music_sort_keys(&a.sort_album, &b.sort_album);
                let alb = if desc { alb.reverse() } else { alb };
                alb.then_with(|| a.disc_no.cmp(&b.disc_no))
                    .then_with(|| a.track_no.cmp(&b.track_no))
                    .then_with(|| cmp_music_sort_keys(&a.sort_title, &b.sort_title))
                    .then_with(|| a.track_id.cmp(&b.track_id))
            }
            _ => Ordering::Equal,
        });
        rows.truncate(limit);
        let ids = rows.into_iter().map(|r| r.track_id).collect();
        return Ok((ids, total_u64));
    }

    let order_sql = sql_order_for_smart(rules.sort, rules.dir);
    let mut query_params = compiled.params;
    let limit_param = push_param(&mut query_params, SqlValue::Integer(limit as i64));
    let select_sql = format!(
        "SELECT t.id {SMART_FROM_SQL} WHERE {} ORDER BY {order_sql} LIMIT {limit_param}",
        compiled.where_sql
    );
    let mut stmt = conn.prepare(&select_sql)?;
    let ids = stmt
        .query_map(params_from_iter(query_params.iter()), |r| {
            r.get::<_, String>(0)
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok((ids, total_u64))
}

/// Evaluates `rules` for `user_id` and hydrates the matching [`MusicTrack`] rows in order.
pub fn evaluate_smart_playlist(
    conn: &Connection,
    crypto: &Crypto,
    user_id: &str,
    rules: &MusicSmartRules,
    now: DateTime<Utc>,
) -> ApiResult<(Vec<MusicTrack>, u64)> {
    let (ids, total) = evaluate_smart_track_ids(conn, user_id, rules, now)?;
    if ids.is_empty() {
        return Ok((Vec::new(), total));
    }
    let tracks = hydrate_tracks_by_ids(conn, crypto, user_id, &ids)?;
    Ok((tracks, total))
}
