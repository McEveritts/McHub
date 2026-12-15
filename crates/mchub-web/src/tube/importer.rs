//! Client-side (WASM-safe, pure Rust) parsers for subscription / watch-history imports, plus
//! byte-budgeted batching so every upload stays far below the server's 2 MiB body limit.
//!
//! Auto-detected formats:
//! - YouTube Takeout `subscriptions.csv` (`Channel Id,Channel Url,Channel Title`; RFC 4180),
//! - NewPipe JSON (`{"app_version": .., "subscriptions": [{"service_id": 0, "url", "name"}]}`),
//! - Piped JSON (`{"format": "Piped", "subscriptions": [{"url", "name"}]}`),
//! - YouTube Takeout `watch-history.json` (`[{"title": "Watched ..", "titleUrl", "subtitles", "time"}]`).

use std::collections::HashMap;
use std::fmt;

use mchub_models::{
    is_valid_yt_channel_id, is_valid_yt_handle, is_valid_yt_video_id, TubeImportChannelEntry,
    TubeImportHistoryEntry, TubeImportHistoryRequest, TubeImportSubscriptionsRequest,
};
use serde::Serialize;
use serde_json::Value;

/// Default (and maximum) items per uploaded batch.
pub const IMPORT_MAX_BATCH_ITEMS: usize = 500;
/// Default (and maximum) serialized bytes per uploaded batch (900 KiB).
pub const IMPORT_MAX_BATCH_BYTES: usize = 900 * 1024;
/// Names/titles longer than this are truncated (keeps single entries tiny).
pub const IMPORT_MAX_TEXT_CHARS: usize = 300;
/// Takeout prefixes watch-history titles with this verb.
const WATCHED_PREFIX: &str = "Watched ";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TubeImportFormat {
    TakeoutSubscriptionsCsv,
    NewPipeJson,
    PipedJson,
    TakeoutWatchHistoryJson,
}

impl TubeImportFormat {
    pub fn label(self) -> &'static str {
        match self {
            Self::TakeoutSubscriptionsCsv => "YouTube Takeout subscriptions (CSV)",
            Self::NewPipeJson => "NewPipe subscriptions (JSON)",
            Self::PipedJson => "Piped subscriptions (JSON)",
            Self::TakeoutWatchHistoryJson => "YouTube Takeout watch history (JSON)",
        }
    }

    pub fn is_history(self) -> bool {
        matches!(self, Self::TakeoutWatchHistoryJson)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TubeImportData {
    Subscriptions(Vec<TubeImportChannelEntry>),
    History(Vec<TubeImportHistoryEntry>),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TubeImportParsed {
    pub format: TubeImportFormat,
    pub data: TubeImportData,
    /// Rows that were present but unusable (no channel id, removed video, ads, ...).
    pub skipped: usize,
}

impl TubeImportParsed {
    pub fn len(&self) -> usize {
        match &self.data {
            TubeImportData::Subscriptions(v) => v.len(),
            TubeImportData::History(v) => v.len(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TubeImportError {
    Empty,
    InvalidJson(String),
    UnrecognizedFormat,
    NoEntries(TubeImportFormat),
}

impl fmt::Display for TubeImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => write!(f, "The file is empty."),
            Self::InvalidJson(e) => write!(f, "The file is not valid JSON: {e}"),
            Self::UnrecognizedFormat => write!(
                f,
                "Unrecognized file. Use a YouTube Takeout subscriptions.csv or watch-history.json, or a NewPipe / Piped export."
            ),
            Self::NoEntries(format) => write!(f, "No importable entries found in this {}.", format.label()),
        }
    }
}

impl std::error::Error for TubeImportError {}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn clean_text(raw: &str) -> String {
    let collapsed: String = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    collapsed.chars().take(IMPORT_MAX_TEXT_CHARS).collect()
}

fn non_empty(raw: &str) -> Option<String> {
    let cleaned = clean_text(raw);
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Extracts a `UC...` channel id from a bare id or any URL containing `/channel/UC...`.
pub fn extract_channel_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if is_valid_yt_channel_id(trimmed) {
        return Some(trimmed.to_string());
    }
    let idx = trimmed.find("/channel/")?;
    let rest = &trimmed[idx + "/channel/".len()..];
    let end = rest
        .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .unwrap_or(rest.len());
    let id = &rest[..end];
    is_valid_yt_channel_id(id).then(|| id.to_string())
}

/// Extracts an `@handle` from a bare handle or a `youtube.com/@handle` URL.
pub fn extract_handle(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let start = trimmed.find('@')?;
    let rest = &trimmed[start..];
    let end = rest[1..]
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_')))
        .map_or(rest.len(), |i| i + 1);
    let handle = &rest[..end];
    if start > 0 && !trimmed[..start].ends_with('/') {
        return None;
    }
    is_valid_yt_handle(handle).then(|| handle.to_string())
}

/// Extracts an 11-char video id from `watch?v=`, `youtu.be/`, `/shorts/`, `/embed/` or `/live/`.
pub fn extract_video_id(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let take_id = |rest: &str| -> Option<String> {
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(rest.len());
        let id = &rest[..end];
        is_valid_yt_video_id(id).then(|| id.to_string())
    };
    if let Some(query_start) = trimmed.find('?') {
        let query = trimmed[query_start + 1..].split('#').next().unwrap_or("");
        for pair in query.split('&') {
            if let Some(v) = pair.strip_prefix("v=") {
                if let Some(id) = take_id(v) {
                    return Some(id);
                }
            }
        }
    }
    for marker in ["youtu.be/", "/shorts/", "/embed/", "/live/", "/v/"] {
        if let Some(idx) = trimmed.find(marker) {
            if let Some(id) = take_id(&trimmed[idx + marker.len()..]) {
                return Some(id);
            }
        }
    }
    None
}

/// Strict RFC 4180 CSV reader: quoted fields, `""` escapes, embedded commas/newlines, CRLF/LF.
pub fn parse_csv(raw: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field = String::new();
    let mut in_quotes = false;
    let mut field_started = false;
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' if !field_started => {
                in_quotes = true;
                field_started = true;
            }
            ',' => {
                row.push(std::mem::take(&mut field));
                field_started = false;
            }
            '\r' | '\n' => {
                if c == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                row.push(std::mem::take(&mut field));
                field_started = false;
                if !(row.len() == 1 && row[0].is_empty()) {
                    rows.push(std::mem::take(&mut row));
                } else {
                    row.clear();
                }
            }
            _ => {
                field.push(c);
                field_started = true;
            }
        }
    }
    if field_started || !field.is_empty() || !row.is_empty() {
        row.push(field);
        if !(row.len() == 1 && row[0].is_empty()) {
            rows.push(row);
        }
    }
    rows
}

// ---------------------------------------------------------------------------
// Format detection & parsing
// ---------------------------------------------------------------------------

fn strip_bom(raw: &str) -> &str {
    raw.strip_prefix('\u{feff}').unwrap_or(raw)
}

fn json_format(value: &Value) -> Option<TubeImportFormat> {
    match value {
        Value::Array(items) => items
            .iter()
            .any(|i| i.get("titleUrl").is_some() || i.get("title").is_some())
            .then_some(TubeImportFormat::TakeoutWatchHistoryJson),
        Value::Object(map) => {
            if !map.get("subscriptions").is_some_and(Value::is_array) {
                return None;
            }
            let is_piped = map
                .get("format")
                .and_then(Value::as_str)
                .is_some_and(|f| f.trim().eq_ignore_ascii_case("piped"));
            Some(if is_piped {
                TubeImportFormat::PipedJson
            } else {
                TubeImportFormat::NewPipeJson
            })
        }
        _ => None,
    }
}

/// Detects the format without fully parsing entries (`None` = unrecognized).
pub fn detect_import_format(raw: &str) -> Option<TubeImportFormat> {
    let text = strip_bom(raw).trim_start();
    if text.starts_with('{') || text.starts_with('[') {
        let value: Value = serde_json::from_str(text).ok()?;
        return json_format(&value);
    }
    let rows = parse_csv(text);
    rows.iter()
        .take(5)
        .any(|r| r.iter().any(|f| extract_channel_id(f).is_some()))
        .then_some(TubeImportFormat::TakeoutSubscriptionsCsv)
}

/// Auto-detects and parses an import file.
pub fn parse_import(raw: &str) -> Result<TubeImportParsed, TubeImportError> {
    let text = strip_bom(raw).trim();
    if text.is_empty() {
        return Err(TubeImportError::Empty);
    }
    let parsed = if text.starts_with('{') || text.starts_with('[') {
        let value: Value =
            serde_json::from_str(text).map_err(|e| TubeImportError::InvalidJson(e.to_string()))?;
        match json_format(&value).ok_or(TubeImportError::UnrecognizedFormat)? {
            TubeImportFormat::TakeoutWatchHistoryJson => parse_watch_history(&value),
            format => parse_json_subscriptions(&value, format),
        }
    } else {
        let (parsed, header_recognized) = parse_takeout_csv_inner(text);
        if parsed.is_empty() && !header_recognized && detect_import_format(text).is_none() {
            return Err(TubeImportError::UnrecognizedFormat);
        }
        parsed
    };
    if parsed.is_empty() {
        return Err(TubeImportError::NoEntries(parsed.format));
    }
    Ok(parsed)
}

/// Merges duplicate channel ids, keeping the first non-empty name/handle.
fn push_channel(
    out: &mut Vec<TubeImportChannelEntry>,
    index: &mut HashMap<String, usize>,
    entry: TubeImportChannelEntry,
) {
    match index.get(&entry.channel_id) {
        Some(&i) => {
            let existing = &mut out[i];
            if existing.name.is_none() {
                existing.name = entry.name;
            }
            if existing.handle.is_none() {
                existing.handle = entry.handle;
            }
        }
        None => {
            index.insert(entry.channel_id.clone(), out.len());
            out.push(entry);
        }
    }
}

/// Parses Takeout `subscriptions.csv`. Uses the English header when present and otherwise
/// (localized Takeout) finds the id/url/title columns heuristically per row.
pub fn parse_takeout_csv(raw: &str) -> TubeImportParsed {
    parse_takeout_csv_inner(raw).0
}

/// Returns the parse plus whether the English Takeout header (`Channel Id`) was recognized.
fn parse_takeout_csv_inner(raw: &str) -> (TubeImportParsed, bool) {
    let rows = parse_csv(strip_bom(raw));
    let mut out = Vec::new();
    let mut index = HashMap::new();
    let mut skipped = 0;
    let mut columns: Option<(Option<usize>, Option<usize>, Option<usize>)> = None;
    for (row_idx, row) in rows.iter().enumerate() {
        if row_idx == 0 && !row.iter().any(|f| extract_channel_id(f).is_some()) {
            let find = |name: &str| {
                row.iter().position(|h| {
                    h.trim()
                        .trim_start_matches('\u{feff}')
                        .eq_ignore_ascii_case(name)
                })
            };
            columns = Some((
                find("channel id"),
                find("channel url"),
                find("channel title"),
            ));
            continue;
        }
        if row.iter().all(|f| f.trim().is_empty()) {
            continue;
        }
        let cell = |i: Option<usize>| i.and_then(|i| row.get(i)).map(String::as_str);
        let (id_col, url_col, title_col) = columns.unwrap_or((None, None, None));
        let channel_id = cell(id_col)
            .and_then(extract_channel_id)
            .or_else(|| cell(url_col).and_then(extract_channel_id))
            .or_else(|| row.iter().find_map(|f| extract_channel_id(f)));
        let Some(channel_id) = channel_id else {
            skipped += 1;
            continue;
        };
        let name = cell(title_col).and_then(non_empty).or_else(|| {
            // Heuristic: the last cell that is neither the id nor a URL.
            row.iter()
                .rev()
                .map(|f| f.trim())
                .find(|f| !f.is_empty() && extract_channel_id(f).is_none() && !f.contains("://"))
                .and_then(non_empty)
        });
        let handle = row
            .iter()
            .filter(|f| f.contains("youtube.com/@"))
            .find_map(|f| extract_handle(f));
        push_channel(
            &mut out,
            &mut index,
            TubeImportChannelEntry {
                channel_id,
                name,
                handle,
            },
        );
    }
    let header_recognized = columns.is_some_and(|(id, _, _)| id.is_some());
    (
        TubeImportParsed {
            format: TubeImportFormat::TakeoutSubscriptionsCsv,
            data: TubeImportData::Subscriptions(out),
            skipped,
        },
        header_recognized,
    )
}

/// Parses NewPipe or Piped `{"subscriptions": [...]}` exports. NewPipe entries for non-YouTube
/// services (`service_id != 0`) are skipped.
pub fn parse_json_subscriptions(value: &Value, format: TubeImportFormat) -> TubeImportParsed {
    let mut out = Vec::new();
    let mut index = HashMap::new();
    let mut skipped = 0;
    let items = value
        .get("subscriptions")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    for item in items {
        let service_id = item.get("service_id").and_then(Value::as_i64).unwrap_or(0);
        let url = item.get("url").and_then(Value::as_str).unwrap_or("");
        let channel_id = if service_id == 0 {
            extract_channel_id(url).or_else(|| {
                item.get("channel_id")
                    .or_else(|| item.get("channelId"))
                    .and_then(Value::as_str)
                    .and_then(extract_channel_id)
            })
        } else {
            None
        };
        let Some(channel_id) = channel_id else {
            skipped += 1;
            continue;
        };
        let name = item.get("name").and_then(Value::as_str).and_then(non_empty);
        let handle = extract_handle(url);
        push_channel(
            &mut out,
            &mut index,
            TubeImportChannelEntry {
                channel_id,
                name,
                handle,
            },
        );
    }
    TubeImportParsed {
        format,
        data: TubeImportData::Subscriptions(out),
        skipped,
    }
}

fn history_title(raw: &str) -> String {
    let trimmed = raw.trim();
    clean_text(trimmed.strip_prefix(WATCHED_PREFIX).unwrap_or(trimmed))
}

fn is_ad_entry(item: &Value) -> bool {
    item.get("details")
        .and_then(Value::as_array)
        .is_some_and(|details| {
            details.iter().any(|d| {
                d.get("name")
                    .and_then(Value::as_str)
                    .is_some_and(|n| n.to_ascii_lowercase().contains("google ads"))
            })
        })
}

/// Parses Takeout `watch-history.json`. Removed videos, ads, and rows without a valid video id
/// or timestamp are skipped. Duplicates are kept here; [`chunk_history_batches`] dedupes.
pub fn parse_watch_history(value: &Value) -> TubeImportParsed {
    let mut out = Vec::new();
    let mut skipped = 0;
    for item in value.as_array().map(Vec::as_slice).unwrap_or_default() {
        let video_id = item
            .get("titleUrl")
            .and_then(Value::as_str)
            .and_then(extract_video_id);
        let watched_at = item
            .get("time")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|t| !t.is_empty());
        let (Some(video_id), Some(watched_at)) = (video_id, watched_at) else {
            skipped += 1;
            continue;
        };
        if is_ad_entry(item) {
            skipped += 1;
            continue;
        }
        let title = item
            .get("title")
            .and_then(Value::as_str)
            .map(history_title)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| video_id.clone());
        let subtitle = item
            .get("subtitles")
            .and_then(Value::as_array)
            .and_then(|s| s.first());
        let channel_id = subtitle
            .and_then(|s| s.get("url"))
            .and_then(Value::as_str)
            .and_then(extract_channel_id);
        let channel_name = subtitle
            .and_then(|s| s.get("name"))
            .and_then(Value::as_str)
            .and_then(non_empty);
        out.push(TubeImportHistoryEntry {
            video_id,
            title,
            channel_id,
            channel_name,
            watched_at: watched_at.to_string(),
        });
    }
    TubeImportParsed {
        format: TubeImportFormat::TakeoutWatchHistoryJson,
        data: TubeImportData::History(out),
        skipped,
    }
}

// ---------------------------------------------------------------------------
// Timestamps (dedupe ordering)
// ---------------------------------------------------------------------------

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Milliseconds since the Unix epoch for RFC 3339 timestamps (`2024-05-01T12:34:56.789Z`,
/// `+02:00` offsets, any fraction length). `None` when unparsable.
pub fn rfc3339_millis(raw: &str) -> Option<i64> {
    let s = raw.trim();
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = s.get(range)?;
        part.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| part.parse().ok())?
    };
    let bytes = s.as_bytes();
    if bytes.len() < 19
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !matches!(bytes[10], b'T' | b't' | b' ')
        || bytes[13] != b':'
        || bytes[16] != b':'
    {
        return None;
    }
    let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
    let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let mut rest = &s[19..];
    let mut millis = 0i64;
    if let Some(frac) = rest.strip_prefix('.') {
        let digits = frac.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            return None;
        }
        let padded: String = frac[..digits]
            .chars()
            .chain("000".chars())
            .take(3)
            .collect();
        millis = padded.parse().ok()?;
        rest = &frac[digits..];
    }
    let offset_secs = match rest {
        "" | "Z" | "z" => 0,
        tz if tz.len() == 6
            && matches!(tz.as_bytes()[0], b'+' | b'-')
            && tz.as_bytes()[3] == b':' =>
        {
            let h: i64 = tz.get(1..3)?.parse().ok()?;
            let m: i64 = tz.get(4..6)?.parse().ok()?;
            let sign = if tz.starts_with('-') { -1 } else { 1 };
            sign * (h * 3600 + m * 60)
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day);
    let secs = days * 86_400 + hour * 3600 + minute * 60 + second - offset_secs;
    Some(secs * 1000 + millis)
}

fn is_later(candidate: &str, existing: &str) -> bool {
    match (rfc3339_millis(candidate), rfc3339_millis(existing)) {
        (Some(a), Some(b)) => a > b,
        (Some(_), None) => true,
        (None, Some(_)) => false,
        (None, None) => candidate > existing,
    }
}

/// Keeps one entry per video id: the one with the latest `watched_at` (first-seen order).
pub fn dedupe_history(entries: &[TubeImportHistoryEntry]) -> Vec<TubeImportHistoryEntry> {
    let mut out: Vec<TubeImportHistoryEntry> = Vec::with_capacity(entries.len());
    let mut index: HashMap<&str, usize> = HashMap::new();
    for entry in entries {
        match index.get(entry.video_id.as_str()) {
            Some(&i) => {
                if is_later(&entry.watched_at, &out[i].watched_at) {
                    out[i] = entry.clone();
                }
            }
            None => {
                index.insert(entry.video_id.as_str(), out.len());
                out.push(entry.clone());
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Byte-budget chunking
// ---------------------------------------------------------------------------

fn json_len<T: Serialize>(value: &T) -> usize {
    serde_json::to_vec(value).map_or(0, |v| v.len())
}

/// Splits `entries` into groups of at most `max_items` whose serialized request (envelope with
/// worst-case `batch_index`/`total_batches` digits + entries + commas) fits in `max_bytes`.
/// An entry that alone exceeds the budget still gets its own batch.
fn chunk_by_budget<T: Serialize + Clone>(
    entries: &[T],
    max_items: usize,
    max_bytes: usize,
    envelope_bytes: usize,
) -> Vec<Vec<T>> {
    let max_items = max_items.clamp(1, IMPORT_MAX_BATCH_ITEMS);
    let max_bytes = max_bytes.clamp(1, IMPORT_MAX_BATCH_BYTES);
    let mut batches: Vec<Vec<T>> = Vec::new();
    let mut current: Vec<T> = Vec::new();
    let mut current_bytes = envelope_bytes;
    for entry in entries {
        let entry_bytes = json_len(entry);
        let added = entry_bytes + usize::from(!current.is_empty());
        if !current.is_empty() && (current.len() >= max_items || current_bytes + added > max_bytes)
        {
            batches.push(std::mem::take(&mut current));
            current_bytes = envelope_bytes;
        }
        current_bytes += entry_bytes + usize::from(!current.is_empty());
        current.push(entry.clone());
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

/// Splits subscriptions into upload batches (`<= max_batch_items`, `<= max_batch_bytes`;
/// both capped at 500 items / 900 KiB) with `batch_index` / `total_batches` filled in.
pub fn chunk_subscription_batches(
    entries: &[TubeImportChannelEntry],
    max_batch_items: usize,
    max_batch_bytes: usize,
) -> Vec<TubeImportSubscriptionsRequest> {
    let envelope = json_len(&TubeImportSubscriptionsRequest {
        channels: Vec::new(),
        batch_index: usize::MAX,
        total_batches: usize::MAX,
    });
    let batches = chunk_by_budget(entries, max_batch_items, max_batch_bytes, envelope);
    let total = batches.len();
    batches
        .into_iter()
        .enumerate()
        .map(|(batch_index, channels)| TubeImportSubscriptionsRequest {
            channels,
            batch_index,
            total_batches: total,
        })
        .collect()
}

/// Dedupes history (latest `watched_at` per video) and splits it into upload batches
/// (`<= max_batch_items`, `<= max_batch_bytes`; both capped at 500 items / 900 KiB).
pub fn chunk_history_batches(
    entries: &[TubeImportHistoryEntry],
    max_batch_items: usize,
    max_batch_bytes: usize,
) -> Vec<TubeImportHistoryRequest> {
    let deduped = dedupe_history(entries);
    let envelope = json_len(&TubeImportHistoryRequest {
        items: Vec::new(),
        batch_index: usize::MAX,
        total_batches: usize::MAX,
    });
    let batches = chunk_by_budget(&deduped, max_batch_items, max_batch_bytes, envelope);
    let total = batches.len();
    batches
        .into_iter()
        .enumerate()
        .map(|(batch_index, items)| TubeImportHistoryRequest {
            items,
            batch_index,
            total_batches: total,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const CH1: &str = "UC_x5XG1OV2P6uZZ5FSM9Ttw";
    const CH2: &str = "UCuAXFkgsw1L7xaCfnd5JJOw";
    const CH3: &str = "UCBR8-60-B28hp2BmDPdntcQ";

    fn subs(parsed: &TubeImportParsed) -> &[TubeImportChannelEntry] {
        match &parsed.data {
            TubeImportData::Subscriptions(v) => v,
            TubeImportData::History(_) => panic!("expected subscriptions"),
        }
    }

    fn history(parsed: &TubeImportParsed) -> &[TubeImportHistoryEntry] {
        match &parsed.data {
            TubeImportData::History(v) => v,
            TubeImportData::Subscriptions(_) => panic!("expected history"),
        }
    }

    #[test]
    fn csv_parser_handles_rfc4180_quoting() {
        let rows = parse_csv("a,\"b, c\",\"say \"\"hi\"\"\"\r\n\"multi\nline\",,x\n\n");
        assert_eq!(
            rows,
            vec![
                vec![
                    "a".to_string(),
                    "b, c".to_string(),
                    "say \"hi\"".to_string()
                ],
                vec!["multi\nline".to_string(), String::new(), "x".to_string()],
            ]
        );
        assert_eq!(
            parse_csv("no-newline"),
            vec![vec!["no-newline".to_string()]]
        );
        assert!(parse_csv("").is_empty());
    }

    #[test]
    fn parses_takeout_subscriptions_csv() {
        let csv = format!(
            "\u{feff}Channel Id,Channel Url,Channel Title\r\n\
             {CH1},http://www.youtube.com/channel/{CH1},Google for Developers\r\n\
             {CH2},http://www.youtube.com/channel/{CH2},\"Rick Astley, Official\"\r\n\
             not-a-channel,http://www.youtube.com/user/foo,Broken Row\r\n\
             {CH1},http://www.youtube.com/channel/{CH1},Duplicate\r\n\
             \r\n"
        );
        assert_eq!(
            detect_import_format(&csv),
            Some(TubeImportFormat::TakeoutSubscriptionsCsv)
        );
        let parsed = parse_import(&csv).unwrap();
        assert_eq!(parsed.format, TubeImportFormat::TakeoutSubscriptionsCsv);
        assert_eq!(parsed.skipped, 1);
        let s = subs(&parsed);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].channel_id, CH1);
        assert_eq!(s[0].name.as_deref(), Some("Google for Developers"));
        assert_eq!(s[1].name.as_deref(), Some("Rick Astley, Official"));
    }

    #[test]
    fn parses_localized_takeout_csv_heuristically() {
        let csv = format!(
            "Kanal-ID,Kanal-URL,Kanaltitel\n{CH3},http://www.youtube.com/channel/{CH3},YouTube\n"
        );
        let parsed = parse_import(&csv).unwrap();
        let s = subs(&parsed);
        assert_eq!(s.len(), 1);
        assert_eq!(s[0].channel_id, CH3);
        assert_eq!(s[0].name.as_deref(), Some("YouTube"));
    }

    #[test]
    fn parses_newpipe_json() {
        let json = format!(
            r#"{{"app_version":"0.27.6","app_version_int":1000,"subscriptions":[
                {{"service_id":0,"url":"https://www.youtube.com/channel/{CH1}","name":"Google  for Developers"}},
                {{"service_id":1,"url":"https://soundcloud.com/someone","name":"SoundCloud artist"}},
                {{"service_id":0,"url":"https://www.youtube.com/@handleonly","name":"No id"}},
                {{"service_id":0,"url":"https://www.youtube.com/channel/{CH2}","name":""}}
            ]}}"#
        );
        assert_eq!(
            detect_import_format(&json),
            Some(TubeImportFormat::NewPipeJson)
        );
        let parsed = parse_import(&json).unwrap();
        assert_eq!(parsed.format, TubeImportFormat::NewPipeJson);
        assert_eq!(parsed.skipped, 2);
        let s = subs(&parsed);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].name.as_deref(), Some("Google for Developers"));
        assert_eq!(s[1].name, None);
    }

    #[test]
    fn parses_piped_json() {
        let json = format!(
            r#"{{"format":"Piped","version":1,"playlists":[],"subscriptions":[
                {{"url":"/channel/{CH1}","name":"Google for Developers","avatar":"x"}},
                {{"url":"https://www.youtube.com/channel/{CH2}","name":"Rick"}},
                {{"url":"","name":"empty"}}
            ]}}"#
        );
        assert_eq!(
            detect_import_format(&json),
            Some(TubeImportFormat::PipedJson)
        );
        let parsed = parse_import(&json).unwrap();
        assert_eq!(parsed.format, TubeImportFormat::PipedJson);
        assert_eq!(subs(&parsed).len(), 2);
        assert_eq!(parsed.skipped, 1);
    }

    #[test]
    fn parses_takeout_watch_history() {
        let json = format!(
            r#"[
              {{"header":"YouTube","title":"Watched Never Gonna Give You Up","titleUrl":"https://www.youtube.com/watch?v=dQw4w9WgXcQ",
                "subtitles":[{{"name":"Rick Astley","url":"https://www.youtube.com/channel/{CH2}"}}],"time":"2024-05-01T12:00:00.123Z"}},
              {{"header":"YouTube","title":"Watched a video that has been removed","time":"2024-04-01T00:00:00Z"}},
              {{"header":"YouTube","title":"Watched Some Ad","titleUrl":"https://www.youtube.com/watch?v=aaaaaaaaaaa",
                "details":[{{"name":"From Google Ads"}}],"time":"2024-04-02T00:00:00Z"}},
              {{"header":"YouTube Music","title":"Watched https://music.youtube.com/watch?v=bbbbbbbbbbb","titleUrl":"https://music.youtube.com/watch?v=bbbbbbbbbbb","time":"2024-04-03T00:00:00Z"}},
              {{"title":"Watched No time","titleUrl":"https://www.youtube.com/watch?v=ccccccccccc"}}
            ]"#
        );
        assert_eq!(
            detect_import_format(&json),
            Some(TubeImportFormat::TakeoutWatchHistoryJson)
        );
        let parsed = parse_import(&json).unwrap();
        assert!(parsed.format.is_history());
        assert_eq!(parsed.skipped, 3);
        let h = history(&parsed);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].video_id, "dQw4w9WgXcQ");
        assert_eq!(h[0].title, "Never Gonna Give You Up");
        assert_eq!(h[0].channel_id.as_deref(), Some(CH2));
        assert_eq!(h[0].channel_name.as_deref(), Some("Rick Astley"));
        assert_eq!(h[0].watched_at, "2024-05-01T12:00:00.123Z");
        assert_eq!(h[1].video_id, "bbbbbbbbbbb");
        assert_eq!(h[1].channel_id, None);
    }

    #[test]
    fn rejects_empty_unknown_and_malformed_files() {
        assert_eq!(parse_import("\u{feff}  \n "), Err(TubeImportError::Empty));
        assert!(matches!(
            parse_import("{not json"),
            Err(TubeImportError::InvalidJson(_))
        ));
        assert_eq!(
            parse_import(r#"{"foo": 1}"#),
            Err(TubeImportError::UnrecognizedFormat)
        );
        assert_eq!(
            parse_import("[1, 2, 3]"),
            Err(TubeImportError::UnrecognizedFormat)
        );
        assert_eq!(
            parse_import("hello,world\nfoo,bar"),
            Err(TubeImportError::UnrecognizedFormat)
        );
        assert_eq!(
            parse_import(r#"{"subscriptions": []}"#),
            Err(TubeImportError::NoEntries(TubeImportFormat::NewPipeJson))
        );
        assert_eq!(
            parse_import("Channel Id,Channel Url,Channel Title\n"),
            Err(TubeImportError::NoEntries(
                TubeImportFormat::TakeoutSubscriptionsCsv
            ))
        );
        assert_eq!(detect_import_format("random text"), None);
        assert!(!TubeImportError::UnrecognizedFormat.to_string().is_empty());
    }

    #[test]
    fn id_extractors() {
        assert_eq!(
            extract_video_id("https://youtu.be/dQw4w9WgXcQ?si=abc").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/shorts/dQw4w9WgXcQ").as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?feature=share&v=dQw4w9WgXcQ&t=1")
                .as_deref(),
            Some("dQw4w9WgXcQ")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=short"),
            None
        );
        assert_eq!(
            extract_channel_id(&format!("https://youtube.com/channel/{CH1}/videos")).as_deref(),
            Some(CH1)
        );
        assert_eq!(
            extract_channel_id("https://youtube.com/channel/UCshort"),
            None
        );
        assert_eq!(
            extract_handle("https://www.youtube.com/@Some.Handle_1/videos").as_deref(),
            Some("@Some.Handle_1")
        );
        assert_eq!(extract_handle("mail@example.com"), None);
    }

    #[test]
    fn rfc3339_parsing_orders_mixed_precision() {
        let base = rfc3339_millis("2024-05-01T12:00:00Z").unwrap();
        assert_eq!(rfc3339_millis("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(rfc3339_millis("2024-05-01T12:00:00.5Z"), Some(base + 500));
        assert_eq!(rfc3339_millis("2024-05-01T14:00:00+02:00"), Some(base));
        assert_eq!(
            rfc3339_millis("2024-05-01T12:00:00.123456Z"),
            Some(base + 123)
        );
        assert_eq!(rfc3339_millis("yesterday"), None);
        assert_eq!(rfc3339_millis("2024-13-01T00:00:00Z"), None);
        assert!(is_later("2024-05-01T12:00:00.5Z", "2024-05-01T12:00:00Z"));
        assert!(!is_later("2024-05-01T12:00:00Z", "2024-05-01T12:00:00.5Z"));
    }

    fn hist(video_id: &str, at: &str) -> TubeImportHistoryEntry {
        TubeImportHistoryEntry {
            video_id: video_id.to_string(),
            title: format!("title {at}"),
            channel_id: None,
            channel_name: None,
            watched_at: at.to_string(),
        }
    }

    #[test]
    fn history_dedupe_keeps_latest_timestamp() {
        let entries = vec![
            hist("aaaaaaaaaaa", "2024-01-01T00:00:00Z"),
            hist("bbbbbbbbbbb", "2024-01-02T00:00:00Z"),
            hist("aaaaaaaaaaa", "2024-03-01T00:00:00.250Z"),
            hist("aaaaaaaaaaa", "2024-02-01T00:00:00Z"),
        ];
        let batches = chunk_history_batches(&entries, 500, IMPORT_MAX_BATCH_BYTES);
        assert_eq!(batches.len(), 1);
        let items = &batches[0].items;
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].video_id, "aaaaaaaaaaa");
        assert_eq!(items[0].watched_at, "2024-03-01T00:00:00.250Z");
        assert_eq!(items[1].video_id, "bbbbbbbbbbb");
        assert_eq!((batches[0].batch_index, batches[0].total_batches), (0, 1));
    }

    fn channel(i: usize, name_len: usize) -> TubeImportChannelEntry {
        TubeImportChannelEntry {
            channel_id: format!("UC{:022}", i),
            name: Some("n".repeat(name_len)),
            handle: None,
        }
    }

    #[test]
    fn subscription_batches_respect_item_cap() {
        let entries: Vec<_> = (0..1_234).map(|i| channel(i, 10)).collect();
        let batches = chunk_subscription_batches(&entries, 500, IMPORT_MAX_BATCH_BYTES);
        let sizes: Vec<usize> = batches.iter().map(|b| b.channels.len()).collect();
        assert_eq!(sizes, vec![500, 500, 234]);
        for (i, b) in batches.iter().enumerate() {
            assert_eq!(b.batch_index, i);
            assert_eq!(b.total_batches, 3);
        }
        // Oversized caps are clamped to the hard limits.
        let clamped = chunk_subscription_batches(&entries, 5_000, usize::MAX);
        assert!(clamped
            .iter()
            .all(|b| b.channels.len() <= IMPORT_MAX_BATCH_ITEMS));
        assert!(chunk_subscription_batches(&[], 500, IMPORT_MAX_BATCH_BYTES).is_empty());
    }

    #[test]
    fn subscription_batches_respect_byte_budget() {
        let entries: Vec<_> = (0..200).map(|i| channel(i, 250)).collect();
        let budget = 8 * 1024;
        let batches = chunk_subscription_batches(&entries, 500, budget);
        assert!(batches.len() > 1);
        let total: usize = batches.iter().map(|b| b.channels.len()).sum();
        assert_eq!(total, 200);
        for b in &batches {
            let bytes = serde_json::to_vec(b).unwrap().len();
            assert!(bytes <= budget, "batch of {bytes} bytes exceeds {budget}");
        }
        // Batches are packed: adding the next entry would have overflowed.
        let first = &batches[0];
        let mut grown = first.clone();
        grown.channels.push(entries[first.channels.len()].clone());
        assert!(serde_json::to_vec(&grown).unwrap().len() > budget - 64);
    }

    #[test]
    fn history_batches_respect_byte_budget_at_default_limits() {
        let entries: Vec<_> = (0..3_000)
            .map(|i| TubeImportHistoryEntry {
                video_id: format!("v{:010}", i),
                title: "t".repeat(IMPORT_MAX_TEXT_CHARS),
                channel_id: Some(CH1.to_string()),
                channel_name: Some("c".repeat(100)),
                watched_at: "2024-05-01T12:00:00.000Z".to_string(),
            })
            .collect();
        let batches =
            chunk_history_batches(&entries, IMPORT_MAX_BATCH_ITEMS, IMPORT_MAX_BATCH_BYTES);
        assert_eq!(batches.iter().map(|b| b.items.len()).sum::<usize>(), 3_000);
        for b in &batches {
            assert!(b.items.len() <= IMPORT_MAX_BATCH_ITEMS);
            assert!(serde_json::to_vec(b).unwrap().len() <= IMPORT_MAX_BATCH_BYTES);
            assert_eq!(b.total_batches, batches.len());
        }
    }

    #[test]
    fn oversized_single_entry_gets_its_own_batch() {
        let entries = vec![channel(1, 10), channel(2, 4_000), channel(3, 10)];
        let batches = chunk_subscription_batches(&entries, 500, 1_024);
        let sizes: Vec<usize> = batches.iter().map(|b| b.channels.len()).collect();
        assert_eq!(sizes, vec![1, 1, 1]);
    }

    #[test]
    fn long_names_are_truncated() {
        let csv = format!(
            "{CH1},http://www.youtube.com/channel/{CH1},{}\n",
            "x".repeat(5_000)
        );
        let parsed = parse_import(&csv).unwrap();
        assert_eq!(
            subs(&parsed)[0].name.as_ref().map(|n| n.chars().count()),
            Some(IMPORT_MAX_TEXT_CHARS)
        );
    }
}
