//! Recording identity matching, atomic track merging, and idempotent duplicate repair.
//!
//! Multiple YouTube video IDs (`atv`, `omv`, `ugc`, single/album/compilation uploads) for the
//! exact same recording converge onto one canonical `music_tracks.id` (`trk_...`). Distinct
//! recordings — live, remix, acoustic, clean vs. explicit, covers, different durations, or
//! anything unclear — stay separate.

use crate::db::Db;
use crate::error::{ApiError, ApiResult};
use crate::music::store::{bump_library_revision, TrackMintInput};
use chrono::{SecondsFormat, Utc};
use mchub_models::{music_sort_key, MusicArtistRef, MusicTrack};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::{BTreeSet, HashMap, HashSet};

/// Maximum duration difference (5 seconds) tolerated between two uploads of the same studio
/// recording (covers encoding rounding and single vs. album fade-out silence while rejecting
/// radio edits, extended mixes, and skits).
pub const RECORDING_DURATION_TOLERANCE_MS: u64 = 5_000;

/// Summary returned by [`repair_duplicate_tracks`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DuplicateRepairReport {
    pub groups_merged: usize,
    pub tracks_removed: usize,
}

/// Canonical recording fingerprint used to decide whether two songs are the same recording.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RecordingIdentity {
    /// Normalized title with pure media-packaging noise and featured-artist clauses removed,
    /// while preserving all recording-variant qualifiers (live, remix, acoustic, clean, etc.)
    /// and leading articles (`the`, `a`, `an`).
    pub norm_title: String,
    /// Apple-Music-style sort key of the cleaned title, used for indexed `sort_title` prefix
    /// lookups against `idx_music_tracks_sort`.
    pub sort_title_prefix: String,
    /// Sorted set of normalized credited artists (including any extracted `feat.` / `with`
    /// artists). Keeping the full set prevents solo versions from colliding with guest duets.
    pub artists: BTreeSet<String>,
    /// Normalized primary artist name (first artist in `artists`).
    pub primary_artist: String,
    /// Canonical primary artist ID when known (e.g., YouTube channel browse ID).
    pub primary_artist_id: Option<String>,
    pub explicit: bool,
    pub duration_ms: u64,
    /// True for generic structural titles (`intro`, `outro`, `interlude`, `skit`, `untitled`)
    /// that must not be merged across different albums.
    pub is_generic_title: bool,
}

/// Folds case and Latin diacritics using `mchub_models::music_sort_key` without stripping
/// leading English articles (`the`, `a`, `an`).
fn fold_keep_articles(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let sentinel = format!("_ {trimmed}");
    let folded = music_sort_key(&sentinel);
    folded
        .strip_prefix("_ ")
        .unwrap_or(folded.as_str())
        .trim()
        .to_string()
}

fn normalize_text_tokens(raw: &str) -> String {
    let folded = fold_keep_articles(raw);
    let mut out = String::with_capacity(folded.len());
    let mut prev_space = true;
    for ch in folded.chars() {
        // Drop apostrophes inside words so "Don't", "Don’t", and "Dont" normalize identically.
        if matches!(ch, '\'' | '\u{2019}' | '\u{2018}' | '`' | '\u{02BC}') {
            continue;
        }
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

/// Normalizes a single artist name, stripping YouTube's auto-generated `" - Topic"` suffix.
pub fn normalize_artist_name(raw: &str) -> String {
    let mut s = raw.trim();
    for suffix in [" - topic", " – topic", " — topic"] {
        if s.len() > suffix.len()
            && s.is_char_boundary(s.len() - suffix.len())
            && s[s.len() - suffix.len()..].eq_ignore_ascii_case(suffix)
        {
            s = s[..s.len() - suffix.len()].trim_end();
            break;
        }
    }
    normalize_text_tokens(s)
}

fn is_generic_artist_name(norm: &str) -> bool {
    norm.is_empty()
        || matches!(
            norm,
            "unknown" | "unknown artist" | "various" | "various artists"
        )
}

fn is_generic_song_title(norm: &str) -> bool {
    matches!(
        norm,
        "intro" | "outro" | "interlude" | "skit" | "untitled" | "untitled track" | "prologue"
    )
}

/// Strict allowlist check: returns true ONLY when a parenthetical/bracketed/dash suffix is pure
/// video/audio packaging noise (e.g. `(Official Music Video)`, `[Official Audio]`, `(Lyrics)`).
/// Any recording-variant token (`live`, `remix`, `acoustic`, `clean`, `explicit`, `remaster`,
/// `radio edit`, `demo`, `cover`, etc.) fails this check and is preserved in the title.
fn is_pure_media_noise(raw: &str) -> bool {
    let norm = normalize_text_tokens(raw);
    if norm.is_empty() {
        return false;
    }
    let words: Vec<&str> = norm.split_whitespace().collect();
    if words.is_empty() {
        return false;
    }
    let mut has_media_anchor = false;
    for (idx, &w) in words.iter().enumerate() {
        let allowed = matches!(
            w,
            "official"
                | "music"
                | "video"
                | "audio"
                | "lyric"
                | "lyrics"
                | "visualizer"
                | "visualiser"
                | "hd"
                | "4k"
                | "hq"
                | "uhd"
                | "mv"
                | "full"
                | "song"
                | "track"
                | "clip"
        ) || (w == "m" && words.get(idx + 1) == Some(&"v"))
            || (w == "v" && idx > 0 && words.get(idx - 1) == Some(&"m"));
        if !allowed {
            return false;
        }
        if matches!(
            w,
            "video"
                | "audio"
                | "lyric"
                | "lyrics"
                | "visualizer"
                | "visualiser"
                | "mv"
                | "hd"
                | "4k"
                | "hq"
                | "uhd"
        ) || (w == "m" && words.get(idx + 1) == Some(&"v"))
        {
            has_media_anchor = true;
        }
    }
    has_media_anchor
}

/// Returns true when `raw` mentions a recording-version qualifier that must stay in the title.
fn contains_variant_keyword(raw: &str) -> bool {
    let norm = normalize_text_tokens(raw);
    norm.split_whitespace().any(|w| {
        matches!(
            w,
            "live"
                | "remix"
                | "rmx"
                | "acoustic"
                | "unplugged"
                | "clean"
                | "explicit"
                | "edit"
                | "edited"
                | "radio"
                | "extended"
                | "club"
                | "instrumental"
                | "karaoke"
                | "acapella"
                | "capella"
                | "cappella"
                | "demo"
                | "cover"
                | "tribute"
                | "remaster"
                | "remastered"
                | "version"
                | "ver"
                | "mix"
                | "dub"
                | "session"
                | "sessions"
                | "concert"
                | "stripped"
                | "slowed"
                | "sped"
                | "reverb"
                | "nightcore"
                | "orchestral"
                | "symphonic"
                | "piano"
                | "guitar"
                | "alternate"
                | "alternative"
                | "alt"
                | "vault"
                | "bonus"
                | "rework"
                | "mashup"
                | "bootleg"
                | "flip"
                | "vip"
                | "rerecorded"
                | "commentary"
                | "medley"
                | "pt"
                | "part"
        )
    })
}

fn split_featured_artists(raw: &str) -> Vec<String> {
    // Split featured-artist lists like "Daniel Caesar & Giveon" or "A, B and C".
    let mut parts: Vec<String> = vec![raw.to_string()];
    for sep in [
        ",", "&", " + ", " and ", " AND ", " And ", " x ", " X ", ";",
    ] {
        let mut next = Vec::new();
        for part in parts {
            for piece in part.split(sep) {
                let p = piece.trim();
                if !p.is_empty() {
                    next.push(p.to_string());
                }
            }
        }
        parts = next;
    }
    parts
        .into_iter()
        .map(|p| normalize_artist_name(&p))
        .filter(|n| !is_generic_artist_name(n))
        .collect()
}

fn extract_feat_clause(raw: &str, allow_with: bool) -> Option<Vec<String>> {
    let trimmed = raw.trim();
    if contains_variant_keyword(trimmed) {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    let prefixes: &[&str] = if allow_with {
        &["featuring ", "feat. ", "feat ", "ft. ", "ft ", "with "]
    } else {
        &["featuring ", "feat. ", "feat ", "ft. ", "ft "]
    };
    for prefix in prefixes {
        if lower.starts_with(prefix) {
            let rest = trimmed[prefix.len()..].trim();
            if !rest.is_empty() {
                let artists = split_featured_artists(rest);
                if !artists.is_empty() {
                    return Some(artists);
                }
            }
        }
    }
    None
}

/// Strips pure media-packaging noise and featured-artist clauses from `raw_title`, returning
/// `(cleaned_display_title, extracted_featured_artists)`.
fn clean_title_and_extract_featured(
    raw_title: &str,
    primary_artist_norm: &str,
) -> (String, Vec<String>) {
    let mut s = raw_title.trim().to_string();
    let mut featured: Vec<String> = Vec::new();

    // 1. Strip leading "<Primary Artist> - " prefix commonly added to YouTube OMV uploads.
    if !primary_artist_norm.is_empty() {
        for sep in [" - ", " – ", " — "] {
            if let Some(idx) = s.find(sep) {
                let prefix = &s[..idx];
                let rest = s[idx + sep.len()..].trim();
                if !rest.is_empty() && normalize_artist_name(prefix) == primary_artist_norm {
                    s = rest.to_string();
                }
                break;
            }
        }
    }

    // 2. Iteratively strip trailing dash/pipe pure media-noise suffixes (e.g. " - Official Video").
    loop {
        let mut changed = false;
        for sep in [" - ", " – ", " — ", " | "] {
            if let Some(idx) = s.rfind(sep) {
                let suffix = s[idx + sep.len()..].trim();
                let before = s[..idx].trim_end();
                if !before.is_empty() && is_pure_media_noise(suffix) {
                    s = before.to_string();
                    changed = true;
                    break;
                }
            }
        }
        if !changed {
            break;
        }
    }

    // 3. Inspect balanced `(...)` and `[...]` groups: drop pure media noise and move pure
    //    `feat.` / `with` clauses into `featured`. All other groups (live, remix, acoustic,
    //    clean, explicit, remaster, etc.) stay intact in the title.
    let mut kept = String::with_capacity(s.len());
    let chars: Vec<(usize, char)> = s.char_indices().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let (start_byte, ch) = chars[i];
        if ch == '(' || ch == '[' {
            let close = if ch == '(' { ')' } else { ']' };
            let mut depth = 1usize;
            let mut j = i + 1;
            let mut found_end = None;
            while j < chars.len() {
                let (end_byte, c2) = chars[j];
                if c2 == ch {
                    depth += 1;
                } else if c2 == close {
                    depth -= 1;
                    if depth == 0 {
                        found_end = Some((j, end_byte));
                        break;
                    }
                }
                j += 1;
            }
            if let Some((end_idx, end_byte)) = found_end {
                let inner = &s[start_byte + ch.len_utf8()..end_byte];
                if is_pure_media_noise(inner) {
                    i = end_idx + 1;
                    continue;
                }
                if let Some(extra) = extract_feat_clause(inner, true) {
                    featured.extend(extra);
                    i = end_idx + 1;
                    continue;
                }
            }
        }
        kept.push(ch);
        i += 1;
    }
    s = kept.trim().to_string();

    // 4. Handle unbracketed trailing " feat. X" / " ft. X" / " featuring X".
    let lower = s.to_ascii_lowercase();
    for marker in [" featuring ", " feat. ", " feat ", " ft. ", " ft "] {
        if let Some(idx) = lower.rfind(marker) {
            let before = s[..idx].trim_end();
            let after = s[idx + marker.len()..].trim();
            if !before.is_empty() && !after.is_empty() && !contains_variant_keyword(after) {
                let extra = split_featured_artists(after);
                if !extra.is_empty() {
                    featured.extend(extra);
                    s = before.to_string();
                    break;
                }
            }
        }
    }

    (s, featured)
}

/// Builds a [`RecordingIdentity`] when metadata is specific enough for safe deduplication.
/// Returns `None` whenever key identifying facts are missing or generic ("when unclear, keep apart").
pub fn build_recording_identity(
    title: &str,
    artists: &[MusicArtistRef],
    explicit: bool,
    duration_ms: Option<u64>,
) -> Option<RecordingIdentity> {
    let dur = duration_ms.filter(|&d| d > 0)?;

    let mut artist_set: BTreeSet<String> = BTreeSet::new();
    let mut primary_artist = String::new();
    let mut primary_artist_id: Option<String> = None;

    for (idx, artist) in artists.iter().enumerate() {
        let norm = normalize_artist_name(&artist.name);
        if is_generic_artist_name(&norm) {
            continue;
        }
        if idx == 0 || primary_artist.is_empty() {
            primary_artist = norm.clone();
            primary_artist_id = artist
                .id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty() && *id != "art_various")
                .map(str::to_string);
        }
        artist_set.insert(norm);
    }

    if artist_set.is_empty() || primary_artist.is_empty() {
        return None;
    }

    let (cleaned_title, featured) = clean_title_and_extract_featured(title, &primary_artist);
    for feat in featured {
        artist_set.insert(feat);
    }

    let norm_title = normalize_text_tokens(&cleaned_title);
    if norm_title.is_empty() || norm_title == "untitled" || norm_title == "untitled track" {
        return None;
    }

    let sort_title_prefix = music_sort_key(&cleaned_title);
    let is_generic_title = is_generic_song_title(&norm_title);

    Some(RecordingIdentity {
        norm_title,
        sort_title_prefix,
        artists: artist_set,
        primary_artist,
        primary_artist_id,
        explicit,
        duration_ms: dur,
        is_generic_title,
    })
}

/// Returns true iff `a` and `b` represent the same recording under strict safety rules.
pub fn same_recording(
    a: &RecordingIdentity,
    a_album_id: Option<&str>,
    b: &RecordingIdentity,
    b_album_id: Option<&str>,
) -> bool {
    if a.explicit != b.explicit {
        return false;
    }
    if a.norm_title != b.norm_title {
        return false;
    }
    if a.artists != b.artists {
        return false;
    }
    if a.duration_ms.abs_diff(b.duration_ms) > RECORDING_DURATION_TOLERANCE_MS {
        return false;
    }
    if let (Some(id_a), Some(id_b)) = (
        a.primary_artist_id.as_deref(),
        b.primary_artist_id.as_deref(),
    ) {
        if id_a != id_b {
            return false;
        }
    }
    if a.is_generic_title || b.is_generic_title {
        match (a_album_id, b_album_id) {
            (Some(al_a), Some(al_b)) if al_a == al_b => {}
            _ => return false,
        }
    }
    true
}

fn prefix_upper_bound(prefix: &str) -> String {
    format!("{prefix}\u{10FFFF}")
}

fn load_track_artists_map(
    conn: &Connection,
    track_ids: &[String],
) -> ApiResult<HashMap<String, Vec<MusicArtistRef>>> {
    let mut map: HashMap<String, Vec<MusicArtistRef>> = HashMap::new();
    for chunk in track_ids.chunks(400) {
        let ph = std::iter::repeat_n("?", chunk.len())
            .collect::<Vec<_>>()
            .join(", ");
        let sql = format!(
            "SELECT track_id, artist_id, name
             FROM music_track_artists
             WHERE track_id IN ({ph})
             ORDER BY track_id ASC, position ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(chunk.iter()), |r| {
            Ok((
                r.get::<_, String>(0)?,
                MusicArtistRef {
                    id: r.get(1)?,
                    name: r.get(2)?,
                },
            ))
        })?;
        for row in rows {
            let (tid, art) = row?;
            map.entry(tid).or_default().push(art);
        }
    }
    Ok(map)
}

#[derive(Clone, Debug)]
struct CandidateTrackRow {
    id: String,
    title: String,
    album_id: Option<String>,
    explicit: bool,
    duration_ms: Option<u64>,
}

fn load_candidates_for_identity(
    conn: &Connection,
    ident: &RecordingIdentity,
) -> ApiResult<Vec<CandidateTrackRow>> {
    let min_dur = ident
        .duration_ms
        .saturating_sub(RECORDING_DURATION_TOLERANCE_MS) as i64;
    let max_dur = ident
        .duration_ms
        .saturating_add(RECORDING_DURATION_TOLERANCE_MS) as i64;
    let explicit_i = i64::from(ident.explicit);

    let mut seen: HashSet<String> = HashSet::new();
    let mut out: Vec<CandidateTrackRow> = Vec::new();

    // 1. Indexed prefix scan on `music_tracks.sort_title`.
    let mut prefixes: Vec<String> = Vec::new();
    if !ident.sort_title_prefix.is_empty() {
        prefixes.push(ident.sort_title_prefix.clone());
    }
    // Also check artist-prefixed titles ("Artist - Song") when no artist_id lookup runs.
    if ident.primary_artist_id.is_none() {
        let artist_prefix = music_sort_key(&ident.primary_artist);
        if !artist_prefix.is_empty() && !prefixes.contains(&artist_prefix) {
            prefixes.push(artist_prefix);
        }
    }

    for prefix in &prefixes {
        let upper = prefix_upper_bound(prefix);
        let mut stmt = conn.prepare(
            "SELECT id, title, album_id, explicit, duration_ms
             FROM music_tracks
             WHERE sort_title >= ?1 AND sort_title < ?2
               AND explicit = ?3
               AND duration_ms IS NOT NULL
               AND duration_ms BETWEEN ?4 AND ?5",
        )?;
        let rows = stmt.query_map(params![prefix, upper, explicit_i, min_dur, max_dur], |r| {
            Ok(CandidateTrackRow {
                id: r.get(0)?,
                title: r.get(1)?,
                album_id: r.get(2)?,
                explicit: r.get::<_, i64>(3)? != 0,
                duration_ms: r
                    .get::<_, Option<i64>>(4)?
                    .and_then(|d| u64::try_from(d).ok()),
            })
        })?;
        for row in rows {
            let row = row?;
            if seen.insert(row.id.clone()) {
                out.push(row);
            }
        }
    }

    // 2. Indexed lookup by `music_track_artists.artist_id` (catches "Artist - Title" stored rows).
    if let Some(ref aid) = ident.primary_artist_id {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT t.id, t.title, t.album_id, t.explicit, t.duration_ms
             FROM music_track_artists mta
             JOIN music_tracks t ON t.id = mta.track_id
             WHERE mta.artist_id = ?1
               AND t.explicit = ?2
               AND t.duration_ms IS NOT NULL
               AND t.duration_ms BETWEEN ?3 AND ?4",
        )?;
        let rows = stmt.query_map(params![aid, explicit_i, min_dur, max_dur], |r| {
            Ok(CandidateTrackRow {
                id: r.get(0)?,
                title: r.get(1)?,
                album_id: r.get(2)?,
                explicit: r.get::<_, i64>(3)? != 0,
                duration_ms: r
                    .get::<_, Option<i64>>(4)?
                    .and_then(|d| u64::try_from(d).ok()),
            })
        })?;
        for row in rows {
            let row = row?;
            if seen.insert(row.id.clone()) {
                out.push(row);
            }
        }
    }

    Ok(out)
}

/// Finds all existing canonical `music_tracks.id`s matching `input`'s recording identity.
pub fn find_matching_track_ids_tx(
    tx: &Transaction<'_>,
    input: &TrackMintInput,
) -> ApiResult<Vec<String>> {
    let Some(ident) = build_recording_identity(
        &input.title,
        &input.artists,
        input.explicit,
        input.duration_ms,
    ) else {
        return Ok(Vec::new());
    };
    let input_album_id = input
        .album
        .as_ref()
        .and_then(|a| a.id.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let candidates = load_candidates_for_identity(tx, &ident)?;
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let cand_ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
    let artists_map = load_track_artists_map(tx, &cand_ids)?;

    let mut matches = Vec::new();
    for cand in &candidates {
        let Some(cand_artists) = artists_map.get(&cand.id) else {
            continue;
        };
        let Some(cand_ident) =
            build_recording_identity(&cand.title, cand_artists, cand.explicit, cand.duration_ms)
        else {
            continue;
        };
        if same_recording(
            &ident,
            input_album_id,
            &cand_ident,
            cand.album_id.as_deref(),
        ) {
            matches.push(cand.id.clone());
        }
    }
    Ok(matches)
}

/// Read-only resolution for [`crate::music::store::annotate`]: maps unresolved `yt:` tracks to an
/// existing canonical `trk_` row when their recording identity matches, without writing to SQLite.
pub fn resolve_tracks_by_recording_ro(
    conn: &Connection,
    tracks: &[MusicTrack],
    resolved_ids: &mut [Option<String>],
) -> ApiResult<Vec<String>> {
    let mut newly_found: Vec<String> = Vec::new();
    for (idx, trk) in tracks.iter().enumerate() {
        if resolved_ids[idx].is_some() {
            continue;
        }
        let Some(ident) =
            build_recording_identity(&trk.title, &trk.artists, trk.explicit, trk.duration_ms)
        else {
            continue;
        };
        let trk_album_id = trk
            .album
            .as_ref()
            .and_then(|a| a.id.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let candidates = load_candidates_for_identity(conn, &ident)?;
        if candidates.is_empty() {
            continue;
        }
        let cand_ids: Vec<String> = candidates.iter().map(|c| c.id.clone()).collect();
        let artists_map = load_track_artists_map(conn, &cand_ids)?;

        let mut matching_ids = Vec::new();
        for cand in &candidates {
            let Some(cand_artists) = artists_map.get(&cand.id) else {
                continue;
            };
            let Some(cand_ident) = build_recording_identity(
                &cand.title,
                cand_artists,
                cand.explicit,
                cand.duration_ms,
            ) else {
                continue;
            };
            if same_recording(&ident, trk_album_id, &cand_ident, cand.album_id.as_deref()) {
                matching_ids.push(cand.id.clone());
            }
        }
        if !matching_ids.is_empty() {
            let winner = choose_canonical_winner(conn, &matching_ids)?;
            if let Some(id) = winner {
                resolved_ids[idx] = Some(id.clone());
                newly_found.push(id);
            }
        }
    }
    Ok(newly_found)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WinnerScore {
    playable: bool,
    has_atv: bool,
    user_refs: i64,
    has_album: bool,
    has_art: bool,
    has_artist_id: bool,
    clean_title: bool,
    created_at: String,
    id: String,
}

impl WinnerScore {
    fn cmp_best_first(&self, other: &Self) -> std::cmp::Ordering {
        other
            .playable
            .cmp(&self.playable)
            .then_with(|| other.has_atv.cmp(&self.has_atv))
            .then_with(|| other.user_refs.cmp(&self.user_refs))
            .then_with(|| other.has_album.cmp(&self.has_album))
            .then_with(|| other.has_art.cmp(&self.has_art))
            .then_with(|| other.has_artist_id.cmp(&self.has_artist_id))
            .then_with(|| other.clean_title.cmp(&self.clean_title))
            .then_with(|| self.created_at.cmp(&other.created_at))
            .then_with(|| self.id.cmp(&other.id))
    }
}

/// Deterministically chooses the best surviving `music_tracks.id` among a duplicate set.
pub fn choose_canonical_winner(conn: &Connection, ids: &[String]) -> ApiResult<Option<String>> {
    let mut scores: Vec<WinnerScore> = Vec::with_capacity(ids.len());
    let mut seen: HashSet<&str> = HashSet::new();
    for id in ids {
        if !seen.insert(id.as_str()) {
            continue;
        }
        struct WinnerRow {
            title: String,
            album_id: Option<String>,
            art_url: Option<String>,
            unavailable_at: Option<String>,
            created_at: String,
        }
        let row: Option<WinnerRow> = conn
            .query_row(
                "SELECT title, album_id, art_url, unavailable_at, created_at
                 FROM music_tracks WHERE id = ?1",
                params![id],
                |r| {
                    Ok(WinnerRow {
                        title: r.get(0)?,
                        album_id: r.get(1)?,
                        art_url: r.get(2)?,
                        unavailable_at: r.get(3)?,
                        created_at: r.get(4)?,
                    })
                },
            )
            .optional()?;
        let Some(WinnerRow {
            title,
            album_id,
            art_url,
            unavailable_at,
            created_at,
        }) = row
        else {
            continue;
        };
        let has_atv: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM music_track_sources WHERE track_id = ?1 AND kind = 'atv')",
            params![id],
            |r| r.get(0),
        )?;
        let user_refs: i64 = conn.query_row(
            "SELECT
                (SELECT COUNT(*) FROM music_library_tracks WHERE track_id = ?1)
                + (SELECT COUNT(*) FROM music_track_user WHERE track_id = ?1)
                + (SELECT COUNT(*) FROM music_playlist_items WHERE track_id = ?1)
                + (SELECT COUNT(*) FROM music_plays WHERE track_id = ?1)",
            params![id],
            |r| r.get(0),
        )?;
        let has_artist_id: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM music_track_artists WHERE track_id = ?1 AND artist_id IS NOT NULL)",
            params![id],
            |r| r.get(0),
        )?;
        let clean_title = !title.contains('(') && !title.contains('[');
        scores.push(WinnerScore {
            playable: unavailable_at.is_none(),
            has_atv,
            user_refs,
            has_album: album_id.is_some(),
            has_art: art_url.is_some(),
            has_artist_id,
            clean_title,
            created_at,
            id: id.clone(),
        });
    }
    scores.sort_by(WinnerScore::cmp_best_first);
    Ok(scores.into_iter().next().map(|s| s.id))
}

/// Atomically merges `loser_id` into `winner_id` inside the caller's `IMMEDIATE` transaction,
/// preserving all shared sources/albums/artists and all per-user data across every user
/// (library, favorites, ratings, play counts, skips, play history, playlist item positions,
/// pins, stations, saved queues, and overrides) before deleting `loser_id`.
pub fn merge_track_into_tx(
    tx: &Transaction<'_>,
    loser_id: &str,
    winner_id: &str,
    now: &str,
) -> ApiResult<HashSet<String>> {
    if loser_id == winner_id {
        return Ok(HashSet::new());
    }

    // Verify both rows still exist inside the transaction (idempotent if already merged).
    struct LoserTrackMeta {
        album_id: Option<String>,
        disc_no: Option<i64>,
        track_no: Option<i64>,
        duration_ms: Option<i64>,
        year: Option<i64>,
        genre: Option<String>,
        composer: Option<String>,
        art_url: Option<String>,
        unavailable_at: Option<String>,
        created_at: String,
    }
    let loser_meta: Option<LoserTrackMeta> = tx
        .query_row(
            "SELECT album_id, disc_no, track_no, duration_ms, year, genre, composer, art_url, unavailable_at, created_at
             FROM music_tracks WHERE id = ?1",
            params![loser_id],
            |r| {
                Ok(LoserTrackMeta {
                    album_id: r.get(0)?,
                    disc_no: r.get(1)?,
                    track_no: r.get(2)?,
                    duration_ms: r.get(3)?,
                    year: r.get(4)?,
                    genre: r.get(5)?,
                    composer: r.get(6)?,
                    art_url: r.get(7)?,
                    unavailable_at: r.get(8)?,
                    created_at: r.get(9)?,
                })
            },
        )
        .optional()?;
    let Some(LoserTrackMeta {
        album_id: l_album_id,
        disc_no: l_disc_no,
        track_no: l_track_no,
        duration_ms: l_duration_ms,
        year: l_year,
        genre: l_genre,
        composer: l_composer,
        art_url: l_art_url,
        unavailable_at: l_unavailable_at,
        created_at: l_created_at,
    }) = loser_meta
    else {
        return Ok(HashSet::new());
    };

    let winner_meta: Option<(Option<String>, Option<i64>, Option<i64>)> = tx
        .query_row(
            "SELECT album_id, disc_no, track_no FROM music_tracks WHERE id = ?1",
            params![winner_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((w_album_id, w_disc_no, w_track_no)) = winner_meta else {
        return Ok(HashSet::new());
    };

    // 1. Collect every user whose library/state/playlists/queue reference `loser_id`.
    let mut affected_users: HashSet<String> = HashSet::new();
    for sql in [
        "SELECT DISTINCT user_id FROM music_library_tracks WHERE track_id = ?1",
        "SELECT DISTINCT user_id FROM music_track_user WHERE track_id = ?1",
        "SELECT DISTINCT user_id FROM music_plays WHERE track_id = ?1",
        "SELECT DISTINCT user_id FROM music_skips WHERE track_id = ?1",
        "SELECT DISTINCT user_id FROM music_pins WHERE kind = 'track' AND target_id = ?1",
        "SELECT DISTINCT user_id FROM music_stations WHERE seed_kind = 'track' AND seed_id = ?1",
        "SELECT DISTINCT mp.user_id FROM music_playlist_items mpi
         JOIN music_playlists mp ON mp.id = mpi.playlist_id
         WHERE mpi.track_id = ?1",
        "SELECT DISTINCT mpm.user_id FROM music_playlist_items mpi
         JOIN music_playlist_members mpm ON mpm.playlist_id = mpi.playlist_id
         WHERE mpi.track_id = ?1",
        "SELECT DISTINCT user_id FROM music_queue_state
         WHERE instr(queue_json, '\"' || ?1 || '\"') > 0",
    ] {
        let mut stmt = tx.prepare(sql)?;
        let rows = stmt.query_map(params![loser_id], |r| r.get::<_, String>(0))?;
        for row in rows {
            affected_users.insert(row?);
        }
    }

    // 2. Preserve all album memberships in `music_album_tracks` for both winner and loser.
    if let Some(ref aid) = w_album_id {
        tx.execute(
            "INSERT INTO music_album_tracks (album_id, track_id, disc_no, track_no)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(album_id, track_id) DO UPDATE SET
                 disc_no = COALESCE(music_album_tracks.disc_no, excluded.disc_no),
                 track_no = COALESCE(music_album_tracks.track_no, excluded.track_no)",
            params![aid, winner_id, w_disc_no, w_track_no],
        )?;
    }
    if let Some(ref aid) = l_album_id {
        tx.execute(
            "INSERT INTO music_album_tracks (album_id, track_id, disc_no, track_no)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(album_id, track_id) DO UPDATE SET
                 disc_no = COALESCE(music_album_tracks.disc_no, excluded.disc_no),
                 track_no = COALESCE(music_album_tracks.track_no, excluded.track_no)",
            params![aid, winner_id, l_disc_no, l_track_no],
        )?;
    }
    tx.execute(
        "INSERT INTO music_album_tracks (album_id, track_id, disc_no, track_no)
         SELECT album_id, ?1, disc_no, track_no FROM music_album_tracks WHERE track_id = ?2
         ON CONFLICT(album_id, track_id) DO UPDATE SET
             disc_no = COALESCE(music_album_tracks.disc_no, excluded.disc_no),
             track_no = COALESCE(music_album_tracks.track_no, excluded.track_no)",
        params![winner_id, loser_id],
    )?;

    // 3. Backfill missing shared metadata onto `winner_id`.
    tx.execute(
        "UPDATE music_tracks SET
             album_id = COALESCE(album_id, ?2),
             disc_no = COALESCE(disc_no, ?3),
             track_no = COALESCE(track_no, ?4),
             duration_ms = COALESCE(duration_ms, ?5),
             year = COALESCE(year, ?6),
             genre = COALESCE(genre, ?7),
             composer = COALESCE(composer, ?8),
             art_url = COALESCE(art_url, ?9),
             unavailable_at = CASE
                 WHEN unavailable_at IS NULL OR ?10 IS NULL THEN NULL
                 WHEN unavailable_at <= ?10 THEN unavailable_at
                 ELSE ?10
             END,
             created_at = CASE WHEN created_at <= ?11 THEN created_at ELSE ?11 END,
             updated_at = ?12
         WHERE id = ?1",
        params![
            winner_id,
            l_album_id,
            l_disc_no,
            l_track_no,
            l_duration_ms,
            l_year,
            l_genre,
            l_composer,
            l_art_url,
            l_unavailable_at,
            l_created_at,
            now,
        ],
    )?;

    // 4. Backfill missing track artists or missing `artist_id`s from `loser_id` onto `winner_id`.
    let winner_artist_count: i64 = tx.query_row(
        "SELECT COUNT(*) FROM music_track_artists WHERE track_id = ?1",
        params![winner_id],
        |r| r.get(0),
    )?;
    if winner_artist_count == 0 {
        tx.execute(
            "INSERT OR IGNORE INTO music_track_artists (track_id, position, artist_id, name, role)
             SELECT ?1, position, artist_id, name, role FROM music_track_artists WHERE track_id = ?2",
            params![winner_id, loser_id],
        )?;
    } else {
        let loser_artist_ids: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT artist_id, name FROM music_track_artists
                 WHERE track_id = ?1 AND artist_id IS NOT NULL",
            )?;
            let rows = stmt
                .query_map(params![loser_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        if !loser_artist_ids.is_empty() {
            let winner_missing: Vec<(i64, String)> = {
                let mut stmt = tx.prepare(
                    "SELECT position, name FROM music_track_artists
                     WHERE track_id = ?1 AND artist_id IS NULL",
                )?;
                let rows = stmt
                    .query_map(params![winner_id], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                rows
            };
            for (pos, w_name) in winner_missing {
                let w_norm = normalize_artist_name(&w_name);
                if let Some((aid, _)) = loser_artist_ids
                    .iter()
                    .find(|(_, l_name)| normalize_artist_name(l_name) == w_norm)
                {
                    tx.execute(
                        "UPDATE music_track_artists SET artist_id = ?3
                         WHERE track_id = ?1 AND position = ?2",
                        params![winner_id, pos, aid],
                    )?;
                }
            }
        }
    }

    // 5. Move all YouTube video sources from `loser_id` to `winner_id` and keep `atv` primary.
    tx.execute(
        "UPDATE music_track_sources SET track_id = ?1 WHERE track_id = ?2",
        params![winner_id, loser_id],
    )?;
    let primary_atv: Option<String> = tx
        .query_row(
            "SELECT video_id FROM music_track_sources
             WHERE track_id = ?1 AND kind = 'atv'
             ORDER BY is_primary DESC, checked_at DESC LIMIT 1",
            params![winner_id],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(ref atv_vid) = primary_atv {
        tx.execute(
            "UPDATE music_track_sources SET is_primary = (video_id = ?2) WHERE track_id = ?1",
            params![winner_id, atv_vid],
        )?;
    }

    // 6. Merge library membership across all users (keep earliest added_at).
    tx.execute(
        "INSERT INTO music_library_tracks (user_id, track_id, added_at)
         SELECT user_id, ?1, added_at FROM music_library_tracks WHERE track_id = ?2
         ON CONFLICT(user_id, track_id) DO UPDATE SET
             added_at = MIN(music_library_tracks.added_at, excluded.added_at)",
        params![winner_id, loser_id],
    )?;
    tx.execute(
        "DELETE FROM music_library_tracks WHERE track_id = ?1",
        params![loser_id],
    )?;

    // 7. Merge per-user track state across all users (favorites, ratings, play/skip counts, overrides).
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
         WHERE track_id = ?2
         ON CONFLICT(user_id, track_id) DO UPDATE SET
             favorite = MAX(music_track_user.favorite, excluded.favorite),
             favorited_at = CASE
                 WHEN music_track_user.favorited_at IS NULL THEN excluded.favorited_at
                 WHEN excluded.favorited_at IS NULL THEN music_track_user.favorited_at
                 WHEN music_track_user.favorited_at <= excluded.favorited_at THEN music_track_user.favorited_at
                 ELSE excluded.favorited_at
             END,
             rating = CASE
                 WHEN music_track_user.rating IS NULL THEN excluded.rating
                 WHEN excluded.rating IS NULL THEN music_track_user.rating
                 ELSE MAX(music_track_user.rating, excluded.rating)
             END,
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
        params![winner_id, loser_id],
    )?;
    tx.execute(
        "DELETE FROM music_track_user WHERE track_id = ?1",
        params![loser_id],
    )?;

    // 8. Re-point play and skip history rows.
    tx.execute(
        "UPDATE music_plays SET track_id = ?1 WHERE track_id = ?2",
        params![winner_id, loser_id],
    )?;
    tx.execute(
        "UPDATE music_skips SET track_id = ?1 WHERE track_id = ?2",
        params![winner_id, loser_id],
    )?;

    // 9. Re-point playlist items in place (preserving item ids, exact sort_key positions, folders).
    let touched_playlists: Vec<String> = {
        let mut stmt = tx
            .prepare("SELECT DISTINCT playlist_id FROM music_playlist_items WHERE track_id = ?1")?;
        let rows = stmt
            .query_map(params![loser_id], |r| r.get::<_, String>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        rows
    };
    if !touched_playlists.is_empty() {
        tx.execute(
            "UPDATE music_playlist_items SET track_id = ?1 WHERE track_id = ?2",
            params![winner_id, loser_id],
        )?;
        for pid in &touched_playlists {
            tx.execute(
                "UPDATE music_playlists SET revision = revision + 1, updated_at = ?2 WHERE id = ?1",
                params![pid, now],
            )?;
        }
    }

    // 10. Merge track pins (keep earliest sort_key), stations, and saved queues.
    tx.execute(
        "INSERT INTO music_pins (user_id, kind, target_id, sort_key)
         SELECT user_id, 'track', ?1, sort_key FROM music_pins
         WHERE kind = 'track' AND target_id = ?2
         ON CONFLICT(user_id, kind, target_id) DO UPDATE SET
             sort_key = MIN(music_pins.sort_key, excluded.sort_key)",
        params![winner_id, loser_id],
    )?;
    tx.execute(
        "DELETE FROM music_pins WHERE kind = 'track' AND target_id = ?1",
        params![loser_id],
    )?;
    tx.execute(
        "UPDATE music_stations SET seed_id = ?1 WHERE seed_kind = 'track' AND seed_id = ?2",
        params![winner_id, loser_id],
    )?;
    tx.execute(
        "UPDATE music_queue_state
         SET queue_json = REPLACE(queue_json, '\"' || ?2 || '\"', '\"' || ?1 || '\"'),
             revision = revision + 1,
             updated_at = ?3
         WHERE instr(queue_json, '\"' || ?2 || '\"') > 0",
        params![winner_id, loser_id, now],
    )?;

    // 11. Remove the merged duplicate row (cascades its remaining music_album_tracks / artists).
    tx.execute("DELETE FROM music_tracks WHERE id = ?1", params![loser_id])?;

    // 12. Bump library revision for every affected user.
    for uid in &affected_users {
        bump_library_revision(tx, uid)?;
    }

    Ok(affected_users)
}

#[derive(Clone, Debug)]
struct ScanTrack {
    id: String,
    album_id: Option<String>,
    identity: RecordingIdentity,
}

/// Repairs existing duplicate `music_tracks` rows in the database.
///
/// Each duplicate group is merged inside its own SQLite `IMMEDIATE` transaction, so:
/// - Interrupting at any point leaves the database consistent (each group is all-or-nothing),
/// - Re-running picks up any remaining groups without double-counting play/skip counts,
/// - Running on a clean database performs a single read-only scan and zero writes.
pub fn repair_duplicate_tracks(db: &Db) -> ApiResult<DuplicateRepairReport> {
    repair_duplicate_tracks_with_limit(db, None)
}

pub(crate) fn repair_duplicate_tracks_with_limit(
    db: &Db,
    max_groups: Option<usize>,
) -> ApiResult<DuplicateRepairReport> {
    // Phase 1: read-only scan to discover duplicate clusters without taking a write lock.
    let clusters: Vec<Vec<String>> = {
        let conn = db.conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, title, album_id, explicit, duration_ms
             FROM music_tracks
             WHERE duration_ms IS NOT NULL AND duration_ms > 0
             ORDER BY created_at ASC, id ASC",
        )?;
        let raw_tracks: Vec<CandidateTrackRow> = stmt
            .query_map([], |r| {
                Ok(CandidateTrackRow {
                    id: r.get(0)?,
                    title: r.get(1)?,
                    album_id: r.get(2)?,
                    explicit: r.get::<_, i64>(3)? != 0,
                    duration_ms: r
                        .get::<_, Option<i64>>(4)?
                        .and_then(|d| u64::try_from(d).ok()),
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        if raw_tracks.len() < 2 {
            return Ok(DuplicateRepairReport::default());
        }
        let all_ids: Vec<String> = raw_tracks.iter().map(|t| t.id.clone()).collect();
        let artists_map = load_track_artists_map(&conn, &all_ids)?;

        let mut buckets: HashMap<(bool, String, BTreeSet<String>), Vec<ScanTrack>> = HashMap::new();
        for row in raw_tracks {
            let Some(arts) = artists_map.get(&row.id) else {
                continue;
            };
            let Some(identity) =
                build_recording_identity(&row.title, arts, row.explicit, row.duration_ms)
            else {
                continue;
            };
            let key = (
                identity.explicit,
                identity.norm_title.clone(),
                identity.artists.clone(),
            );
            buckets.entry(key).or_default().push(ScanTrack {
                id: row.id,
                album_id: row.album_id,
                identity,
            });
        }

        // Complete-linkage clustering within each bucket: every pair in a cluster must satisfy
        // `same_recording`, preventing transitive duration chaining or artist-ID conflation.
        let mut out_clusters: Vec<Vec<String>> = Vec::new();
        for (_key, items) in buckets {
            if items.len() < 2 {
                continue;
            }
            let mut local_clusters: Vec<Vec<ScanTrack>> = Vec::new();
            for item in items {
                let target = local_clusters.iter_mut().find(|cluster| {
                    cluster.iter().all(|member| {
                        same_recording(
                            &member.identity,
                            member.album_id.as_deref(),
                            &item.identity,
                            item.album_id.as_deref(),
                        )
                    })
                });
                if let Some(cluster) = target {
                    cluster.push(item);
                } else {
                    local_clusters.push(vec![item]);
                }
            }
            for cluster in local_clusters {
                if cluster.len() > 1 {
                    let mut ids: Vec<String> = cluster.into_iter().map(|t| t.id).collect();
                    ids.sort();
                    out_clusters.push(ids);
                }
            }
        }
        out_clusters.sort();
        out_clusters
    };

    if clusters.is_empty() {
        return Ok(DuplicateRepairReport::default());
    }

    // Phase 2: merge each cluster in its own atomic `IMMEDIATE` transaction.
    let mut report = DuplicateRepairReport::default();
    let limit = max_groups.unwrap_or(usize::MAX);
    for group in clusters.into_iter().take(limit) {
        let mut conn = db.conn()?;
        let tx = conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|e| ApiError::Internal(format!("Music duplicate repair tx failed: {e}")))?;

        let Some(winner) = choose_canonical_winner(&tx, &group)? else {
            tx.commit()?;
            continue;
        };
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut removed_in_group = 0usize;
        for id in &group {
            if id == &winner {
                continue;
            }
            let exists: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM music_tracks WHERE id = ?1)",
                    params![id],
                    |r| r.get(0),
                )
                .unwrap_or(false);
            if exists {
                merge_track_into_tx(&tx, id, &winner, &now)?;
                removed_in_group += 1;
            }
        }
        tx.commit()?;
        if removed_in_group > 0 {
            report.groups_merged += 1;
            report.tracks_removed += removed_in_group;
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::Crypto;
    use crate::db::LATEST_SCHEMA_VERSION;
    use crate::music::smart::evaluate_smart_playlist;
    use crate::music::store::{MusicStore, TrackSourceInput, TrackSourceKind};
    use mchub_models::{
        MusicSmartField, MusicSmartOp, MusicSmartRule, MusicSmartRules, MusicSort, SortDir,
    };
    use tempfile::tempdir;

    fn open_test_db() -> (tempfile::TempDir, Db) {
        let dir = tempdir().expect("tempdir");
        let db = Db::open(&dir.path().join("mchub.sqlite")).expect("open db");
        (dir, db)
    }

    fn insert_user(conn: &Connection, id: &str, name: &str) {
        let now = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        conn.execute(
            "INSERT INTO users (id, username, display_name, is_admin, primary_image_tag, created_at, updated_at)
             VALUES (?1, ?2, ?2, 0, NULL, ?3, ?3)",
            params![id, name, now],
        )
        .unwrap();
    }

    fn artist(id: Option<&str>, name: &str) -> MusicArtistRef {
        MusicArtistRef {
            id: id.map(str::to_string),
            name: name.to_string(),
        }
    }

    #[test]
    fn recording_identity_matches_same_recording_and_separates_versions_and_ambiguous_cases() {
        let weeknd = vec![artist(Some("UCweeknd00000000000001"), "The Weeknd")];
        let a = build_recording_identity("Blinding Lights", &weeknd, false, Some(200_000)).unwrap();
        let b = build_recording_identity(
            "The Weeknd - Blinding Lights (Official Music Video)",
            &[artist(None, "The Weeknd - Topic")],
            false,
            Some(203_000),
        )
        .unwrap();
        let c = build_recording_identity(
            "Blinding Lights [Official Audio] - Lyric Video",
            &weeknd,
            false,
            Some(200_500),
        )
        .unwrap();
        assert!(same_recording(&a, Some("alb_s"), &b, Some("alb_a")));
        assert!(same_recording(&a, Some("alb_s"), &c, Some("alb_c")));

        // Featured artists in title vs artists list converge.
        let sb_list = build_recording_identity(
            "Starboy",
            &[
                artist(Some("UCweeknd00000000000001"), "The Weeknd"),
                artist(Some("UCdaft0000000000000001"), "Daft Punk"),
            ],
            true,
            Some(230_000),
        )
        .unwrap();
        let sb_title = build_recording_identity(
            "Starboy (feat. Daft Punk) (Official Video)",
            &weeknd,
            true,
            Some(231_000),
        )
        .unwrap();
        assert!(same_recording(&sb_list, None, &sb_title, None));

        // Solo vs guest duet MUST stay separate.
        let solo =
            build_recording_identity("Save Your Tears", &weeknd, false, Some(215_000)).unwrap();
        let duet = build_recording_identity(
            "Save Your Tears (with Ariana Grande)",
            &weeknd,
            false,
            Some(215_000),
        )
        .unwrap();
        assert!(!same_recording(&solo, None, &duet, None));

        // Diacritics & apostrophes converge; leading articles are preserved.
        let elan_1 = build_recording_identity(
            "Don't Stop Élan",
            &[artist(None, "Élan Noir")],
            false,
            Some(180_000),
        )
        .unwrap();
        let elan_2 = build_recording_identity(
            "Don’t Stop Elan",
            &[artist(None, "Elan Noir")],
            false,
            Some(180_000),
        )
        .unwrap();
        assert!(same_recording(&elan_1, None, &elan_2, None));
        let the_man = build_recording_identity("The Man", &weeknd, false, Some(200_000)).unwrap();
        let man = build_recording_identity("Man", &weeknd, false, Some(200_000)).unwrap();
        assert!(!same_recording(&the_man, None, &man, None));

        // Live, remix, acoustic, clean, explicit, remaster, official live video stay separate.
        for (title, explicit, dur) in [
            ("Blinding Lights (Live)", false, 200_000),
            ("Blinding Lights (Official Live Video)", false, 200_000),
            ("Blinding Lights - Live at SNL", false, 200_000),
            ("Blinding Lights (Chromatics Remix)", false, 200_000),
            ("Blinding Lights (Acoustic)", false, 200_000),
            ("Blinding Lights (Official Acoustic Video)", false, 200_000),
            ("Blinding Lights (Clean)", false, 200_000),
            ("Blinding Lights (Radio Edit)", false, 200_000),
            ("Blinding Lights (2024 Remaster)", false, 200_000),
            ("Blinding Lights", true, 200_000),
            ("Blinding Lights", false, 210_000), // > 5s difference
        ] {
            let other = build_recording_identity(title, &weeknd, explicit, Some(dur)).unwrap();
            assert!(
                !same_recording(&a, None, &other, None),
                "'{title}' (explicit={explicit}, dur={dur}) must stay separate"
            );
        }

        // Cover by someone else AND two different artists sharing the same name with distinct IDs.
        let cover = build_recording_identity(
            "Blinding Lights",
            &[artist(Some("UCcover000000000000001"), "Boyce Avenue")],
            false,
            Some(200_000),
        )
        .unwrap();
        assert!(!same_recording(&a, None, &cover, None));

        let ghost_a = build_recording_identity(
            "Ritual",
            &[artist(Some("UCghostA00000000000001"), "Ghost")],
            false,
            Some(240_000),
        )
        .unwrap();
        let ghost_b = build_recording_identity(
            "Ritual",
            &[artist(Some("UCghostB00000000000002"), "Ghost")],
            false,
            Some(240_000),
        )
        .unwrap();
        assert!(!same_recording(&ghost_a, None, &ghost_b, None));

        // Generic title ("Intro") across different albums stays separate; missing metadata yields None.
        let intro_a = build_recording_identity("Intro", &weeknd, false, Some(45_000)).unwrap();
        let intro_b = build_recording_identity("Intro", &weeknd, false, Some(45_000)).unwrap();
        assert!(!same_recording(
            &intro_a,
            Some("alb_1"),
            &intro_b,
            Some("alb_2")
        ));
        assert!(same_recording(
            &intro_a,
            Some("alb_1"),
            &intro_b,
            Some("alb_1")
        ));
        assert!(build_recording_identity("Blinding Lights", &weeknd, false, None).is_none());
        assert!(build_recording_identity("Blinding Lights", &[], false, Some(200_000)).is_none());
        assert!(build_recording_identity(
            "Blinding Lights",
            &[artist(None, "Unknown Artist")],
            false,
            Some(200_000)
        )
        .is_none());
    }

    #[test]
    fn repair_merges_existing_duplicates_losslessly_and_is_interrupt_safe_and_idempotent() {
        let (_dir, db) = open_test_db();
        let crypto = Crypto::from_config(_dir.path(), Some("0123456789abcdef0123456789abcdef"))
            .expect("crypto");
        let now = "2026-01-15T12:00:00.000Z";

        // Seed a pre-fix database that already contains two duplicate groups plus distinct versions.
        {
            let conn = db.conn().unwrap();
            insert_user(&conn, "u1", "alice");
            insert_user(&conn, "u2", "bob");
            conn.execute(
                "INSERT INTO music_artists (id, name, sort_name, updated_at) VALUES
                 ('art_1', 'The Midnight Signal', 'midnight signal', ?1),
                 ('art_cover', 'Harbor Acoustic', 'harbor acoustic', ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_albums (id, title, sort_title, kind, is_compilation, primary_artist, sort_artist, track_count, updated_at) VALUES
                 ('alb_single', 'Pulse - Single', 'pulse - single', 'single', 0, 'The Midnight Signal', 'midnight signal', 1, ?1),
                 ('alb_studio', 'Night Atlas', 'night atlas', 'album', 0, 'The Midnight Signal', 'midnight signal', 8, ?1),
                 ('alb_comp', 'Best Synth', 'best synth', 'compilation', 1, 'Various Artists', 'various artists', 12, ?1)",
                params![now],
            )
            .unwrap();

            // Group 1: three duplicates of "Pulse" (single ATV, album OMV, compilation ATV)
            // Group 2: two duplicates of "Harbor Light"
            // Distinct recordings that must stay separate: Live, Explicit, Cover
            for (id, title, sort_title, alb, disc, tno, dur, expl, created) in [
                (
                    "trk_g1_a",
                    "Pulse",
                    "pulse",
                    Some("alb_single"),
                    Some(1),
                    Some(1),
                    210_000i64,
                    0i64,
                    "2026-01-01T00:00:00.000Z",
                ),
                (
                    "trk_g1_b",
                    "The Midnight Signal - Pulse (Official Music Video)",
                    "midnight signal - pulse (official music video)",
                    Some("alb_studio"),
                    Some(1),
                    Some(4),
                    212_000,
                    0,
                    "2026-01-02T00:00:00.000Z",
                ),
                (
                    "trk_g1_c",
                    "Pulse",
                    "pulse",
                    Some("alb_comp"),
                    Some(2),
                    Some(7),
                    211_000,
                    0,
                    "2026-01-03T00:00:00.000Z",
                ),
                (
                    "trk_g2_a",
                    "Harbor Light",
                    "harbor light",
                    Some("alb_studio"),
                    Some(1),
                    Some(2),
                    195_000,
                    0,
                    "2026-01-01T00:00:00.000Z",
                ),
                (
                    "trk_g2_b",
                    "Harbor Light (Official Audio)",
                    "harbor light (official audio)",
                    Some("alb_comp"),
                    Some(1),
                    Some(5),
                    196_000,
                    0,
                    "2026-01-04T00:00:00.000Z",
                ),
                (
                    "trk_live",
                    "Pulse (Live)",
                    "pulse (live)",
                    Some("alb_studio"),
                    Some(2),
                    Some(1),
                    210_000,
                    0,
                    "2026-01-05T00:00:00.000Z",
                ),
                (
                    "trk_expl",
                    "Pulse",
                    "pulse",
                    Some("alb_studio"),
                    Some(1),
                    Some(8),
                    210_000,
                    1,
                    "2026-01-06T00:00:00.000Z",
                ),
                (
                    "trk_cover",
                    "Pulse",
                    "pulse",
                    Some("alb_comp"),
                    Some(1),
                    Some(9),
                    210_000,
                    0,
                    "2026-01-07T00:00:00.000Z",
                ),
            ] {
                conn.execute(
                    "INSERT INTO music_tracks (id, title, sort_title, sort_artist, album_id, disc_no, track_no, duration_ms, explicit, created_at, updated_at)
                     VALUES (?1, ?2, ?3, 'midnight signal', ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
                    params![id, title, sort_title, alb, disc, tno, dur, expl, created],
                )
                .unwrap();
                let (aid, aname) = if id == "trk_cover" {
                    (Some("art_cover"), "Harbor Acoustic")
                } else if id == "trk_g1_b" {
                    (None, "The Midnight Signal - Topic")
                } else {
                    (Some("art_1"), "The Midnight Signal")
                };
                conn.execute(
                    "INSERT INTO music_track_artists (track_id, position, artist_id, name, role)
                     VALUES (?1, 0, ?2, ?3, 'primary')",
                    params![id, aid, aname],
                )
                .unwrap();
            }

            // Sources
            for (vid, tid, kind, primary) in [
                ("PulseVid001", "trk_g1_a", "atv", 1i64),
                ("PulseVid002", "trk_g1_b", "omv", 1),
                ("PulseVid003", "trk_g1_c", "atv", 1),
                ("HarborVid01", "trk_g2_a", "atv", 1),
                ("HarborVid02", "trk_g2_b", "omv", 1),
                ("LiveVid0001", "trk_live", "atv", 1),
                ("ExplVid0001", "trk_expl", "atv", 1),
                ("CoverVid001", "trk_cover", "atv", 1),
            ] {
                conn.execute(
                    "INSERT INTO music_track_sources (video_id, track_id, kind, duration_ms, is_primary, checked_at)
                     VALUES (?1, ?2, ?3, 210000, ?4, ?5)",
                    params![vid, tid, kind, primary, now],
                )
                .unwrap();
            }

            // User library + split favorites / ratings / play counts / overrides across u1 and u2
            for (uid, tid, added) in [
                ("u1", "trk_g1_a", "2026-01-01T00:00:00.000Z"),
                ("u1", "trk_g1_b", "2026-01-05T00:00:00.000Z"),
                ("u1", "trk_g2_a", "2026-01-02T00:00:00.000Z"),
                ("u2", "trk_g1_b", "2026-01-06T00:00:00.000Z"),
            ] {
                conn.execute(
                    "INSERT INTO music_library_tracks (user_id, track_id, added_at) VALUES (?1, ?2, ?3)",
                    params![uid, tid, added],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO music_track_user (user_id, track_id, favorite, favorited_at, rating, hidden, play_count, skip_count, last_played_at, genre_override) VALUES
                 ('u1', 'trk_g1_a', 1, '2026-01-03T00:00:00.000Z', NULL, 0, 4, 1, '2026-01-10T00:00:00.000Z', NULL),
                 ('u1', 'trk_g1_b', 0, NULL, 5, 0, 6, 2, '2026-01-14T00:00:00.000Z', 'Synthwave'),
                 ('u1', 'trk_g1_c', 0, NULL, 3, 0, 1, 0, '2026-01-12T00:00:00.000Z', NULL),
                 ('u2', 'trk_g1_b', 1, '2026-01-08T00:00:00.000Z', 4, 0, 2, 0, '2026-01-11T00:00:00.000Z', NULL),
                 ('u1', 'trk_g2_a', 1, '2026-01-04T00:00:00.000Z', 4, 0, 3, 0, '2026-01-09T00:00:00.000Z', NULL),
                 ('u1', 'trk_g2_b', 0, NULL, NULL, 0, 2, 1, '2026-01-13T00:00:00.000Z', NULL)",
                [],
            )
            .unwrap();

            // Play & skip history rows split across duplicates
            for (tid, ts) in [
                ("trk_g1_a", "2026-01-10T00:00:00.000Z"),
                ("trk_g1_b", "2026-01-11T00:00:00.000Z"),
                ("trk_g1_b", "2026-01-14T00:00:00.000Z"),
                ("trk_g1_c", "2026-01-12T00:00:00.000Z"),
            ] {
                conn.execute(
                    "INSERT INTO music_plays (user_id, track_id, played_at, ms_played, completed)
                     VALUES ('u1', ?1, ?2, 200000, 1)",
                    params![tid, ts],
                )
                .unwrap();
            }
            conn.execute(
                "INSERT INTO music_skips (user_id, track_id, skipped_at, ms_played)
                 VALUES ('u1', 'trk_g1_b', '2026-01-11T01:00:00.000Z', 12000)",
                [],
            )
            .unwrap();

            // Folder, playlist with items at exact positions, smart playlist, pin, station, saved queue
            conn.execute(
                "INSERT INTO music_playlist_folders (id, user_id, parent_id, title, sort_key, created_at, updated_at)
                 VALUES ('fld_1', 'u1', NULL, 'Favorites Folder', 0, ?1, ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_playlists (id, user_id, kind, title, folder_id, revision, created_at, updated_at)
                 VALUES ('pl_1', 'u1', 'user', 'Night Drive', 'fld_1', 1, ?1, ?1)",
                params![now],
            )
            .unwrap();
            for (iid, tid, sort_key) in [
                ("pli_1", "trk_g1_a", 1024i64),
                ("pli_2", "trk_live", 2048),
                ("pli_3", "trk_g1_b", 3072),
            ] {
                conn.execute(
                    "INSERT INTO music_playlist_items (id, playlist_id, track_id, sort_key, added_by, added_at)
                     VALUES (?1, 'pl_1', ?2, ?3, 'u1', ?4)",
                    params![iid, tid, sort_key, now],
                )
                .unwrap();
            }
            let smart_rules = MusicSmartRules {
                match_all: true,
                rules: vec![
                    MusicSmartRule {
                        field: MusicSmartField::Favorite,
                        op: MusicSmartOp::IsTrue,
                        value: String::new(),
                    },
                    MusicSmartRule {
                        field: MusicSmartField::PlayCount,
                        op: MusicSmartOp::Gt,
                        value: "8".to_string(),
                    },
                ],
                sort: MusicSort::Plays,
                dir: SortDir::Desc,
                limit: Some(50),
                live: true,
            };
            conn.execute(
                "INSERT INTO music_playlists (id, user_id, kind, title, folder_id, rules_json, revision, created_at, updated_at)
                 VALUES ('pl_smart', 'u1', 'smart', 'Top Favorites', 'fld_1', ?1, 1, ?2, ?2)",
                params![serde_json::to_string(&smart_rules).unwrap(), now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_pins (user_id, kind, target_id, sort_key) VALUES ('u1', 'track', 'trk_g1_b', 2)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_stations (id, user_id, seed_kind, seed_id, title, created_at)
                 VALUES ('st_1', 'u1', 'track', 'trk_g1_c', 'Pulse Radio', ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_queue_state (user_id, queue_json, revision, updated_by_device_id, updated_at)
                 VALUES ('u1', '{\"items\":[\"trk_g1_b\",\"trk_g2_b\"]}', 1, 'dev1', ?1)",
                params![now],
            )
            .unwrap();
        }

        // Simulate interruption after 1 group, then finish, then re-run to verify idempotency.
        let r1 = repair_duplicate_tracks_with_limit(&db, Some(1)).unwrap();
        assert_eq!(r1.groups_merged, 1);

        let r2 = repair_duplicate_tracks(&db).unwrap();
        assert_eq!(r2.groups_merged, 1);

        let r3 = repair_duplicate_tracks(&db).unwrap();
        assert_eq!(r3, DuplicateRepairReport::default());

        // Verify final database state: zero data loss, zero double-counting, distinct versions intact.
        let conn = db.conn().unwrap();
        let remaining_tracks: i64 = conn
            .query_row("SELECT COUNT(*) FROM music_tracks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            remaining_tracks, 5,
            "2 canonical merged songs + live + explicit + cover"
        );

        // All 3 video sources of Pulse now resolve to the same canonical track.
        let store = MusicStore::new(db.clone());
        let pulse_id = store
            .resolve_existing_track_id("yt:PulseVid001")
            .unwrap()
            .unwrap();
        assert_eq!(
            store.resolve_existing_track_id("yt:PulseVid002").unwrap(),
            Some(pulse_id.clone())
        );
        assert_eq!(
            store.resolve_existing_track_id("yt:PulseVid003").unwrap(),
            Some(pulse_id.clone())
        );

        // u1's merged state on Pulse: favorite=1, rating=5, play_count=4+6+1=11, skip_count=3, genre_override='Synthwave'.
        let (fav, rating, plays, skips, last_played, genre_ov): (
            i64,
            Option<i64>,
            i64,
            i64,
            Option<String>,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT favorite, rating, play_count, skip_count, last_played_at, genre_override
                 FROM music_track_user WHERE user_id = 'u1' AND track_id = ?1",
                params![&pulse_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .unwrap();
        assert_eq!(fav, 1);
        assert_eq!(rating, Some(5));
        assert_eq!(plays, 11);
        assert_eq!(skips, 3);
        assert_eq!(last_played.as_deref(), Some("2026-01-14T00:00:00.000Z"));
        assert_eq!(genre_ov.as_deref(), Some("Synthwave"));

        // u2's favorite & play count survived untouched.
        let (u2_fav, u2_plays): (i64, i64) = conn
            .query_row(
                "SELECT favorite, play_count FROM music_track_user WHERE user_id = 'u2' AND track_id = ?1",
                params![&pulse_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((u2_fav, u2_plays), (1, 2));

        // All 4 play history rows and 1 skip row belong to canonical Pulse.
        let hist_plays: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM music_plays WHERE user_id = 'u1' AND track_id = ?1",
                params![&pulse_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hist_plays, 4);
        let hist_skips: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM music_skips WHERE user_id = 'u1' AND track_id = ?1",
                params![&pulse_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(hist_skips, 1);

        // Playlist items kept exact positions and folder membership.
        let pl_folder: Option<String> = conn
            .query_row(
                "SELECT folder_id FROM music_playlists WHERE id = 'pl_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pl_folder.as_deref(), Some("fld_1"));
        let items: Vec<(String, String, i64)> = {
            let mut stmt = conn
                .prepare("SELECT id, track_id, sort_key FROM music_playlist_items WHERE playlist_id = 'pl_1' ORDER BY sort_key ASC")
                .unwrap();
            stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        assert_eq!(
            items,
            vec![
                ("pli_1".to_string(), pulse_id.clone(), 1024),
                ("pli_2".to_string(), "trk_live".to_string(), 2048),
                ("pli_3".to_string(), pulse_id.clone(), 3072),
            ]
        );

        // Pin, station, and saved queue all point to the canonical IDs.
        let pin_target: String = conn
            .query_row(
                "SELECT target_id FROM music_pins WHERE user_id = 'u1' AND kind = 'track'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(pin_target, pulse_id);
        let st_seed: String = conn
            .query_row(
                "SELECT seed_id FROM music_stations WHERE id = 'st_1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(st_seed, pulse_id);
        let harbor_id = store
            .resolve_existing_track_id("yt:HarborVid01")
            .unwrap()
            .unwrap();
        let queue_json: String = conn
            .query_row(
                "SELECT queue_json FROM music_queue_state WHERE user_id = 'u1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            queue_json,
            format!("{{\"items\":[\"{pulse_id}\",\"{harbor_id}\"]}}")
        );

        // All 3 album memberships of Pulse were preserved in `music_album_tracks` with their own track_no.
        let alb_rows: Vec<(String, Option<i64>, Option<i64>)> = {
            let mut stmt = conn
                .prepare("SELECT album_id, disc_no, track_no FROM music_album_tracks WHERE track_id = ?1 ORDER BY album_id ASC")
                .unwrap();
            stmt.query_map(params![&pulse_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
        };
        assert_eq!(
            alb_rows,
            vec![
                ("alb_comp".to_string(), Some(2), Some(7)),
                ("alb_single".to_string(), Some(1), Some(1)),
                ("alb_studio".to_string(), Some(1), Some(4)),
            ]
        );

        // Smart playlist (`favorite = true AND play_count > 8`) now matches Pulse (11 plays)!
        let rules_json: String = conn
            .query_row(
                "SELECT rules_json FROM music_playlists WHERE id = 'pl_smart'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let rules: MusicSmartRules = serde_json::from_str(&rules_json).unwrap();
        let (smart_tracks, smart_total) =
            evaluate_smart_playlist(&conn, &crypto, "u1", &rules, Utc::now()).unwrap();
        assert_eq!(smart_total, 1);
        assert_eq!(smart_tracks[0].track_ref, pulse_id);
        assert_eq!(smart_tracks[0].play_count, 11);

        // Group 2 (Harbor Light) merged play_count = 3 + 2 = 5.
        let g2_plays: i64 = conn
            .query_row(
                "SELECT play_count FROM music_track_user WHERE user_id = 'u1' AND track_id = ?1",
                params![&harbor_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(g2_plays, 5);
    }

    #[test]
    fn existing_v18_db_without_album_tracks_table_backfills_without_schema_bump() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("mchub.sqlite");
        {
            let db = Db::open(&path).expect("open");
            assert_eq!(db.schema_version().unwrap(), LATEST_SCHEMA_VERSION);
            let conn = db.conn().unwrap();
            let now = "2026-01-10T00:00:00.000Z";
            conn.execute(
                "INSERT INTO music_albums (id, title, sort_title, kind, is_compilation, primary_artist, sort_artist, updated_at)
                 VALUES ('alb_old', 'Old Album', 'old album', 'album', 0, 'Old Artist', 'old artist', ?1)",
                params![now],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO music_tracks (id, title, sort_title, sort_artist, album_id, disc_no, track_no, duration_ms, created_at, updated_at)
                 VALUES ('trk_old', 'Old Song', 'old song', 'old artist', 'alb_old', 1, 3, 180000, ?1, ?1)",
                params![now],
            )
            .unwrap();
            conn.execute("DROP TABLE music_album_tracks", []).unwrap();
        }

        let reopened = Db::open(&path).expect("reopen v18 db");
        assert_eq!(reopened.schema_version().unwrap(), 18);
        let conn = reopened.conn().unwrap();
        let (disc, tno): (Option<i64>, Option<i64>) = conn
            .query_row(
                "SELECT disc_no, track_no FROM music_album_tracks WHERE album_id = 'alb_old' AND track_id = 'trk_old'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((disc, tno), (Some(1), Some(3)));
    }

    #[test]
    fn resolve_or_mint_merges_two_existing_rows_when_sources_link_them() {
        let (_dir, db) = open_test_db();
        {
            let conn = db.conn().unwrap();
            insert_user(&conn, "u1", "alice");
        }
        let store = MusicStore::new(db.clone());
        let id_atv = store
            .resolve_or_mint(&TrackMintInput {
                title: "Signal".to_string(),
                artists: vec![artist(None, "Artist A")],
                duration_ms: Some(200_000),
                sources: vec![TrackSourceInput {
                    video_id: "LinkAtv0001".to_string(),
                    kind: TrackSourceKind::Atv,
                    duration_ms: Some(200_000),
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        // Mint an OMV without artists/duration (simulating a fallback playback mint).
        let id_omv = store
            .resolve_or_mint(&TrackMintInput {
                title: "Signal".to_string(),
                sources: vec![TrackSourceInput {
                    video_id: "LinkOmv0001".to_string(),
                    kind: TrackSourceKind::Omv,
                    duration_ms: None,
                    is_primary: true,
                }],
                ..Default::default()
            })
            .unwrap();
        assert_ne!(id_atv, id_omv);

        {
            let conn = db.conn().unwrap();
            conn.execute(
                "INSERT INTO music_track_user (user_id, track_id, favorite, play_count) VALUES
                 ('u1', ?1, 1, 3),
                 ('u1', ?2, 0, 5)",
                params![&id_atv, &id_omv],
            )
            .unwrap();
        }

        // Now `resolve_audio` / playback links `LinkOmv0001` with `LinkAtv0001`.
        let merged = store
            .resolve_or_mint(&TrackMintInput {
                track_ref: Some(id_omv.clone()),
                title: "Signal".to_string(),
                sources: vec![
                    TrackSourceInput {
                        video_id: "LinkAtv0001".to_string(),
                        kind: TrackSourceKind::Atv,
                        duration_ms: Some(200_000),
                        is_primary: true,
                    },
                    TrackSourceInput {
                        video_id: "LinkOmv0001".to_string(),
                        kind: TrackSourceKind::Omv,
                        duration_ms: Some(200_000),
                        is_primary: false,
                    },
                ],
                ..Default::default()
            })
            .unwrap();
        assert_eq!(merged, id_atv);
        assert_eq!(
            store.resolve_existing_track_id("yt:LinkOmv0001").unwrap(),
            Some(id_atv.clone())
        );
        let conn = db.conn().unwrap();
        let (fav, plays): (i64, i64) = conn
            .query_row(
                "SELECT favorite, play_count FROM music_track_user WHERE user_id = 'u1' AND track_id = ?1",
                params![&id_atv],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((fav, plays), (1, 8));
    }
}
