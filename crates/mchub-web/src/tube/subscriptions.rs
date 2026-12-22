//! Pure Rust (WASM-safe, host-testable) logic for the Tube Subscriptions Manager:
//! sorting, filtering, group membership counting, RFC 3339 date parsing, restore batching,
//! and "Add channel" input parsing.

use std::cmp::Ordering;
use std::collections::HashMap;

use mchub_models::{
    is_valid_yt_channel_id, is_valid_yt_handle, TubeChannelGroup, TubeSubscriptionItem,
    TubeSubscriptionRestoreRequest,
};

use crate::tube::routing::percent_decode;

pub const INACTIVE_DAYS: i64 = 180;
pub const RENDER_PAGE_STEP: usize = 150;
pub const DELETE_ALL_TYPED_CONFIRM_THRESHOLD: usize = 25;
pub const RESTORE_BATCH_MAX_ITEMS: usize = 500;

const SECS_PER_DAY: i64 = 86_400;
const MONTH_NAMES: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SubscriptionSort {
    #[default]
    NameAsc,
    NameDesc,
    SubscribedDesc,
    SubscribedAsc,
    LastUploadDesc,
    LastUploadAsc,
}

impl SubscriptionSort {
    pub const ALL: [Self; 6] = [
        Self::NameAsc,
        Self::NameDesc,
        Self::SubscribedDesc,
        Self::SubscribedAsc,
        Self::LastUploadDesc,
        Self::LastUploadAsc,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NameAsc => "name_asc",
            Self::NameDesc => "name_desc",
            Self::SubscribedDesc => "subscribed_desc",
            Self::SubscribedAsc => "subscribed_asc",
            Self::LastUploadDesc => "last_upload_desc",
            Self::LastUploadAsc => "last_upload_asc",
        }
    }

    pub fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "name_asc" => Self::NameAsc,
            "name_desc" => Self::NameDesc,
            "subscribed_desc" => Self::SubscribedDesc,
            "subscribed_asc" => Self::SubscribedAsc,
            "last_upload_desc" => Self::LastUploadDesc,
            "last_upload_asc" => Self::LastUploadAsc,
            _ => Self::NameAsc,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::NameAsc => "Name (A–Z)",
            Self::NameDesc => "Name (Z–A)",
            Self::SubscribedDesc => "Recently subscribed",
            Self::SubscribedAsc => "Oldest subscribed",
            Self::LastUploadDesc => "Latest upload",
            Self::LastUploadAsc => "Least recent upload",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SubscriptionFilter {
    #[default]
    All,
    Ungrouped,
    Inactive,
    Group(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IndexedSubscription {
    pub item: TubeSubscriptionItem,
    pub display_name_lc: String,
    pub handle_lc: String,
    pub channel_id_lc: String,
    pub subscribed_unix: Option<i64>,
    pub last_upload_unix: Option<i64>,
}

impl IndexedSubscription {
    pub fn from_item(item: TubeSubscriptionItem) -> Self {
        let display_name_lc = item.display_name().to_lowercase();
        let handle_lc = item
            .handle
            .as_deref()
            .map(|h| h.trim().to_lowercase())
            .unwrap_or_default();
        let channel_id_lc = item.channel_id.to_lowercase();
        let subscribed_unix = parse_iso_unix_secs(&item.subscribed_at);
        let last_upload_unix = item.last_upload_at.as_deref().and_then(parse_iso_unix_secs);
        Self {
            item,
            display_name_lc,
            handle_lc,
            channel_id_lc,
            subscribed_unix,
            last_upload_unix,
        }
    }

    /// True ONLY when `last_upload_unix` is known AND older than `INACTIVE_DAYS` days before `now_unix_secs`.
    /// Channels with unknown `last_upload_at` (`None`) are NOT inactive.
    pub fn is_inactive(&self, now_unix_secs: i64) -> bool {
        let Some(last_upload) = self.last_upload_unix else {
            return false;
        };
        now_unix_secs.saturating_sub(last_upload) > INACTIVE_DAYS * SECS_PER_DAY
    }

    /// Matches empty query or substring against `display_name_lc`, `handle_lc`, or `channel_id_lc`.
    pub fn matches_query(&self, query_lc: &str) -> bool {
        let q = query_lc.trim();
        if q.is_empty() {
            return true;
        }
        self.display_name_lc.contains(q)
            || self.handle_lc.contains(q)
            || self.channel_id_lc.contains(q)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SubscriptionFilterCounts {
    pub all: usize,
    pub ungrouped: usize,
    pub inactive: usize,
    pub by_group: HashMap<String, usize>,
}

fn is_leap_year(year: i64) -> bool {
    (year % 4 == 0 && year % 100 != 0) || (year % 400 == 0)
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if is_leap_year(year) {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// Howard Hinnant's civil-to-days formula: days since `1970-01-01` (negative before 1970).
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = month as u64;
    let d = day as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe as i64 - 719_468
}

fn parse_ascii_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() {
        return None;
    }
    let mut acc: u32 = 0;
    for &b in bytes {
        if !b.is_ascii_digit() {
            return None;
        }
        acc = acc.checked_mul(10)?.checked_add((b - b'0') as u32)?;
    }
    Some(acc)
}

fn parse_ymd_prefix(b: &[u8]) -> Option<(i64, u32, u32)> {
    if b.len() < 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let year = parse_ascii_digits(&b[0..4])? as i64;
    let month = parse_ascii_digits(&b[5..7])?;
    let day = parse_ascii_digits(&b[8..10])?;
    if !(1..=12).contains(&month) {
        return None;
    }
    let max_day = days_in_month(year, month);
    if !(1..=max_day).contains(&day) {
        return None;
    }
    Some((year, month, day))
}

/// Parses an RFC 3339 / ISO-8601 UTC or offset timestamp into unix seconds (pure Rust, no chrono/js_sys).
/// Handles `YYYY-MM-DDTHH:MM:SS`, optional `.fractional`, and `Z` or `±HH:MM` offset.
pub fn parse_iso_unix_secs(raw: &str) -> Option<i64> {
    let s = raw.trim();
    if !s.is_ascii() {
        return None;
    }
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let (year, month, day) = parse_ymd_prefix(b)?;
    if !matches!(b[10], b'T' | b't' | b' ') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let hour = parse_ascii_digits(&b[11..13])?;
    let minute = parse_ascii_digits(&b[14..16])?;
    let second = parse_ascii_digits(&b[17..19])?;
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }

    let mut rest = &b[19..];
    if let Some(after_dot) = rest.strip_prefix(b".") {
        let frac_len = after_dot.iter().take_while(|c| c.is_ascii_digit()).count();
        if frac_len == 0 {
            return None;
        }
        rest = &after_dot[frac_len..];
    }

    let offset_secs: i64 = match rest {
        b"" | b"Z" | b"z" => 0,
        [sign @ (b'+' | b'-'), h0, h1, b':', m0, m1] | [sign @ (b'+' | b'-'), h0, h1, m0, m1] => {
            let oh = parse_ascii_digits(&[*h0, *h1])?;
            let om = parse_ascii_digits(&[*m0, *m1])?;
            if oh > 23 || om > 59 {
                return None;
            }
            let mag = (oh as i64) * 3600 + (om as i64) * 60;
            if *sign == b'+' {
                mag
            } else {
                -mag
            }
        }
        _ => return None,
    };

    let days = days_from_civil(year, month, day);
    let day_secs = (hour as i64) * 3600 + (minute as i64) * 60 + (second as i64);
    days.checked_mul(SECS_PER_DAY)?
        .checked_add(day_secs)?
        .checked_sub(offset_secs)
}

/// Formats an ISO-8601 date prefix (`YYYY-MM-DD...`) as `"Mar 2024"`.
pub fn format_month_year(raw: &str) -> Option<String> {
    let s = raw.trim();
    let b = s.as_bytes();
    if b.len() < 10 || !b[..10].is_ascii() {
        return None;
    }
    let (year, month, _day) = parse_ymd_prefix(b)?;
    if b.len() > 10 && !matches!(b[10], b'T' | b't' | b' ' | b'Z' | b'z' | b'+' | b'-') {
        return None;
    }
    let month_name = MONTH_NAMES.get((month - 1) as usize)?;
    Some(format!("{month_name} {year:04}"))
}

/// Builds `channel_id -> Vec<group_id>` from authoritative `groups` (preserving group order).
pub fn build_group_membership_map(groups: &[TubeChannelGroup]) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    for group in groups {
        for channel_id in &group.channel_ids {
            let entry = map.entry(channel_id.clone()).or_default();
            if !entry.contains(&group.id) {
                entry.push(group.id.clone());
            }
        }
    }
    map
}

/// Computes counts for All, Ungrouped, Inactive (180d+), and each group id (only counting subscribed channels present in `items`).
pub fn compute_filter_counts(
    items: &[IndexedSubscription],
    memberships: &HashMap<String, Vec<String>>,
    groups: &[TubeChannelGroup],
    now_unix_secs: i64,
) -> SubscriptionFilterCounts {
    let mut by_group: HashMap<String, usize> = groups.iter().map(|g| (g.id.clone(), 0)).collect();
    let mut ungrouped = 0usize;
    let mut inactive = 0usize;

    for sub in items {
        if sub.is_inactive(now_unix_secs) {
            inactive += 1;
        }
        match memberships.get(&sub.item.channel_id) {
            Some(group_ids) if !group_ids.is_empty() => {
                for gid in group_ids {
                    *by_group.entry(gid.clone()).or_insert(0) += 1;
                }
            }
            _ => {
                ungrouped += 1;
            }
        }
    }

    SubscriptionFilterCounts {
        all: items.len(),
        ungrouped,
        inactive,
        by_group,
    }
}

fn cmp_name_then_id(a: &IndexedSubscription, b: &IndexedSubscription) -> Ordering {
    a.display_name_lc
        .cmp(&b.display_name_lc)
        .then_with(|| a.item.channel_id.cmp(&b.item.channel_id))
}

fn cmp_opt_i64_some_first(a: Option<i64>, b: Option<i64>, descending: bool) -> Ordering {
    match (a, b) {
        (Some(va), Some(vb)) => {
            if descending {
                vb.cmp(&va)
            } else {
                va.cmp(&vb)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

/// Filters and sorts subscriptions, returning indices into `items`.
/// Sort rules:
/// - NameAsc / NameDesc: compare `display_name_lc`, tie-break `channel_id` ASC.
/// - SubscribedDesc / SubscribedAsc: `Some` before `None`, compare `subscribed_unix`, tie-break `display_name_lc` ASC then `channel_id` ASC.
/// - LastUploadDesc / LastUploadAsc: `Some` always sorted BEFORE `None` (unknown uploads always at the bottom in both directions!), compare `last_upload_unix`, tie-break `display_name_lc` ASC then `channel_id` ASC.
pub fn filter_and_sort_indices(
    items: &[IndexedSubscription],
    memberships: &HashMap<String, Vec<String>>,
    filter: &SubscriptionFilter,
    query: &str,
    sort: SubscriptionSort,
    now_unix_secs: i64,
) -> Vec<usize> {
    let query_lc = query.trim().to_lowercase();
    let mut indices: Vec<usize> = items
        .iter()
        .enumerate()
        .filter(|(_, sub)| {
            let matches_filter = match filter {
                SubscriptionFilter::All => true,
                SubscriptionFilter::Ungrouped => memberships
                    .get(&sub.item.channel_id)
                    .is_none_or(Vec::is_empty),
                SubscriptionFilter::Inactive => sub.is_inactive(now_unix_secs),
                SubscriptionFilter::Group(gid) => memberships
                    .get(&sub.item.channel_id)
                    .is_some_and(|gids| gids.iter().any(|g| g == gid)),
            };
            matches_filter && sub.matches_query(&query_lc)
        })
        .map(|(idx, _)| idx)
        .collect();

    indices.sort_by(|&ia, &ib| {
        let a = &items[ia];
        let b = &items[ib];
        match sort {
            SubscriptionSort::NameAsc => cmp_name_then_id(a, b),
            SubscriptionSort::NameDesc => b
                .display_name_lc
                .cmp(&a.display_name_lc)
                .then_with(|| a.item.channel_id.cmp(&b.item.channel_id)),
            SubscriptionSort::SubscribedDesc => {
                cmp_opt_i64_some_first(a.subscribed_unix, b.subscribed_unix, true)
                    .then_with(|| cmp_name_then_id(a, b))
            }
            SubscriptionSort::SubscribedAsc => {
                cmp_opt_i64_some_first(a.subscribed_unix, b.subscribed_unix, false)
                    .then_with(|| cmp_name_then_id(a, b))
            }
            SubscriptionSort::LastUploadDesc => {
                cmp_opt_i64_some_first(a.last_upload_unix, b.last_upload_unix, true)
                    .then_with(|| cmp_name_then_id(a, b))
            }
            SubscriptionSort::LastUploadAsc => {
                cmp_opt_i64_some_first(a.last_upload_unix, b.last_upload_unix, false)
                    .then_with(|| cmp_name_then_id(a, b))
            }
        }
    });

    indices
}

pub fn plural(n: usize, singular: &'static str, plural_form: &'static str) -> &'static str {
    if n == 1 {
        singular
    } else {
        plural_form
    }
}

pub fn format_thousands(n: usize) -> String {
    let raw = n.to_string();
    let len = raw.len();
    if len <= 3 {
        return raw;
    }
    let mut out = String::with_capacity(len + (len - 1) / 3);
    for (idx, ch) in raw.chars().enumerate() {
        if idx > 0 && (len - idx).is_multiple_of(3) {
            out.push(',');
        }
        out.push(ch);
    }
    out
}

/// Splits items into restore batches (`<= max_items.max(1)`).
pub fn chunk_restore_batches(
    items: &[TubeSubscriptionItem],
    max_items: usize,
) -> Vec<TubeSubscriptionRestoreRequest> {
    if items.is_empty() {
        return Vec::new();
    }
    let step = max_items.max(1);
    items
        .chunks(step)
        .map(|chunk| TubeSubscriptionRestoreRequest {
            items: chunk.to_vec(),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ChannelInputTarget {
    ChannelId(String),
    Handle(String),
    ResolveUrl(String),
}

fn parse_youtube_channel_url(trimmed: &str) -> Option<(String, String)> {
    let lower = trimmed.to_ascii_lowercase();
    let after_scheme = if lower.starts_with("https://") {
        &trimmed["https://".len()..]
    } else if lower.starts_with("http://") {
        &trimmed["http://".len()..]
    } else if trimmed.contains("://") || trimmed.contains(':') {
        return None;
    } else {
        trimmed
    };
    let host_end = after_scheme
        .find(['/', '?', '#'])
        .unwrap_or(after_scheme.len());
    let host = after_scheme[..host_end].to_ascii_lowercase();
    let rest = &after_scheme[host_end..];
    if (host != "youtube.com" && !host.ends_with(".youtube.com"))
        || host.starts_with('.')
        || host.contains("..")
        || !host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
    {
        return None;
    }
    if rest.trim_start_matches('/').is_empty() {
        return None;
    }
    let normalized = format!("https://{host}{rest}");
    let path = rest.split(['?', '#']).next().unwrap_or("").to_string();
    Some((normalized, path))
}

/// Parses user input in the "Add channel" dialog:
/// - Raw valid `UC...` channel ID -> `ChannelId`
/// - `@handle` -> `Handle`
/// - YouTube channel URL (`/channel/UC...` -> `ChannelId`, `/@handle` -> `Handle`, other YouTube URL like `/c/...` or `/user/...` -> `ResolveUrl`)
/// - Returns `None` for empty or non-YouTube input.
pub fn parse_add_channel_input(raw: &str) -> Option<ChannelInputTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains(char::is_whitespace) {
        return None;
    }
    if is_valid_yt_channel_id(trimmed) {
        return Some(ChannelInputTarget::ChannelId(trimmed.to_string()));
    }
    if is_valid_yt_handle(trimmed) {
        return Some(ChannelInputTarget::Handle(trimmed.to_string()));
    }
    let (normalized, path) = parse_youtube_channel_url(trimmed)?;
    let decoded: Vec<String> = path
        .split('/')
        .filter(|s| !s.is_empty())
        .map(|s| percent_decode(s, false))
        .collect();
    let segs: Vec<&str> = decoded.iter().map(String::as_str).collect();
    match segs.as_slice() {
        ["channel", id, ..] => {
            is_valid_yt_channel_id(id).then(|| ChannelInputTarget::ChannelId((*id).to_string()))
        }
        ["channel"] => None,
        [handle, ..] if handle.starts_with('@') => {
            is_valid_yt_handle(handle).then(|| ChannelInputTarget::Handle((*handle).to_string()))
        }
        ["c" | "user", name, ..] if !name.is_empty() => {
            Some(ChannelInputTarget::ResolveUrl(normalized))
        }
        ["c" | "user"] | [] => None,
        [first, ..]
            if !matches!(
                first.to_ascii_lowercase().as_str(),
                "watch" | "shorts" | "playlist" | "results" | "feed" | "embed" | "live" | "v" | "e"
            ) =>
        {
            Some(ChannelInputTarget::ResolveUrl(normalized))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CH_A: &str = "UCaaaaaaaaaaaaaaaaaaaaaa";
    const CH_B: &str = "UCbbbbbbbbbbbbbbbbbbbbbb";
    const CH_C: &str = "UCcccccccccccccccccccccc";
    const CH_D: &str = "UCdddddddddddddddddddddd";
    const CH_ORPHAN: &str = "UCoooooooooooooooooooooo";

    fn make_sub(
        channel_id: &str,
        name: &str,
        handle: Option<&str>,
        subscribed_at: &str,
        last_upload_at: Option<&str>,
    ) -> TubeSubscriptionItem {
        TubeSubscriptionItem {
            channel_id: channel_id.to_string(),
            name: name.to_string(),
            handle: handle.map(str::to_string),
            avatar_url: None,
            verified: false,
            notify: false,
            group_ids: Vec::new(),
            last_upload_at: last_upload_at.map(str::to_string),
            subscribed_at: subscribed_at.to_string(),
        }
    }

    fn make_group(id: &str, name: &str, channel_ids: &[&str]) -> TubeChannelGroup {
        TubeChannelGroup {
            id: id.to_string(),
            name: name.to_string(),
            sort_order: 0,
            channel_ids: channel_ids.iter().map(|s| (*s).to_string()).collect(),
            created_at: "2024-01-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn sort_round_trips_and_labels() {
        for sort in SubscriptionSort::ALL {
            assert_eq!(SubscriptionSort::parse(sort.as_str()), sort);
            assert!(!sort.label().is_empty());
        }
        assert_eq!(
            SubscriptionSort::parse("unknown"),
            SubscriptionSort::NameAsc
        );
        assert_eq!(
            SubscriptionSort::parse("  LAST_UPLOAD_DESC "),
            SubscriptionSort::LastUploadDesc
        );
        assert_eq!(SubscriptionSort::NameAsc.label(), "Name (A–Z)");
        assert_eq!(SubscriptionSort::NameDesc.label(), "Name (Z–A)");
    }

    #[test]
    fn parses_iso_unix_timestamps() {
        // Epoch and pre-epoch
        assert_eq!(parse_iso_unix_secs("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_iso_unix_secs("1969-12-31T23:59:59Z"), Some(-1));

        // Leap years: 2000 (divisible by 400), 2024 (divisible by 4)
        assert_eq!(
            parse_iso_unix_secs("2000-02-29T00:00:00Z"),
            Some(951_782_400)
        );
        assert_eq!(
            parse_iso_unix_secs("2024-02-29T00:00:00Z"),
            Some(1_709_164_800)
        );
        assert_eq!(
            parse_iso_unix_secs("2024-03-01T00:00:00Z"),
            Some(1_709_164_800 + SECS_PER_DAY)
        );
        // Non-leap years: 1900 (divisible by 100, not 400) and 2023
        assert_eq!(parse_iso_unix_secs("1900-02-29T00:00:00Z"), None);
        assert_eq!(parse_iso_unix_secs("2023-02-29T00:00:00Z"), None);

        // Fractional seconds & lowercase z / space separator
        assert_eq!(
            parse_iso_unix_secs("2024-03-15T12:34:56.789123Z"),
            parse_iso_unix_secs("2024-03-15T12:34:56Z")
        );
        assert_eq!(
            parse_iso_unix_secs("2024-03-15 12:34:56z"),
            parse_iso_unix_secs("2024-03-15T12:34:56Z")
        );

        // Timezone offsets (+HH:MM, -HH:MM, +HHMM)
        let utc = parse_iso_unix_secs("2024-03-15T12:00:00Z").unwrap();
        assert_eq!(parse_iso_unix_secs("2024-03-15T14:00:00+02:00"), Some(utc));
        assert_eq!(parse_iso_unix_secs("2024-03-15T06:30:00-05:30"), Some(utc));
        assert_eq!(
            parse_iso_unix_secs("2024-03-15T14:00:00.500+0200"),
            Some(utc)
        );

        // Invalid strings
        for bad in [
            "",
            "not-a-date",
            "2024-03-15",
            "2024-00-15T00:00:00Z",
            "2024-13-15T00:00:00Z",
            "2024-04-31T00:00:00Z",
            "2024-03-15T24:00:00Z",
            "2024-03-15T12:60:00Z",
            "2024-03-15T12:00:60Z",
            "2024-03-15T12:00:00.Z",
            "2024-03-15T12:00:00+24:00",
            "2024-03-15T12:00:00+02:60",
            "2024-03-15T12:00:00PST",
            "2024-03-15X12:00:00Z",
        ] {
            assert_eq!(parse_iso_unix_secs(bad), None, "{bad} should fail");
        }
    }

    #[test]
    fn formats_month_year() {
        assert_eq!(
            format_month_year("2024-03-15T12:34:56Z"),
            Some("Mar 2024".to_string())
        );
        assert_eq!(
            format_month_year("2024-01-01"),
            Some("Jan 2024".to_string())
        );
        assert_eq!(
            format_month_year("2024-12-31T23:59:59+05:00"),
            Some("Dec 2024".to_string())
        );
        assert_eq!(
            format_month_year("2024-02-29"),
            Some("Feb 2024".to_string())
        );
        assert_eq!(format_month_year("2023-02-29"), None);
        assert_eq!(format_month_year("2024-13-01"), None);
        assert_eq!(format_month_year("2024-03"), None);
        assert_eq!(format_month_year("2024-03-15garbage"), None);
        assert_eq!(format_month_year(""), None);
    }

    #[test]
    fn group_membership_and_filter_counts_ignore_orphans_and_unknown_uploads() {
        // now = 2025-07-01T00:00:00Z
        let now = parse_iso_unix_secs("2025-07-01T00:00:00Z").unwrap();
        // 181 days before 2025-07-01 = 2025-01-01T00:00:00Z (181 days exactly: Jan 31 + Feb 28 + Mar 31 + Apr 30 + May 31 + Jun 30 = 181!)
        let inactive_181d = "2025-01-01T00:00:00Z";
        assert_eq!(
            now - parse_iso_unix_secs(inactive_181d).unwrap(),
            181 * SECS_PER_DAY
        );
        // 179 days before 2025-07-01 = 2025-01-03T00:00:00Z
        let active_179d = "2025-01-03T00:00:00Z";
        assert_eq!(
            now - parse_iso_unix_secs(active_179d).unwrap(),
            179 * SECS_PER_DAY
        );

        let items = vec![
            IndexedSubscription::from_item(make_sub(
                CH_A,
                "Alpha",
                Some("@alpha"),
                "2024-01-01T00:00:00Z",
                Some(inactive_181d),
            )),
            IndexedSubscription::from_item(make_sub(
                CH_B,
                "Beta",
                Some("@beta"),
                "2024-02-01T00:00:00Z",
                Some(active_179d),
            )),
            IndexedSubscription::from_item(make_sub(
                CH_C,
                "Gamma",
                None,
                "2024-03-01T00:00:00Z",
                None, // Unknown last upload must NOT count as inactive
            )),
        ];

        assert!(items[0].is_inactive(now));
        assert!(!items[1].is_inactive(now));
        assert!(!items[2].is_inactive(now));

        let groups = vec![
            make_group("g1", "Tech", &[CH_A, CH_ORPHAN, CH_A]),
            make_group("g2", "News", &[CH_A, CH_B]),
            make_group("g3", "Empty", &[CH_ORPHAN]),
        ];
        let memberships = build_group_membership_map(&groups);
        // Preserves group order and deduplicates repeated channel in same group
        assert_eq!(
            memberships.get(CH_A).unwrap(),
            &vec!["g1".to_string(), "g2".to_string()]
        );
        assert_eq!(memberships.get(CH_B).unwrap(), &vec!["g2".to_string()]);
        assert!(!memberships.contains_key(CH_C));

        let counts = compute_filter_counts(&items, &memberships, &groups, now);
        assert_eq!(counts.all, 3);
        assert_eq!(counts.ungrouped, 1); // CH_C only
        assert_eq!(counts.inactive, 1); // CH_A (181d) only; CH_B (179d) and CH_C (None) excluded
        assert_eq!(counts.by_group.get("g1"), Some(&1)); // CH_ORPHAN excluded
        assert_eq!(counts.by_group.get("g2"), Some(&2)); // CH_A + CH_B
        assert_eq!(counts.by_group.get("g3"), Some(&0)); // Only CH_ORPHAN -> 0 subscribed
    }

    #[test]
    fn filters_and_sorts_all_six_modes_with_tie_breakers() {
        let now = parse_iso_unix_secs("2025-07-01T00:00:00Z").unwrap();
        let items = vec![
            // idx 0: "beta", subscribed 2024-02-01, upload 2024-06-01 (inactive)
            IndexedSubscription::from_item(make_sub(
                CH_B,
                "beta",
                Some("@BetaTech"),
                "2024-02-01T00:00:00Z",
                Some("2024-06-01T00:00:00Z"),
            )),
            // idx 1: "Alpha", subscribed 2024-03-01, upload None (unknown)
            IndexedSubscription::from_item(make_sub(
                CH_C,
                "Alpha",
                Some("@alpha_two"),
                "2024-03-01T00:00:00Z",
                None,
            )),
            // idx 2: "alpha" (tie on display_name_lc with idx 1; CH_A < CH_C), subscribed 2024-03-01 (tie with idx 1), upload 2025-06-20
            IndexedSubscription::from_item(make_sub(
                CH_A,
                "alpha",
                Some("@alpha_one"),
                "2024-03-01T00:00:00Z",
                Some("2025-06-20T00:00:00Z"),
            )),
            // idx 3: "Delta", subscribed invalid/None, upload 2025-05-01
            IndexedSubscription::from_item(make_sub(
                CH_D,
                "Delta",
                Some("@delta_dev"),
                "invalid-date",
                Some("2025-05-01T00:00:00Z"),
            )),
        ];
        let groups = vec![make_group("g1", "Favorites", &[CH_A, CH_B])];
        let memberships = build_group_membership_map(&groups);

        // NameAsc: alpha (CH_A), Alpha (CH_C), beta (CH_B), Delta (CH_D)
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "",
                SubscriptionSort::NameAsc,
                now
            ),
            vec![2, 1, 0, 3]
        );
        // NameDesc: Delta (3), beta (0), alpha (2, CH_A < CH_C tie-break ASC!), Alpha (1)
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "",
                SubscriptionSort::NameDesc,
                now
            ),
            vec![3, 0, 2, 1]
        );
        // SubscribedDesc: 2024-03-01 tie (idx 2 CH_A then idx 1 CH_C), 2024-02-01 (idx 0), None (idx 3)
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "",
                SubscriptionSort::SubscribedDesc,
                now
            ),
            vec![2, 1, 0, 3]
        );
        // SubscribedAsc: 2024-02-01 (idx 0), 2024-03-01 tie (idx 2 then idx 1), None (idx 3)
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "",
                SubscriptionSort::SubscribedAsc,
                now
            ),
            vec![0, 2, 1, 3]
        );
        // LastUploadDesc: 2025-06-20 (2), 2025-05-01 (3), 2024-06-01 (0), None (1 at bottom!)
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "",
                SubscriptionSort::LastUploadDesc,
                now
            ),
            vec![2, 3, 0, 1]
        );
        // LastUploadAsc: 2024-06-01 (0), 2025-05-01 (3), 2025-06-20 (2), None (1 STILL at bottom!)
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "",
                SubscriptionSort::LastUploadAsc,
                now
            ),
            vec![0, 3, 2, 1]
        );

        // Filters
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::Group("g1".into()),
                "",
                SubscriptionSort::NameAsc,
                now
            ),
            vec![2, 0]
        );
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::Ungrouped,
                "",
                SubscriptionSort::NameAsc,
                now
            ),
            vec![1, 3]
        );
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::Inactive,
                "",
                SubscriptionSort::NameAsc,
                now
            ),
            vec![0]
        );

        // Search by display name, handle, and channel_id (case-insensitive)
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "  BETA ",
                SubscriptionSort::NameAsc,
                now
            ),
            vec![0]
        );
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "@delta_dev",
                SubscriptionSort::NameAsc,
                now
            ),
            vec![3]
        );
        assert_eq!(
            filter_and_sort_indices(
                &items,
                &memberships,
                &SubscriptionFilter::All,
                "ucccccccc",
                SubscriptionSort::NameAsc,
                now
            ),
            vec![1]
        );
    }

    #[test]
    fn chunks_restore_batches() {
        let make_n = |n: usize| -> Vec<TubeSubscriptionItem> {
            (0..n)
                .map(|i| {
                    make_sub(
                        &format!("UC{i:022}"),
                        &format!("Channel {i}"),
                        None,
                        "2024-01-01T00:00:00Z",
                        None,
                    )
                })
                .collect()
        };

        assert!(chunk_restore_batches(&[], RESTORE_BATCH_MAX_ITEMS).is_empty());

        let one = chunk_restore_batches(&make_n(1), RESTORE_BATCH_MAX_ITEMS);
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].items.len(), 1);

        let exact = chunk_restore_batches(&make_n(500), RESTORE_BATCH_MAX_ITEMS);
        assert_eq!(exact.len(), 1);
        assert_eq!(exact[0].items.len(), 500);

        let multi = chunk_restore_batches(&make_n(1250), RESTORE_BATCH_MAX_ITEMS);
        assert_eq!(multi.len(), 3);
        assert_eq!(multi[0].items.len(), 500);
        assert_eq!(multi[1].items.len(), 500);
        assert_eq!(multi[2].items.len(), 250);

        // Zero max_items clamps safely to 1
        let clamped = chunk_restore_batches(&make_n(3), 0);
        assert_eq!(clamped.len(), 3);
        assert!(clamped.iter().all(|b| b.items.len() == 1));
    }

    #[test]
    fn parses_add_channel_inputs() {
        let valid_uc = "UC_x5XG1OV2P6uZZ5FSM9Ttw";
        assert_eq!(
            parse_add_channel_input(valid_uc),
            Some(ChannelInputTarget::ChannelId(valid_uc.to_string()))
        );
        assert_eq!(
            parse_add_channel_input(&format!("  {valid_uc}  ")),
            Some(ChannelInputTarget::ChannelId(valid_uc.to_string()))
        );
        assert_eq!(
            parse_add_channel_input("@mkbhd"),
            Some(ChannelInputTarget::Handle("@mkbhd".to_string()))
        );
        assert_eq!(
            parse_add_channel_input("https://youtube.com/@mkbhd"),
            Some(ChannelInputTarget::Handle("@mkbhd".to_string()))
        );
        assert_eq!(
            parse_add_channel_input("https://www.youtube.com/@mkbhd/videos?si=abc"),
            Some(ChannelInputTarget::Handle("@mkbhd".to_string()))
        );
        assert_eq!(
            parse_add_channel_input(&format!("https://www.youtube.com/channel/{valid_uc}")),
            Some(ChannelInputTarget::ChannelId(valid_uc.to_string()))
        );
        assert_eq!(
            parse_add_channel_input(&format!("https://m.youtube.com/channel/{valid_uc}/shorts")),
            Some(ChannelInputTarget::ChannelId(valid_uc.to_string()))
        );
        assert_eq!(
            parse_add_channel_input("youtube.com/@mkbhd"),
            Some(ChannelInputTarget::Handle("@mkbhd".to_string()))
        );
        assert_eq!(
            parse_add_channel_input("https://youtube.com/c/SomeChannel"),
            Some(ChannelInputTarget::ResolveUrl(
                "https://youtube.com/c/SomeChannel".to_string()
            ))
        );
        assert_eq!(
            parse_add_channel_input("https://www.youtube.com/user/SomeUser"),
            Some(ChannelInputTarget::ResolveUrl(
                "https://www.youtube.com/user/SomeUser".to_string()
            ))
        );

        for invalid in [
            "",
            "   ",
            "mkbhd",
            "@ab",
            "UCshort",
            "not a channel",
            "https://example.com/@mkbhd",
            "https://example.com/channel/UC_x5XG1OV2P6uZZ5FSM9Ttw",
            "https://notyoutube.com/c/SomeChannel",
            "https://evil.com@youtube.com/@mkbhd",
            "ftp://youtube.com/@mkbhd",
            "https://youtube.com/",
            "https://youtube.com/channel/invalid",
            "https://youtube.com/c/",
            "https://youtube.com/watch?v=dQw4w9WgXcQ",
            "https://youtu.be/dQw4w9WgXcQ",
        ] {
            assert_eq!(
                parse_add_channel_input(invalid),
                None,
                "{invalid} should be rejected"
            );
        }
    }
}
